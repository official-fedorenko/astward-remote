//! Живой терминал: последние 256 КиБ вывода и одна вкладка браузера.

use crate::{
    api::{parse_id, ApiError, IdPath},
    auth::Actor,
    events::{PING_EVERY, SEND_LIMIT, SILENCE},
    flow::{Down, DownTx, Window},
    tasks,
    util::lock,
    Shared,
};
use axum::{
    extract::{
        ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade},
        Path, State,
    },
    http::{HeaderMap, StatusCode},
    response::Response,
    Extension,
};
use futures_util::{
    stream::{SplitSink, SplitStream},
    SinkExt, StreamExt,
};
use homectl_proto::{
    frame::STREAM_STDIN,
    msg::{Eof, Event},
    Control,
};
use serde::Deserialize;
use serde_json::json;
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};
use tokio::{sync::Notify, time::timeout};

const KEEP: usize = 256 * 1024;
const MAX_MESSAGE: usize = 64 * 1024;
/// Код закрытия: терминал открыт в другой вкладке. Панель не должна переподключаться сама,
/// иначе две вкладки отбирали бы его друг у друга.
const CLOSE_REPLACED: u16 = 4001;

pub struct Terminal {
    screen: Mutex<Screen>,
    wake: Notify,
}

struct Screen {
    chunks: VecDeque<Chunk>,
    /// Номер первого куска в `chunks`.
    base: u64,
    bytes: usize,
    /// Растёт при каждом подключении.
    epoch: u64,
    /// Подключённая вкладка и номер следующего её куска.
    viewer: Option<(u64, u64)>,
    session: Vec<u8>,
    ended: Option<String>,
}

struct Chunk {
    stream: u8,
    bytes: Vec<u8>,
    /// Вкладка ещё не забрала этот кусок, и `credit` за него не выдан.
    owed: bool,
}

/// Байты потоков, за которые пора выдать `credit`.
pub type Seen = Vec<(u8, u64)>;

#[derive(Debug, PartialEq, Eq)]
enum Next {
    Chunk {
        stream: u8,
        bytes: Vec<u8>,
        owed: bool,
    },
    Replaced,
    Ended(String),
}

impl Terminal {
    pub fn new(session: Vec<u8>) -> Arc<Self> {
        Arc::new(Self {
            screen: Mutex::new(Screen {
                chunks: VecDeque::new(),
                base: 0,
                bytes: 0,
                epoch: 0,
                viewer: None,
                session,
                ended: None,
            }),
            wake: Notify::new(),
        })
    }

    /// Вывод от агента. Без вкладки он сразу считается просмотренным, иначе программа
    /// в терминале остановилась бы.
    pub fn push(&self, stream: u8, bytes: &[u8]) -> Seen {
        let mut s = lock(&self.screen);
        let owed = s.viewer.is_some();
        let mut seen = Seen::new();
        if !owed {
            seen.push((stream, bytes.len() as u64));
        }
        s.bytes += bytes.len();
        s.chunks.push_back(Chunk {
            stream,
            bytes: bytes.to_vec(),
            owed,
        });
        while s.bytes > KEEP {
            let Some(old) = s.chunks.pop_front() else {
                break;
            };
            s.bytes -= old.bytes.len();
            s.base += 1;
            if old.owed {
                seen.push((old.stream, old.bytes.len() as u64));
            }
        }
        drop(s);
        self.wake.notify_waiters();
        seen
    }

    fn attach(&self, session: Vec<u8>) -> u64 {
        let mut s = lock(&self.screen);
        s.epoch += 1;
        s.viewer = Some((s.epoch, s.base));
        s.session = session;
        let id = s.epoch;
        drop(s);
        self.wake.notify_waiters();
        id
    }

    /// `None`: эту вкладку уже заменили.
    fn detach(&self, id: u64) -> Option<Seen> {
        let mut s = lock(&self.screen);
        s.viewer.filter(|(v, _)| *v == id)?;
        s.viewer = None;
        Some(s.settle())
    }

    async fn next(&self, id: u64) -> Next {
        loop {
            let woken = self.wake.notified();
            tokio::pin!(woken);
            // До проверки состояния, иначе сигнал между ней и ожиданием потерялся бы.
            woken.as_mut().enable();
            if let Some(next) = self.poll(id) {
                return next;
            }
            woken.await;
        }
    }

