//! Соединение агента: WebSocket, Noise, `hello`, затем цикл сообщений.

use crate::{
    artifacts::{self, Receiving},
    flow::{feed, Down, DownTx, Feed, Window},
    hub::{Data, Joined},
    inputs,
    machines::{self, Admission},
    modules,
    net::client_ip,
    pair::{self, Verdict, Waiter},
    provision, queue,
    storage::valid_sha256,
    tasks, updates,
    util::{clip, log, now},
    Shared,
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
        Credit, ErrorMsg, Event, Hello, Id, ModuleManifest, ModuleName, Pair, Reject,
        SignedManifest, UpdateGet, Welcome,
    },
    Control, Frame, ParseError, PROTO_MAX, PROTO_MIN,
};
use std::{
    collections::{HashMap, HashSet},
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::Duration,
};
use tokio::{
    sync::mpsc,
    time::{sleep_until, timeout, Instant},
};

const RETRY_AFTER_S: u64 = 3600;
/// Заявку отклонили или ей не хватило места: повторяет человек, а не служба.
const PAIR_RETRY_S: u64 = 60;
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
            let stage = tokio::select! {
                r = timeout(app.timing.handshake, handshake(&app, socket, ip)) => r.unwrap_or(None),
                _ = pending.evicted() => None,
            };
            drop(pending);
            let ready = match stage {
                Some(Stage::Ready(ready)) => Some(*ready),
                Some(Stage::Waiting(waiting)) => wait_owner(&app, *waiting).await,
                None => None,
            };
            match ready {
                Some(ready) if ready.temporary => part(&app, ready).await,
                Some(ready) => serve(&app, ready).await,
                None => {}
            }
        })
}

struct Ready {
    socket: WebSocket,
    session: Session,
    machine: i64,
    /// Протокол не подходит: соединение нужно только для этого обновления.
    update: Option<SignedManifest>,
    /// Установщик: после `welcome` он уйдёт, а задачи получит поставленный агент.
    temporary: bool,
}

enum Stage {
    Ready(Box<Ready>),
    Waiting(Box<Waiting>),
}

/// Соединение машины, которую владелец ещё не подключил.
struct Waiting {
    socket: WebSocket,
    session: Session,
    peer: [u8; 32],
    hello: Hello,
    ip: IpAddr,
    waiter: Waiter,
}

/// До принятого `hello` чужие соединения и задачи не затрагиваются: первое сообщение
/// Noise IK можно повторить, оно личность не доказывает.
async fn handshake(app: &Shared, mut socket: WebSocket, ip: IpAddr) -> Option<Stage> {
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
    let temporary = hello.temporary;
    let entry = admit(app, peer, hello.clone(), ip).await?;
    let waiter = match entry {
        Entry::Wait(waiter) => waiter,
        Entry::Known(admission, update) => {
            let ready = enter(socket, session, ip, admission, update, temporary).await?;
            return Some(Stage::Ready(Box::new(ready)));
        }
    };
    Some(Stage::Waiting(Box::new(Waiting {
        socket,
        session,
        peer,
        hello,
        ip,
        waiter,
    })))
}

enum Entry {
    Known(Admission, Option<SignedManifest>),
    Wait(Waiter),
}

async fn admit(app: &Shared, peer: [u8; 32], hello: Hello, ip: IpAddr) -> Option<Entry> {
    let a = app.clone();
    let temporary = hello.temporary;
    let entry = app
        .db
        .call(move |c| {
            let at = now();
            Ok(
                match machines::admit(c, &peer, hello, &ip.to_string(), at)? {
                    Admission::Pair(who) => match pair::ask(&a, c, who, ip, at)? {
                        Ok(waiter) => Entry::Wait(waiter),
                        Err(code) => Entry::Known(Admission::Rejected(code), None),
                    },
                    // Обновляться установщику незачем, соединение закроется с отказом.
                    known if temporary => Entry::Known(known, None),
                    Admission::Outdated { machine, invited } => Entry::Known(
                        Admission::Outdated { machine, invited },
                        updates::for_machine(c, a.sign_key, machine, at)?,
                    ),
                    known => Entry::Known(known, None),
                },
            )
        })
        .await
        .ok()?;
    if let Entry::Known(
        Admission::Accepted { invited, .. } | Admission::Outdated { invited, .. },
        _,
    ) = entry
    {
        // Заявка этого же ключа, если она была, больше не нужна.
        if app.pairings.forget(&peer) {
            app.events.pairing();
        }
        if invited {
            app.events.installer();
        }
    }
    Some(entry)
}

