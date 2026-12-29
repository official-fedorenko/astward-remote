//! Живой терминал и живой экран: одна вкладка браузера на задачу. У терминала хранятся последние
//! 256 КиБ вывода, у экрана ничего: старый кадр никому не нужен.

use crate::{
    api::{parse_id, ApiError, IdPath},
    auth::{session_alive, Actor},
    events::{SEND_LIMIT, SILENCE},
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
const MAX_CHUNK: usize = 32 * 1024;
/// Куски из разных потоков не склеиваются, поэтому ограничено и их число.
const MAX_CHUNKS: usize = 1024;
const MAX_MESSAGE: usize = 64 * 1024;
/// Картинка и курсор модуля `screen`.
const STREAM_SCREEN: u8 = 4;
/// Сообщение вкладки экрана уходит модулю одним куском: в нём только целые записи.
const MAX_SCREEN_INPUT: usize = 16 * 1024;
/// Код закрытия: терминал открыт в другой вкладке. Панель не должна переподключаться сама,
/// иначе две вкладки отбирали бы его друг у друга.
const CLOSE_REPLACED: u16 = 4001;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum View {
    Terminal,
    Screen,
}

pub struct Terminal {
    view: View,
    screen: Mutex<Screen>,
    wake: Notify,
    /// Порядок того, что уходит модулю экрана: смена вкладки и ввод. Иначе из двух вкладок,
    /// подключившихся разом, модуль мог бы запомнить не ту.
    order: tokio::sync::Mutex<()>,
}

struct Screen {
    chunks: VecDeque<Chunk>,
    /// Сколько байт вывода было до первого куска в `chunks`.
    base: u64,
    bytes: usize,
    /// Растёт при каждом подключении.
    epoch: u64,
    viewer: Option<Viewer>,
    session: Vec<u8>,
    ended: Option<String>,
}

/// Подключённая вкладка. Места считаются в байтах от начала вывода.
#[derive(Clone, Copy)]
struct Viewer {
    id: u64,
    at: u64,
    /// Конец повтора, о котором вкладке ещё не сказали.
    replay: Option<u64>,
    /// Только у экрана.
    stage: Stage,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stage {
    /// Модуль ещё не ответил, что начал для этой вкладки с целой записи.
    Asked,
    /// Ответил, вкладка об этом не знает.
    Answered,
    Live,
}

struct Chunk {
    stream: u8,
    bytes: Vec<u8>,
    /// Сколько последних байт вкладка ещё не забрала: `credit` за них не выдан.
    owed: usize,
}

/// Байты потоков, за которые пора выдать `credit`.
pub type Seen = Vec<(u8, u64)>;

#[derive(Debug, PartialEq, Eq)]
enum Next {
    Chunk {
        stream: u8,
        bytes: Vec<u8>,
        /// За сколько из них пора выдать `credit`.
        owed: u64,
    },
    /// Дальше идёт новый вывод.
    Replayed,
    /// Дальше идёт поток экрана с целой записи.
    Live,
    Replaced,
    Ended(String),
}

impl Terminal {
    pub fn new(view: View, session: Vec<u8>) -> Arc<Self> {
        Arc::new(Self {
            view,
            order: tokio::sync::Mutex::new(()),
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
        let mut seen = Seen::new();
        if self.view == View::Screen {
            let live = s.viewer.is_some_and(|v| v.stage != Stage::Asked);
            if stream != STREAM_SCREEN || !live {
                return vec![(stream, bytes.len() as u64)];
            }
        }
        let owed = if s.viewer.is_some() {
            bytes.len()
        } else {
            seen.push((stream, bytes.len() as u64));
            0
        };
        s.bytes += bytes.len();
        // Программа может печатать по байту: отдельный кусок на каждый обошёлся бы дорого.
        match s.chunks.back_mut() {
            Some(last) if last.stream == stream && last.bytes.len() + bytes.len() <= MAX_CHUNK => {
                last.bytes.extend_from_slice(bytes);
                last.owed += owed;
            }
            _ => s.chunks.push_back(Chunk {
                stream,
                bytes: bytes.to_vec(),
                owed,
            }),
        }
        // У экрана объём ограничен окном: `credit` выдаётся, только когда вкладка забрала.
        // Выбросить кусок из середины нельзя, записи потеряли бы границы.
        while self.view == View::Terminal && (s.bytes > KEEP || s.chunks.len() > MAX_CHUNKS) {
            let Some(old) = s.chunks.pop_front() else {
                break;
            };
            s.bytes -= old.bytes.len();
            s.base += old.bytes.len() as u64;
            if old.owed > 0 {
                seen.push((old.stream, old.owed as u64));
            }
        }
        drop(s);
        self.wake.notify_waiters();
        seen
    }

    /// Номер вкладки и то, что не забрала прежняя вкладка экрана.
    fn attach(&self, session: Vec<u8>) -> (u64, Seen) {
        let mut s = lock(&self.screen);
        s.epoch += 1;
        let seen = self.leave(&mut s);
        s.viewer = Some(Viewer {
            id: s.epoch,
            at: s.base,
            replay: Some(s.base + s.bytes as u64),
            stage: Stage::Asked,
        });
        s.session = session;
        let id = s.epoch;
        drop(s);
        self.wake.notify_waiters();
        (id, seen)
    }

    /// Экран без вкладки не хранит ничего.
    fn leave(&self, s: &mut Screen) -> Seen {
        if self.view == View::Terminal {
            return Seen::new();
        }
        let seen = s.settle();
        s.chunks.clear();
        s.bytes = 0;
        seen
    }

    /// Модуль экрана начал с целой записи для вкладки `id`.
    pub fn answered(&self, id: u64) {
        let mut s = lock(&self.screen);
        if let Some(v) = &mut s.viewer {
            if v.id == id && v.stage == Stage::Asked {
                v.stage = Stage::Answered;
                drop(s);
                self.wake.notify_waiters();
            }
        }
    }

    fn is_current(&self, id: u64) -> bool {
        lock(&self.screen).viewer.is_some_and(|v| v.id == id)
    }

    /// `None`: эту вкладку уже заменили.
    fn detach(&self, id: u64) -> Option<Seen> {
        let mut s = lock(&self.screen);
        s.viewer.filter(|v| v.id == id)?;
        s.viewer = None;
        Some(match self.view {
            View::Terminal => s.settle(),
            View::Screen => self.leave(&mut s),
        })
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
        let Some(mut viewer) = s.viewer.filter(|v| v.id == id) else {
            return Some(Next::Replaced);
        };
        if self.view == View::Screen {
            if viewer.stage == Stage::Answered {
                viewer.stage = Stage::Live;
                s.viewer = Some(viewer);
                return Some(Next::Live);
            }
            if let Some(chunk) = s.chunks.pop_front() {
                s.bytes -= chunk.bytes.len();
                return Some(Next::Chunk {
                    stream: chunk.stream,
                    owed: chunk.owed as u64,
                    bytes: chunk.bytes,
                });
            }
            return s.ended.clone().map(Next::Ended);
        }
        viewer.at = viewer.at.max(s.base);
        if viewer.replay.is_some_and(|end| viewer.at >= end) {
            viewer.replay = None;
            s.viewer = Some(viewer);
            return Some(Next::Replayed);
        }
        let mut skip = (viewer.at - s.base) as usize;
        for chunk in &mut s.chunks {
            let len = chunk.bytes.len();
            if skip >= len {
                skip -= len;
                continue;
            }
            // Последний кусок повтора мог дорасти новым выводом.
            let left = viewer.replay.map_or(len, |end| (end - viewer.at) as usize);
            let to = len.min(skip.saturating_add(left));
            let before = chunk.owed;
            chunk.owed = before.min(len - to);
            let next = Next::Chunk {
                stream: chunk.stream,
                bytes: chunk.bytes[skip..to].to_vec(),
                owed: (before - chunk.owed) as u64,
            };
            viewer.at += (to - skip) as u64;
            s.viewer = Some(viewer);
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
        let owed = self.chunks.iter_mut().filter(|c| c.owed > 0);
        owed.map(|c| (c.stream, std::mem::take(&mut c.owed) as u64))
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
                "терминал или экран закрыт, или его у задачи нет",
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
    if !session_alive(&app, &session).await {
        return;
    }
    let viewer = {
        let _order = live.terminal.order.lock().await;
        let (viewer, seen) = live.terminal.attach(session.clone());
        app.hub.seen(live.conn, id, &seen);
        tell_viewer(id, &live, viewer).await;
        viewer
    };
    let (sink, stream) = socket.split();
    // Два независимых направления: вставка большого текста ждёт окна, пока оболочка
    // не выведет эхо, а его должен забирать `output`.
    tokio::select! {
        _ = output(&app, id, &live, (viewer, &session), sink) => {}
        _ = input(id, &live, viewer, stream) => {}
    }
    let order = live.terminal.order.lock().await;
    let left = live.terminal.detach(viewer);
    if left.is_some() {
        tell_viewer(id, &live, 0).await;
    }
    drop(order);
    if let Some(seen) = left {
        app.hub.seen(live.conn, id, &seen);
        close_if_abandoned(app, id, live.terminal);
    }
}

/// Модулю экрана: кто теперь смотрит, 0 никто. Вызывать, держа `order`.
async fn tell_viewer(id: u64, live: &Live, viewer: u64) {
    if live.terminal.view == View::Screen {
        let event = Control::Event(Event {
            id,
            name: "viewer".into(),
            data: json!({"id": viewer}),
        });
        // Ошибка: машина ушла, конец задачи вкладка узнает обычным путём.
        let _ = live.down.send(Down::Control(event)).await;
    }
}

async fn output(
    app: &Shared,
    id: u64,
    live: &Live,
    (viewer, session): (u64, &[u8]),
    mut sink: SplitSink<WebSocket, Message>,
) {
    let mut ping = tokio::time::interval(app.timing.ping_every);
    loop {
        let (message, last) = tokio::select! {
            _ = ping.tick() => {
                // Срок сессии мог выйти при открытой вкладке.
                if !session_alive(app, session).await {
                    let _ = timeout(SEND_LIMIT, sink.close()).await;
                    return;
                }
                (Message::Ping(Default::default()), false)
            }
            next = live.terminal.next(viewer) => match next {
                Next::Chunk { stream, bytes, owed } => {
                    if owed > 0 {
                        app.hub.seen(live.conn, id, &[(stream, owed)]);
                    }
                    let mut message = Vec::with_capacity(bytes.len() + 1);
                    message.push(stream);
                    message.extend_from_slice(&bytes);
                    (Message::Binary(message.into()), false)
                }
                Next::Replayed => (Message::Text(json!({"t": "replayed"}).to_string().into()), false),
                Next::Live => (Message::Text(json!({"t": "live"}).to_string().into()), false),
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

/// Ввод для экрана. `None`: вкладка прислала недопустимое, иначе жива ли задача.
async fn screen_input(id: u64, live: &Live, viewer: u64, bytes: &[u8]) -> Option<bool> {
    if bytes.len() > MAX_SCREEN_INPUT {
        return None;
    }
    if bytes.is_empty() {
        return Some(true);
    }
    // Окна ждём без `order`: иначе занятый модуль не пустил бы новую вкладку.
    let Some(room) = live.window.room(bytes.len()).await else {
        return Some(false);
    };
    let _order = live.terminal.order.lock().await;
    // Опоздавшее нажатие прежней вкладки осталось бы зажатым у новой.
    if !live.terminal.is_current(viewer) {
        return Some(false);
    }
    let Ok(slot) = live.down.reserve().await else {
        return Some(false);
    };
    room.forget();
    slot.send(Down::Data {
        id,
        stream: STREAM_STDIN,
        bytes: bytes.to_vec(),
    });
    Some(true)
}

async fn input(id: u64, live: &Live, viewer: u64, mut stream: SplitStream<WebSocket>) {
    let screen = live.terminal.view == View::Screen;
    while let Ok(Some(Ok(message))) = timeout(SILENCE, stream.next()).await {
        let sent = match message {
            Message::Binary(bytes) => match bytes.split_first() {
                Some((&STREAM_STDIN, bytes)) if screen => {
                    match screen_input(id, live, viewer, bytes).await {
                        Some(sent) => sent,
                        None => return,
                    }
                }
                Some((&STREAM_STDIN, bytes)) => {
                    live.window.send(&live.down, id, STREAM_STDIN, bytes).await
                }
                _ => return,
            },
            Message::Text(_) if screen => return,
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

    fn chunk(bytes: &[u8], owed: u64) -> Option<Next> {
        Some(Next::Chunk {
            stream: 1,
            bytes: bytes.to_vec(),
            owed,
        })
    }

    #[test]
    fn replay_credit_and_replacement() {
        let t = Terminal::new(View::Terminal, vec![1]);
        assert_eq!(t.push(1, b"a"), [(1, 1)], "без вкладки сразу");
        let first = t.attach(vec![1]).0;
        assert_eq!(t.poll(first), chunk(b"a", 0));
        assert_eq!(t.poll(first), Some(Next::Replayed));
        assert!(t.push(1, b"bc").is_empty(), "ждёт вкладку");
        assert_eq!(t.poll(first), chunk(b"bc", 2));
        assert_eq!(t.poll(first), None);
        t.push(1, b"d");
        let second = t.attach(vec![2]).0;
        assert_eq!(t.poll(first), Some(Next::Replaced));
        assert_eq!(t.detach(first), None);
        t.push(1, b"e");
        assert_eq!(t.poll(second), chunk(b"abcd", 1), "bc уже оплачен");
        assert_eq!(t.poll(second), Some(Next::Replayed), "e уже не повтор");
        t.push(1, b"f");
        t.end("конец".into());
        assert_eq!(t.detach(second), Some(vec![(1, 2)]), "остались e и f");
        assert_eq!(t.detach(second), None);
        assert!(!t.logout(&[1]) && t.logout(&[2]));
    }

    #[test]
    fn new_terminal_has_nothing_to_replay() {
        let t = Terminal::new(View::Terminal, vec![]);
        let v = t.attach(vec![]).0;
        assert_eq!(t.poll(v), Some(Next::Replayed));
        assert_eq!(t.poll(v), None);
    }

    #[test]
    fn keeps_last_part_and_credits_dropped() {
        let t = Terminal::new(View::Terminal, vec![]);
        let viewer = t.attach(vec![]).0;
        assert_eq!(t.poll(viewer), Some(Next::Replayed));
        let big = vec![7; 32 * 1024];
        let mut seen = 0;
        for _ in 0..10 {
            seen += t.push(1, &big).iter().map(|s| s.1).sum::<u64>();
        }
        assert_eq!(seen, 2 * 32 * 1024);
        assert!(lock(&t.screen).bytes <= KEEP);
        for _ in 0..8 {
            assert_eq!(t.poll(viewer), chunk(&big, 32 * 1024));
        }
        assert_eq!(t.poll(viewer), None);
        t.end("x".into());
        assert_eq!(t.poll(viewer), Some(Next::Ended("x".into())));
    }

    #[test]
    fn single_bytes_are_joined() {
        let t = Terminal::new(View::Terminal, vec![]);
        for i in 0..KEEP {
            t.push(1, &[i as u8]);
        }
        assert_eq!(lock(&t.screen).chunks.len(), KEEP / MAX_CHUNK);
        let v = t.attach(vec![]).0;
        let mut got = Vec::new();
        while let Some(Next::Chunk { bytes, .. }) = t.poll(v) {
            got.extend(bytes);
        }
        assert!(got.len() == KEEP && got.iter().enumerate().all(|(i, b)| *b == i as u8));
        // Вкладка успевает забирать каждый байт: на память это не влияет.
        for _ in 0..KEEP {
            t.push(1, b"x");
            assert_eq!(t.poll(v), chunk(b"x", 1));
        }
        assert!(lock(&t.screen).chunks.len() <= KEEP / MAX_CHUNK + 1);
        for i in 0..10_000u32 {
            t.push(1 + (i % 2) as u8, b"y");
        }
        assert!(lock(&t.screen).chunks.len() <= MAX_CHUNKS);
    }

    #[test]
    fn screen_starts_from_whole_record_and_keeps_nothing() {
        let t = Terminal::new(View::Screen, vec![1]);
        assert_eq!(t.push(4, b"old"), [(4, 3)], "вкладки нет");
        let (first, seen) = t.attach(vec![1]);
        assert!(seen.is_empty());
        assert_eq!(t.push(4, b"half"), [(4, 4)], "модуль ещё не ответил");
        assert_eq!(t.poll(first), None);
        t.answered(first + 1);
        assert_eq!(t.push(4, b"half"), [(4, 4)], "ответ не этой вкладке");
        t.answered(first);
        assert!(t.push(4, b"ab").is_empty());
        assert_eq!(t.push(1, b"log"), [(1, 3)], "чужой поток");
        assert_eq!(t.poll(first), Some(Next::Live));
        let next = |bytes: &[u8]| {
            Some(Next::Chunk {
                stream: 4,
                bytes: bytes.to_vec(),
                owed: bytes.len() as u64,
            })
        };
        assert_eq!(t.poll(first), next(b"ab"));
        assert_eq!((t.poll(first), lock(&t.screen).bytes), (None, 0));
        t.answered(first);
        assert_eq!(t.poll(first), None, "второй ответ ничего не меняет");
        t.push(4, b"cd");
        let (second, seen) = t.attach(vec![1]);
        assert_eq!(seen, [(4, 2)], "прежняя не забрала");
        assert_eq!(t.poll(first), Some(Next::Replaced));
        assert_eq!(t.poll(second), None, "повтора нет");
        t.answered(second);
        // Больше окна агент не пришлёт, а внутри него ничего не теряется.
        let chunk = vec![7; MAX_CHUNK];
        for i in 0..8 {
            assert!(t.push(4, &chunk[i..]).is_empty() && t.push(4, &chunk[..i]).is_empty());
        }
        assert_eq!(t.poll(second), Some(Next::Live));
        let mut got = 0;
        while let Some(Next::Chunk { owed, .. }) = t.poll(second) {
            got += owed;
        }
        assert_eq!(got, 8 * MAX_CHUNK as u64);
        t.push(4, b"tail");
        t.end("конец".into());
        assert_eq!(t.poll(second), next(b"tail"));
        assert_eq!(t.poll(second), Some(Next::Ended("конец".into())));
        assert_eq!(t.detach(second), Some(vec![]));
        assert!(!t.abandoned(second), "закончена");
    }

    #[test]
    fn abandoned_only_without_newer_viewer() {
        let t = Terminal::new(View::Terminal, vec![]);
        assert!(t.abandoned(0));
        let v = t.attach(vec![]).0;
        assert!(!t.abandoned(0) && !t.abandoned(v));
        t.detach(v);
        assert!(!t.abandoned(0) && t.abandoned(v));
    }
}