    fn poll(&self, id: u64) -> Option<Next> {
        let mut s = lock(&self.screen);
        let Some((_, at)) = s.viewer.filter(|(v, _)| *v == id) else {
            return Some(Next::Replaced);
        };
        let at = at.max(s.base);
        let index = (at - s.base) as usize;
        if let Some(chunk) = s.chunks.get_mut(index) {
            let next = Next::Chunk {
                stream: chunk.stream,
                bytes: chunk.bytes.clone(),
                owed: std::mem::take(&mut chunk.owed),
            };
            s.viewer = Some((id, at + 1));
            return Some(next);
        }
        s.ended.clone().map(Next::Ended)
    }

    pub fn end(&self, message: String) {
        lock(&self.screen).ended = Some(message);
        self.wake.notify_waiters();
    }

    /// Выход из панели: вкладка этой сессии отключается. `false`: терминал чужой.
    pub fn logout(&self, session: &[u8]) -> bool {
        let mut s = lock(&self.screen);
        if s.session != session {
            return false;
        }
        s.epoch += 1;
        s.viewer = None;
        drop(s);
        self.wake.notify_waiters();
        true
    }

    /// Никто не подключился с момента `epoch`.
    fn abandoned(&self, epoch: u64) -> bool {
        let s = lock(&self.screen);
        s.viewer.is_none() && s.epoch == epoch && s.ended.is_none()
    }
}

impl Screen {
    /// Вкладки больше нет: всё, что она не забрала, считается просмотренным.
    fn settle(&mut self) -> Seen {
        let owed = self.chunks.iter_mut().filter(|c| c.owed);
        owed.map(|c| {
            c.owed = false;
            (c.stream, c.bytes.len() as u64)
        })
        .collect()
    }
}

/// Терминал без вкладки живёт недолго: и сразу после создания, и после её закрытия.
pub fn close_if_abandoned(app: Shared, id: u64, terminal: Arc<Terminal>) {
    let epoch = lock(&terminal.screen).epoch;
    tokio::spawn(async move {
        tokio::time::sleep(app.timing.terminal_grace).await;
        if terminal.abandoned(epoch) {
            app.hub.cancel(id);
        }
    });
}

/// Живая задача-терминал со всем, что нужно вкладке.
pub struct Live {
    pub conn: u64,
    pub terminal: Arc<Terminal>,
    pub window: Arc<Window>,
    pub down: DownTx,
}

