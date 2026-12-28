//! Соединение агента: WebSocket, Noise, `hello`, затем цикл сообщений.

use crate::{
    hub::Data,
    machines::{self, Admission},
    net::client_ip,
    tasks,
    util::{clip, log, now},
    App, Shared,
};
use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        ConnectInfo, State,
    },
    http::HeaderMap,
    response::Response,
    routing::get,
    Router,
};
use futures_util::{
    stream::{SplitSink, SplitStream},
    SinkExt, StreamExt,
};
use homectl_noise::{accept, Session, MAX_MESSAGE};
use homectl_proto::{
    frame::STREAM_RESULT,
    msg::{Credit, ErrorMsg, Reject, Welcome},
    Control, Frame, ParseError, PROTO_MAX, PROTO_MIN,
};
use std::{net::SocketAddr, time::Duration};
use tokio::{
    sync::mpsc,
    time::{sleep_until, timeout, Instant},
};

const RETRY_AFTER_S: u64 = 3600;
const MAX_REF: usize = 64;
/// На отправку остатка и закрывающий кадр. Дольше ждать нельзя: сокет отозванной
/// или нарушившей протокол машины остался бы открытым.
const CLOSE_WAIT: Duration = Duration::from_secs(1);

pub fn router(app: Shared) -> Router {
    Router::new().route("/agent", get(upgrade)).with_state(app)
}

async fn upgrade(
    State(app): State<Shared>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    let ip = client_ip(peer, &headers);
    let mut pending = app.pending.enter(ip);
    ws.max_message_size(MAX_MESSAGE)
        .max_frame_size(MAX_MESSAGE)
        .on_upgrade(move |socket| async move {
            let ip = ip.to_string();
            let hello = tokio::select! {
                r = timeout(app.timing.handshake, handshake(&app, socket, &ip)) => r.unwrap_or(None),
                _ = pending.evicted() => None,
            };
            drop(pending);
            if let Some(ready) = hello {
                serve(&app, ready).await;
            }
        })
}

struct Ready {
    socket: WebSocket,
    session: Session,
    machine: i64,
}

/// До принятого `hello` чужие соединения и задачи не затрагиваются: первое сообщение
/// Noise IK можно повторить, оно личность не доказывает.
async fn handshake(app: &App, mut socket: WebSocket, ip: &str) -> Option<Ready> {
    let first = next_binary(&mut socket).await?;
    let noise = accept(&app.key.private, &first).ok()?;
    let (peer, mut session) = (noise.peer, noise.session);
    socket
        .send(Message::Binary(noise.reply.into()))
        .await
        .ok()?;

    let plain = session.decrypt(&next_binary(&mut socket).await?).ok()?;
    let Ok(Frame::Control(json)) = Frame::decode(&plain) else {
        return None;
    };
    let Ok(Control::Hello(hello)) = Control::parse(json) else {
        return None;
    };
    let admission = app
        .db
        .call({
            let ip = ip.to_owned();
            move |c| machines::admit(c, &peer, hello, &ip, now())
        })
        .await
        .ok()?;
    let (reply, machine) = match admission {
        Admission::Accepted { machine, proto } => (
            Control::Welcome(Welcome {
                proto,
                server_time: now() as u64,
            }),
            Some(machine),
        ),
        Admission::Rejected(code) => {
            log!("агент с {ip} отклонён: {code}");
            // `update: true` появится вместе с раздачей обновлений: сейчас предложить нечего.
            (
                Control::Reject(Reject {
                    code: code.into(),
                    server_min: PROTO_MIN,
                    server_max: PROTO_MAX,
                    update: false,
                    retry_after_s: RETRY_AFTER_S,
                }),
                None,
            )
        }
    };
    let wire = seal(&mut session, &reply)?;
    socket.send(Message::Binary(wire.into())).await.ok()?;
    let Some(machine) = machine else {
        let _ = socket.send(Message::Close(None)).await;
        return None;
    };
    Some(Ready {
        socket,
        session,
        machine,
    })
}

async fn next_binary(socket: &mut WebSocket) -> Option<Vec<u8>> {
    loop {
        match socket.recv().await?.ok()? {
            Message::Binary(b) => return Some(b.into()),
            Message::Ping(_) | Message::Pong(_) => {}
            Message::Text(_) | Message::Close(_) => return None,
        }
    }
}

fn seal(session: &mut Session, msg: &Control) -> Option<Vec<u8>> {
    let json = msg.to_json().ok()?;
    let frame = Frame::Control(&json).encode().ok()?;
    session.encrypt(&frame).ok()
}

async fn serve(app: &App, ready: Ready) {
    let Ready {
        socket,
        session,
        machine,
    } = ready;
    let Some((conn, commands)) = app.hub.join(machine) else {
        return;
    };
    // Ключ могли отозвать между проверкой и `join`, тогда `kick` нас не застал.
    let allowed = app
        .db
        .call(move |c| machines::active(c, machine))
        .await
        .unwrap_or(false);
    if allowed {
        let (sink, stream) = socket.split();
        // Пишет отдельная задача, поэтому чтение не ждёт записи.
        let (out, wires) = mpsc::channel(256);
        let mut writer = tokio::spawn(write_all(sink, wires, app.timing.dead_after));
        let mut link = Link {
            app,
            session,
            machine,
            conn,
            out,
        };
        let why = link.run(stream, commands).await;
        log!("машина {machine}: соединение закрыто: {why}");
        drop(link);
        tokio::spawn(async move {
            if timeout(CLOSE_WAIT, &mut writer).await.is_err() {
                writer.abort();
            }
        });
    }
    tasks::lose(app, app.hub.leave(machine, conn)).await;
    let _ = app
        .db
        .call(move |c| machines::seen(c, machine, now()))
        .await;
    app.hub.left();
}