/// Отвечает на `hello`. `None`: соединение дальше не нужно.
async fn enter(
    mut socket: WebSocket,
    mut session: Session,
    ip: IpAddr,
    admission: Admission,
    update: Option<SignedManifest>,
    temporary: bool,
) -> Option<Ready> {
    let reject = |code: &str, update, retry_after_s| {
        log!("агент с {ip} отклонён: {code}");
        Control::Reject(Reject {
            code: code.into(),
            server_min: PROTO_MIN,
            server_max: PROTO_MAX,
            update,
            retry_after_s,
        })
    };
    let (reply, machine) = match admission {
        Admission::Accepted { machine, proto, .. } => (
            Control::Welcome(Welcome {
                proto,
                server_time: now() as u64,
            }),
            Some(machine),
        ),
        Admission::Outdated { machine, .. } => (
            reject("proto_unsupported", update.is_some(), RETRY_AFTER_S),
            update.is_some().then_some(machine),
        ),
        Admission::Rejected(code) => {
            let pause = if code.starts_with("pair_") {
                PAIR_RETRY_S
            } else {
                RETRY_AFTER_S
            };
            (reject(code, false, pause), None)
        }
        // Незнакомый код прежний установщик показывает и предлагает попробовать ещё раз.
        Admission::Later { retry_after_s } => (reject("link_busy", false, retry_after_s), None),
        Admission::Pair(_) => return None,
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
        temporary,
    })
}

/// Временное соединение: машина «в сети» не появляется, и прежнее её соединение остаётся.
/// Ждём, пока закроет агент: если закрыть первыми, `welcome` мог бы до него не дойти.
async fn part(app: &Shared, ready: Ready) {
    app.events.machine(ready.machine);
    let mut socket = ready.socket;
    let gone = async { while let Some(Ok(_)) = socket.recv().await {} };
    let _ = timeout(app.timing.handshake, gone).await;
}

/// Машина ждёт владельца. Кроме `ping`, от неё ничего не принимается.
async fn wait_owner(app: &Shared, w: Waiting) -> Option<Ready> {
    let Waiting {
        mut socket,
        mut session,
        peer,
        hello,
        ip,
        mut waiter,
    } = w;
    let limit = app.timing.handshake;
    let temporary = hello.temporary;
    let pair = Control::Pair(Pair {
        code: waiter.code.clone(),
        expires_in_s: waiter.left.as_secs_f64().ceil() as u64,
    });
    say(&mut socket, &mut session, &pair, limit).await?;
    let mut check = Instant::now() + waiter.left;
    let mut deadline = Instant::now() + app.timing.dead_after;
    let verdict = loop {
        tokio::select! {
            verdict = &mut waiter.verdict => break verdict.ok()?,
            // Истечь может и заявка, которую сейчас решают: последнее слово за списком заявок.
            _ = sleep_until(check) => {
                if app.pairings.purge() {
                    app.events.pairing();
                }
                check = Instant::now() + Duration::from_secs(1);
            }
            _ = sleep_until(deadline) => return None,
            message = socket.recv() => match message?.ok()? {
                Message::Binary(wire) => {
                    let plain = session.decrypt(&wire).ok()?;
                    let Ok(Frame::Control(json)) = Frame::decode(&plain) else {
                        return None;
                    };
                    let reply = match Control::parse(json) {
                        Ok(Control::Ping(seq)) => Control::Pong(seq),
                        Err(ParseError::UnknownType(reference)) => unknown(reference),
                        _ => return None,
                    };
                    say(&mut socket, &mut session, &reply, limit).await?;
                    deadline = Instant::now() + app.timing.dead_after;
                }
                Message::Ping(_) | Message::Pong(_) => {}
                Message::Text(_) | Message::Close(_) => return None,
            },
        }
    };
    let (admission, update) = match verdict {
        Verdict::Denied => (Admission::Rejected("pair_denied"), None),
        Verdict::Expired => (Admission::Rejected("pair_expired"), None),
        Verdict::Off => (Admission::Rejected("pair_off"), None),
        // Ключ уже в базе, а после решения его могли и отозвать: обычная проверка.
        Verdict::Accepted => match admit(app, peer, hello, ip).await? {
            Entry::Known(admission, update) => (admission, update),
            Entry::Wait(_) => return None,
        },
    };
    timeout(
        limit,
        enter(socket, session, ip, admission, update, temporary),
    )
    .await
    .ok()?
}

async fn say(
    socket: &mut WebSocket,
    session: &mut Session,
    msg: &Control,
    limit: Duration,
) -> Option<()> {
    let wire = seal(session, msg)?;
    timeout(limit, socket.send(Message::Binary(wire.into())))
        .await
        .ok()?
        .ok()
}

fn unknown(mut reference: String) -> Control {
    clip(&mut reference, MAX_REF);
    Control::Error(ErrorMsg {
        code: "unknown_type".into(),
        reference,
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
        ..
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
                queue::pump(app, c, machine, at, out)?;
                provision::pump(app, c, at, out)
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
            Err(ParseError::UnknownType(reference)) => return self.send(&unknown(reference)),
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
            Control::Event(m) if m.name == "viewer" => {
                if let Some(viewer) = m.data["id"].as_u64() {
                    app.hub.answered(conn, m.id, viewer);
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
