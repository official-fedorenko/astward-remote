//! Соединение агента: WebSocket, Noise, `hello`, затем цикл сообщений.

use crate::{
    artifacts::{self, Receiving},
    flow::{feed, Down, DownTx, Feed, Window},
    hub::{Data, Joined},
    inputs,
    machines::{self, Admission},
    modules,
    net::client_ip,
    queue,
    storage::valid_sha256,
    tasks, updates,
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
    frame::{AGENT_ID_BASE, ID_LIMIT, STREAM_RESULT, STREAM_STDIN},
    msg::{
        Credit, ErrorMsg, Event, Id, ModuleManifest, ModuleName, Reject, SignedManifest, UpdateGet,
        Welcome,
    },
    Control, Frame, ParseError, PROTO_MAX, PROTO_MIN,
};
use std::{
    collections::{HashMap, HashSet},
    net::SocketAddr,
    sync::Arc,
    time::Duration,
};
use tokio::{
    sync::mpsc,
    time::{sleep_until, timeout, Instant},
};

const RETRY_AFTER_S: u64 = 3600;
const MAX_REF: usize = 64;
const MAX_TRANSFERS: usize = 4;
/// Простой передачи бинарника, после которого она прекращается.
const TRANSFER_IDLE: Duration = Duration::from_secs(60);
const OUT_QUEUE: usize = 256;
/// Места в очереди записи, которые данные не занимают: они для управляющих сообщений.
const OUT_RESERVE: usize = 192;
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
    /// Протокол не подходит: соединение нужно только для этого обновления.
    update: Option<SignedManifest>,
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
    let key = app.sign_key;
    let (admission, update) = app
        .db
        .call({
            let ip = ip.to_owned();
            move |c| {
                let admission = machines::admit(c, &peer, hello, &ip, now())?;
                let update = match admission {
                    Admission::Outdated { machine } => {
                        updates::for_machine(c, key, machine, now())?
                    }
                    _ => None,
                };
                Ok((admission, update))
            }
        })
        .await
        .ok()?;
    let reject = |code: &str, update| {
        log!("агент с {ip} отклонён: {code}");
        Control::Reject(Reject {
            code: code.into(),
            server_min: PROTO_MIN,
            server_max: PROTO_MAX,
            update,
            retry_after_s: RETRY_AFTER_S,
        })
    };
    let (reply, machine) = match admission {
        Admission::Accepted { machine, proto } => (
            Control::Welcome(Welcome {
                proto,
                server_time: now() as u64,
            }),
            Some(machine),
        ),
        Admission::Outdated { machine } => (
            reject("proto_unsupported", update.is_some()),
            update.is_some().then_some(machine),
        ),
        Admission::Rejected(code) => (reject(code, false), None),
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
        update,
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

async fn serve(app: &Shared, ready: Ready) {
    let Ready {
        socket,
        session,
        machine,
        update,
    } = ready;
    let full = update.is_none();
    let (down, down_rx) = mpsc::channel(8);
    let Some(Joined { conn, commands }) = app.hub.join(machine, down.clone(), full) else {
        return;
    };
    app.events.machine(machine);
    // Ключ могли отозвать между проверкой и `join`, тогда `kick` нас не застал.
    let allowed = app
        .db
        .call(move |c| machines::active(c, machine))
        .await
        .unwrap_or(false);
    if allowed {
        let (sink, stream) = socket.split();
        // Пишет отдельная задача, поэтому чтение не ждёт записи.
        let (out, wires) = mpsc::channel(OUT_QUEUE);
        let mut writer = tokio::spawn(write_all(sink, wires, app.timing.dead_after));
        if full {
            let _ = queue::call(app, move |app, c, at, out| {
                queue::pump(app, c, machine, at, out)
            })
            .await;
        }
        let mut link = Link {
            app,
            session,
            machine,
            conn,
            out,
            down,
            files: HashMap::new(),
            failed: HashMap::new(),
            asked: HashSet::new(),
            transfers: HashMap::new(),
            full,
        };
        let why = link.run(update, stream, commands, down_rx).await;
        log!("машина {machine}: соединение закрыто: {why}");
        link.close().await;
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
    app.events.machine(machine);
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
    app: &'a Shared,
    session: Session,
    machine: i64,
    conn: u64,
    out: mpsc::Sender<Vec<u8>>,
    down: DownTx,
    /// Артефакты, которые сейчас принимаются.
    files: HashMap<u64, Receiving>,
    /// Задачи, у которых артефакт не сохранён, с кодом ошибки.
    failed: HashMap<u64, artifacts::Fail>,
    /// Модули, манифест которых сервер запросил.
    asked: HashSet<String>,
    /// Бинарники, которые агент сейчас скачивает.
    transfers: HashMap<u64, Arc<Window>>,
    /// `false`: от агента с чужим протоколом принимаем только нужное для обновления.
    full: bool,
}

type Step = Result<(), &'static str>;

/// Данные ждут свободного места в очереди записи, управляющие сообщения нет.
async fn next_down(out: &mpsc::Sender<Vec<u8>>, down: &mut mpsc::Receiver<Down>) -> Option<Down> {
    drop(out.reserve_many(OUT_RESERVE).await.ok()?);
    down.recv().await
}

impl Link<'_> {
    async fn run(
        &mut self,
        update: Option<SignedManifest>,
        mut stream: SplitStream<WebSocket>,
        mut commands: mpsc::Receiver<Control>,
        mut down: mpsc::Receiver<Down>,
    ) -> &'static str {
        let first = match update {
            Some(update) => self.send(&Control::UpdateOffer(update)),
            None => self.ask_manifests().await,
        };
        if let Err(why) = first {
            return why;
        }
        let dead_after = self.app.timing.dead_after;
        let mut deadline = Instant::now() + dead_after;
        loop {
            let step = tokio::select! {
                command = commands.recv() => match command {
                    Some(msg) => self.send(&msg),
                    None => Err("заменено, отозвано или сервер остановлен"),
                },
                item = next_down(&self.out, &mut down) => match item {
                    Some(Down::Control(msg)) => self.send(&msg),
                    Some(Down::Data { id, stream, bytes }) => {
                        self.send_frame(&Frame::Data { id, stream, bytes: &bytes })
                    }
                    None => Err("запись остановилась"),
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

    async fn close(self) {
        for window in self.transfers.values() {
            window.close();
        }
        for file in self.files.into_values() {
            file.abandon(self.app).await;
        }
    }

    fn send_frame(&mut self, frame: &Frame) -> Step {
        let plain = frame.encode().map_err(|_| "кадр не кодируется")?;
        let wire = self.session.encrypt(&plain).map_err(|_| "ошибка Noise")?;
        self.enqueue(wire)
    }

    fn enqueue(&mut self, wire: Vec<u8>) -> Step {
        // Ждать место нельзя: чтение остановилось бы вместе с записью.
        self.out
            .try_send(wire)
            .map_err(|_| "агент не читает сообщения")
    }

    fn send(&mut self, msg: &Control) -> Step {
        let wire = seal(&mut self.session, msg).ok_or("сообщение не кодируется")?;
        self.enqueue(wire)
    }

    async fn receive(&mut self, wire: &[u8]) -> Step {
        let plain = self.session.decrypt(wire).map_err(|_| "ошибка Noise")?;
        match Frame::decode(&plain).map_err(|_| "неверный кадр")? {
            Frame::Control(json) => self.control(json).await,
            Frame::Data { bytes: [], .. } => Err("пустой кадр данных"),
            Frame::Data { id, stream, bytes } => {
                match self.app.hub.data(self.conn, id, stream, bytes) {
                    Data::Ignored => Ok(()),
                    Data::Taken(credits) => {
                        if stream == STREAM_RESULT {
                            self.artifact_bytes(id, bytes).await;
                        }
                        for credit in credits {
                            self.send(&Control::Credit(credit))?;
                        }
                        Ok(())
                    }
                    Data::Violation => Err("агент вышел за окно"),
                }
            }
        }
    }

    async fn artifact_begin(&mut self, m: Event) {
        if !self.app.hub.artifact(self.conn, m.id, true) {
            return;
        }
        self.artifact_end(m.id).await;
        self.app.hub.artifact(self.conn, m.id, true);
        match artifacts::begin(self.app, m.id, m.data).await {
            Ok(file) => {
                self.files.insert(m.id, file);
            }
            Err(code) => self.artifact_failed(m.id, code),
        }
    }

    async fn artifact_bytes(&mut self, id: u64, bytes: &[u8]) {
        let Some(file) = self.files.get_mut(&id) else {
            return;
        };
        if let Err(code) = file.write(bytes).await {
            self.artifact_failed(id, code);
            if let Some(file) = self.files.remove(&id) {
                file.abandon(self.app).await;
            }
        }
    }

    async fn artifact_end(&mut self, id: u64) {
        self.app.hub.artifact(self.conn, id, false);
        if let Some(file) = self.files.remove(&id) {
            if let Err(code) = file.finish(self.app).await {
                self.artifact_failed(id, code);
            }
        }
    }

    /// Остальные байты файла отбрасываются, а задача закончится ошибкой: молча потерять
    /// файл нельзя.
    fn artifact_failed(&mut self, id: u64, code: artifacts::Fail) {
        log!("задача {id}: артефакт не сохранён: {code}");
        self.failed.entry(id).or_insert(code);
    }

    async fn ask_manifests(&mut self) -> Step {
        for name in modules::unknown(self.app, self.machine).await {
            if self.asked.insert(name.clone()) {
                self.send(&Control::ModuleDescribe(ModuleName { name }))?;
            }
        }
        Ok(())
    }

    async fn manifest(&mut self, m: ModuleManifest) {
        if !self.asked.remove(&m.name) {
            return;
        }
        let (machine, key, name) = (self.machine, self.app.sign_key, m.name.clone());
        let learned = self
            .app
            .db
            .call(move |c| modules::learn(c, machine, &m, key))
            .await;
        match learned {
            Ok(true) => self.app.events.module(&name),
            _ => log!("машина {machine}: манифест модуля {name:?} не принят"),
        }
    }

    /// Раздача бинарника. Отказ: `update_end` раньше `size` байт.
    async fn update_get(&mut self, m: UpdateGet) -> Step {
        let id = m.id;
        self.transfers.retain(|_, w| !w.is_closed());
        if !(AGENT_ID_BASE..ID_LIMIT).contains(&id) || self.transfers.contains_key(&id) {
            return Err("неверный id передачи");
        }
        let sha256 = m.sha256;
        let machine = self.machine;
        let found = if self.transfers.len() < MAX_TRANSFERS && valid_sha256(&sha256) {
            let wanted = sha256.clone();
            let found = self.app.db.call(move |c| {
                let Some(size) = modules::package_size(c, &wanted)? else {
                    return Ok(None);
                };
                Ok(Some((size, updates::loading(c, machine, &wanted, now())?)))
            });
            found.await.ok().flatten()
        } else {
            None
        };
        let Some((size, update)) = found else {
            return self.send(&Control::UpdateEnd(Id { id }));
        };
        if update == Some(true) {
            self.app.events.machine(machine);
        }
        let window = Arc::new(Window::default());
        self.transfers.insert(id, window.clone());
        let app = self.app.clone();
        let (down, path) = (self.down.clone(), self.app.storage.package(&sha256));
        tokio::spawn(async move {
            let job = Feed {
                path: &path,
                id,
                stream: STREAM_RESULT,
                from: 0,
                size,
                idle: TRANSFER_IDLE,
            };
            match feed(job, &window, &down).await {
                // До `update_end`: после него агент вправе сразу переподключиться.
                Ok(()) if update.is_some() => {
                    let _ = app.db.call(move |c| updates::loaded(c, machine)).await;
                }
                Ok(()) => {}
                Err(e) => log!("передача бинарника прервана: {e}"),
            }
            window.close();
            let _ = down
                .send(Down::Control(Control::UpdateEnd(Id { id })))
                .await;
        });
        Ok(())
    }

    fn credit(&mut self, m: Credit) {
        if m.id >= AGENT_ID_BASE {
            if let Some(window) = self.transfers.get(&m.id) {
                window.grant(m.bytes);
            }
        } else if m.stream == STREAM_STDIN {
            self.app.hub.grant(self.conn, m.id, m.bytes);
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
        let for_update = matches!(
            msg,
            Control::Ping(_) | Control::Credit(_) | Control::UpdateGet(_) | Control::Error(_)
        );
        if !self.full && !for_update {
            return Ok(());
        }
        match msg {
            Control::Ping(seq) => return self.send(&Control::Pong(seq)),
            Control::Modules(m) => {
                let machine = self.machine;
                let _ = app
                    .db
                    .call(move |c| machines::set_modules(c, machine, m.modules))
                    .await;
                app.events.machine(machine);
                self.asked.clear();
                return self.ask_manifests().await;
            }
            Control::Accepted(m) => {
                if app.hub.accepted(conn, m.id) {
                    tasks::running(app, m.id).await;
                }
            }
            Control::Done(done) => {
                let id = done.id;
                if let Some(file) = self.files.remove(&id) {
                    file.abandon(app).await;
                    self.artifact_failed(id, artifacts::BAD);
                }
                let failed = self.failed.remove(&id);
                tasks::done(app, conn, done, failed).await;
            }
            Control::Eof(m) if m.stream == STREAM_RESULT => self.artifact_end(m.id).await,
            Control::Event(m) if m.name == "artifact" => self.artifact_begin(m).await,
            Control::Event(m) if m.name == "resume" => {
                if let Some((input, window)) = app.hub.take_input(conn, m.id) {
                    let down = self.down.clone();
                    tokio::spawn(inputs::resume(input, m.id, m.data, window, down));
                }
            }
            Control::Credit(m) => self.credit(m),
            Control::UpdateGet(m) => return self.update_get(m).await,
            Control::ModuleManifest(m) => self.manifest(m).await,
            Control::Error(m) => {
                let (mut code, mut about) = (m.code, m.reference);
                clip(&mut code, MAX_REF);
                clip(&mut about, MAX_REF);
                log!(
                    "машина {}: агент сообщил {code:?} о {about:?}",
                    self.machine
                );
                if code.starts_with("update_") {
                    let machine = self.machine;
                    let changed = app
                        .db
                        .call(move |c| updates::reported(c, machine, &code, &about, now()))
                        .await;
                    if changed.unwrap_or(false) {
                        app.events.machine(machine);
                    }
                }
            }
            // Остальные `eof` и `event` ничего не меняют, прочее агент слать не должен.
            _ => {}
        }
        Ok(())
    }
}