async fn write_all(
    mut sink: SplitSink<WebSocket, Message>,
    mut wires: mpsc::Receiver<Vec<u8>>,
    limit: Duration,
) {
    while let Some(wire) = wires.recv().await {
        if !matches!(
            timeout(limit, sink.send(Message::Binary(wire.into()))).await,
            Ok(Ok(()))
        ) {
            return;
        }
    }
    let _ = sink.close().await;
}

struct Link<'a> {
    app: &'a App,
    session: Session,
    machine: i64,
    conn: u64,
    out: mpsc::Sender<Vec<u8>>,
}

type Step = Result<(), &'static str>;

impl Link<'_> {
    async fn run(
        &mut self,
        mut stream: SplitStream<WebSocket>,
        mut commands: mpsc::Receiver<Control>,
    ) -> &'static str {
        let dead_after = self.app.timing.dead_after;
        let mut deadline = Instant::now() + dead_after;
        loop {
            let step = tokio::select! {
                command = commands.recv() => match command {
                    Some(msg) => self.send(&msg),
                    None => Err("заменено, отозвано или сервер остановлен"),
                },
                message = stream.next() => match message {
                    Some(Ok(Message::Binary(wire))) => {
                        let step = self.receive(&wire).await;
                        deadline = Instant::now() + dead_after;
                        step
                    }
                    Some(Ok(Message::Ping(_) | Message::Pong(_))) => Ok(()),
                    Some(Ok(Message::Text(_))) => Err("текстовое сообщение"),
                    Some(Ok(Message::Close(_))) | None => Err("закрыто агентом"),
                    Some(Err(_)) => Err("обрыв или слишком большое сообщение"),
                },
                _ = sleep_until(deadline) => Err("тишина"),
            };
            if let Err(why) = step {
                return why;
            }
        }
    }

    fn send(&mut self, msg: &Control) -> Step {
        let wire = seal(&mut self.session, msg).ok_or("сообщение не кодируется")?;
        // Ждать место нельзя: чтение остановилось бы вместе с записью.
        self.out
            .try_send(wire)
            .map_err(|_| "агент не читает сообщения")
    }

    async fn receive(&mut self, wire: &[u8]) -> Step {
        let plain = self.session.decrypt(wire).map_err(|_| "ошибка Noise")?;
        match Frame::decode(&plain).map_err(|_| "неверный кадр")? {
            Frame::Control(json) => self.control(json).await,
            Frame::Data { bytes: [], .. } => Err("пустой кадр данных"),
            Frame::Data { id, stream, bytes } => {
                match self.app.hub.data(self.conn, id, stream, bytes) {
                    Data::Nothing => Ok(()),
                    Data::Credit(bytes) => {
                        self.send(&Control::Credit(Credit { id, stream, bytes }))
                    }
                    Data::Violation => Err("агент вышел за окно"),
                }
            }
        }
    }

    async fn control(&mut self, json: &[u8]) -> Step {
        let msg = match Control::parse(json) {
            Ok(msg) => msg,
            Err(ParseError::UnknownType(mut reference)) => {
                clip(&mut reference, MAX_REF);
                return self.send(&Control::Error(ErrorMsg {
                    code: "unknown_type".into(),
                    reference,
                }));
            }
            Err(ParseError::Invalid(_)) => return Err("неверное сообщение"),
        };
        let (app, conn) = (self.app, self.conn);
        match msg {
            Control::Ping(seq) => return self.send(&Control::Pong(seq)),
            Control::Modules(m) => {
                let machine = self.machine;
                let _ = app
                    .db
                    .call(move |c| machines::set_modules(c, machine, m.modules))
                    .await;
            }
            Control::Accepted(m) => {
                if app.hub.accepted(conn, m.id) {
                    tasks::running(app, m.id).await;
                }
            }
            Control::Done(done) => tasks::done(app, conn, done).await,
            Control::Eof(m) if m.stream == STREAM_RESULT => app.hub.artifact(conn, m.id, false),
            // Само содержимое файлов начнёт сохраняться вместе с артефактами.
            Control::Event(m) if m.name == "artifact" => app.hub.artifact(conn, m.id, true),
            Control::Error(m) => {
                let (mut code, mut about) = (m.code, m.reference);
                clip(&mut code, MAX_REF);
                clip(&mut about, MAX_REF);
                log!(
                    "машина {}: агент сообщил {code:?} о {about:?}",
                    self.machine
                );
            }
            // `eof` и `event` терминала, `credit` на вход, `update_get` и манифесты модулей
            // получат обработчики на своих этапах; остальное агент слать не должен.
            _ => {}
        }
        Ok(())
    }
}