pub async fn stream(
    State(app): State<Shared>,
    Extension(actor): Extension<Actor>,
    Path(id): IdPath,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Result<Response, ApiError> {
    if !app.origin.matches(&headers) {
        return Err(ApiError::bad_origin());
    }
    let id = parse_id(&id)?;
    let Some(live) = app.hub.terminal(id as u64) else {
        return Err(if tasks::exists(&app, id).await? {
            ApiError::new(
                StatusCode::CONFLICT,
                "no_terminal",
                "терминал закрыт или его у задачи нет",
            )
        } else {
            ApiError::not_found()
        });
    };
    Ok(ws
        .max_message_size(MAX_MESSAGE)
        .on_upgrade(move |socket| run(app, id as u64, live, actor.session, socket)))
}

/// Работает в своей задаче tokio: уход клиента не бросит её посередине.
async fn run(app: Shared, id: u64, live: Live, session: Vec<u8>, socket: WebSocket) {
    // Из панели могли выйти, пока соединение переключалось на WebSocket.
    if !crate::auth::session_alive(&app, &session).await {
        return;
    }
    let viewer = live.terminal.attach(session);
    let (sink, stream) = socket.split();
    // Два независимых направления: вставка большого текста ждёт окна, пока оболочка
    // не выведет эхо, а его должен забирать `output`.
    tokio::select! {
        _ = output(&app, id, &live, viewer, sink) => {}
        _ = input(id, &live, stream) => {}
    }
    if let Some(seen) = live.terminal.detach(viewer) {
        app.hub.seen(live.conn, id, &seen);
        close_if_abandoned(app, id, live.terminal);
    }
}

async fn output(
    app: &Shared,
    id: u64,
    live: &Live,
    viewer: u64,
    mut sink: SplitSink<WebSocket, Message>,
) {
    let mut ping = tokio::time::interval(PING_EVERY);
    loop {
        let (message, last) = tokio::select! {
            _ = ping.tick() => (Message::Ping(Default::default()), false),
            next = live.terminal.next(viewer) => match next {
                Next::Chunk { stream, bytes, owed } => {
                    if owed {
                        app.hub.seen(live.conn, id, &[(stream, bytes.len() as u64)]);
                    }
                    let mut message = Vec::with_capacity(bytes.len() + 1);
                    message.push(stream);
                    message.extend_from_slice(&bytes);
                    (Message::Binary(message.into()), false)
                }
                Next::Ended(text) => (Message::Text(text.into()), true),
                Next::Replaced => {
                    let close = CloseFrame { code: CLOSE_REPLACED, reason: "replaced".into() };
                    let _ = timeout(SEND_LIMIT, sink.send(Message::Close(Some(close)))).await;
                    return;
                }
            },
        };
        if !matches!(timeout(SEND_LIMIT, sink.send(message)).await, Ok(Ok(()))) {
            return;
        }
        if last {
            let _ = timeout(SEND_LIMIT, sink.close()).await;
            return;
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
enum FromBrowser {
    Resize { cols: u16, rows: u16 },
    Eof,
}

async fn input(id: u64, live: &Live, mut stream: SplitStream<WebSocket>) {
    while let Ok(Some(Ok(message))) = timeout(SILENCE, stream.next()).await {
        let sent = match message {
            Message::Binary(bytes) => match bytes.split_first() {
                Some((&STREAM_STDIN, bytes)) => {
                    live.window.send(&live.down, id, STREAM_STDIN, bytes).await
                }
                _ => return,
            },
            Message::Text(text) => {
                let control = match serde_json::from_str(&text) {
                    Ok(FromBrowser::Resize { cols, rows })
                        if (1..=1000).contains(&cols) && (1..=1000).contains(&rows) =>
                    {
                        Control::Event(Event {
                            id,
                            name: "resize".into(),
                            data: json!({"cols": cols, "rows": rows}),
                        })
                    }
                    Ok(FromBrowser::Eof) => Control::Eof(Eof {
                        id,
                        stream: STREAM_STDIN,
                    }),
                    _ => return,
                };
                live.down.send(Down::Control(control)).await.is_ok()
            }
            Message::Close(_) => return,
            Message::Ping(_) | Message::Pong(_) => true,
        };
        if !sent {
            // Задача кончилась; `output` ещё должен дослать хвост и `done`.
            std::future::pending::<()>().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk(bytes: &[u8], owed: bool) -> Option<Next> {
        Some(Next::Chunk {
            stream: 1,
            bytes: bytes.to_vec(),
            owed,
        })
    }

    #[test]
    fn replay_credit_and_replacement() {
        let t = Terminal::new(vec![1]);
        assert_eq!(t.push(1, b"a"), [(1, 1)], "без вкладки сразу");
        let first = t.attach(vec![1]);
        assert_eq!(t.poll(first), chunk(b"a", false));
        assert!(t.push(1, b"bc").is_empty(), "ждёт вкладку");
        assert_eq!(t.poll(first), chunk(b"bc", true));
        t.push(1, b"d");
        let second = t.attach(vec![2]);
        assert_eq!(t.poll(first), Some(Next::Replaced));
        assert_eq!(t.detach(first), None);
        assert_eq!(t.poll(second), chunk(b"a", false));
        assert_eq!(t.poll(second), chunk(b"bc", false), "уже оплачен");
        t.push(1, b"e");
        t.end("конец".into());
        assert_eq!(t.poll(second), chunk(b"d", true));
        assert_eq!(t.detach(second), Some(vec![(1, 1)]), "остался только e");
        assert_eq!(t.detach(second), None);
        assert!(!t.logout(&[1]) && t.logout(&[2]));
    }

    #[test]
    fn keeps_last_part_and_credits_dropped() {
        let t = Terminal::new(vec![]);
        let viewer = t.attach(vec![]);
        let big = vec![7; 32 * 1024];
        let mut seen = 0;
        for _ in 0..10 {
            seen += t.push(1, &big).iter().map(|s| s.1).sum::<u64>();
        }
        assert_eq!(seen, 2 * 32 * 1024);
        assert!(lock(&t.screen).bytes <= KEEP);
        for _ in 0..8 {
            assert_eq!(t.poll(viewer), chunk(&big, true));
        }
        assert_eq!(t.poll(viewer), None);
        t.end("x".into());
        assert_eq!(t.poll(viewer), Some(Next::Ended("x".into())));
    }

    #[test]
    fn abandoned_only_without_newer_viewer() {
        let t = Terminal::new(vec![]);
        assert!(t.abandoned(0));
        let v = t.attach(vec![]);
        assert!(!t.abandoned(0) && !t.abandoned(v));
        t.detach(v);
        assert!(!t.abandoned(0) && t.abandoned(v));
    }
}
