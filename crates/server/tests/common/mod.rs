//! Сервер в процессе, HTTP-клиент на голом TCP и поддельный агент.
#![allow(dead_code)]

use base64::{
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
    Engine,
};
use futures_util::{SinkExt, StreamExt};
use hmac::{Hmac, Mac};
use homectl_noise::{generate_keypair, Initiator, Keypair, Session};
use homectl_proto::{
    msg::{Done, Status},
    Control, Frame,
};
use homectl_server::{init, start, Config, KdfParams, Limits, Running, Timing};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    time::timeout,
};
use tokio_tungstenite::{
    connect_async,
    tungstenite::{client::IntoClientRequest, Message},
    MaybeTlsStream, WebSocketStream,
};

pub const PASSWORD: &str = "правильный пароль";
/// Ключ подписи модулей в тестах.
pub const SECRET: [u8; 32] = [7; 32];
const WAIT: Duration = Duration::from_secs(10);

pub struct TempDir(pub PathBuf);

impl TempDir {
    pub fn new() -> Self {
        let mut id = [0u8; 8];
        getrandom::fill(&mut id).unwrap();
        let name = format!("homectl-test-{}", URL_SAFE_NO_PAD.encode(id));
        Self(std::env::temp_dir().join(name))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let path = std::mem::take(&mut self.0);
        LITTER.with_borrow_mut(|l| l.0.push(path));
    }
}

/// Каталоги закончившихся тестов. Удаляются в конце потока теста, в том числе после паники:
/// раньше нельзя, базу держат задачи сервера, а они живут до остановки runtime.
struct Litter(Vec<PathBuf>);

thread_local! {
    static LITTER: std::cell::RefCell<Litter> = const { std::cell::RefCell::new(Litter(Vec::new())) };
}

impl Drop for Litter {
    fn drop(&mut self) {
        for path in &self.0 {
            // Поток базы закрывает файл чуть позже, а Windows открытый файл не удалит.
            for _ in 0..500 {
                if !path.exists() || std::fs::remove_dir_all(path).is_ok() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }
}

pub struct Server {
    pub run: Running,
    pub secret: Vec<u8>,
    pub cookie: String,
    pub dir: TempDir,
}

pub fn weak_kdf() -> KdfParams {
    KdfParams::new(8, 1, 1, None).unwrap()
}

pub fn quick() -> Timing {
    Timing {
        login_delay: Duration::from_millis(300),
        ..Timing::default()
    }
}

pub async fn run_in(dir: &Path, timing: Timing) -> Running {
    run_limited(dir, timing, Limits::default()).await
}

pub async fn run_limited(dir: &Path, timing: Timing, limits: Limits) -> Running {
    let any: SocketAddr = "127.0.0.1:0".parse().unwrap();
    start(Config {
        panel: any,
        agents: any,
        timing,
        limits,
        sign_key: Some(homectl_manifest::public_key(&SECRET)),
        ..Config::new(dir)
    })
    .await
    .unwrap()
}

impl Server {
    /// Без входа в панель.
    pub async fn bare(timing: Timing) -> Self {
        Self::limited(timing, Limits::default()).await
    }

    pub async fn limited(timing: Timing, limits: Limits) -> Self {
        let dir = TempDir::new();
        let secret = init(&dir.0, PASSWORD, weak_kdf()).unwrap().totp_secret;
        Self {
            run: run_limited(&dir.0, timing, limits).await,
            secret,
            cookie: String::new(),
            dir,
        }
    }

    pub async fn with(timing: Timing) -> Self {
        Self::bare(timing).await.signed_in().await
    }

    pub async fn signed_in(self) -> Self {
        let mut s = self;
        let r = s.login(PASSWORD, &totp(&s.secret, 0), &[]).await;
        assert_eq!(r.status, 200, "{}", r.body);
        s.cookie = r.session();
        s
    }

    pub async fn new() -> Self {
        Self::with(quick()).await
    }

    pub fn origin(&self) -> String {
        format!("http://{}", self.run.panel_addr)
    }

    pub async fn login(&self, password: &str, code: &str, extra: &[(&str, &str)]) -> Response {
        let origin = self.origin();
        let mut headers = vec![("Origin", origin.as_str())];
        headers.extend_from_slice(extra);
        let body = json!({"password": password, "totp": code}).to_string();
        http(
            self.run.panel_addr,
            "POST",
            "/api/v1/login",
            &headers,
            &body,
        )
        .await
    }

    pub async fn api(&self, method: &str, path: &str, body: Value) -> Response {
        let (origin, cookie) = (self.origin(), format!("hc_session={}", self.cookie));
        let body = if body.is_null() {
            String::new()
        } else {
            body.to_string()
        };
        http(
            self.run.panel_addr,
            method,
            &format!("/api/v1{path}"),
            &[("Origin", &origin), ("Cookie", &cookie)],
            &body,
        )
        .await
    }

    /// Запрос с телом как есть.
    pub async fn send(
        &self,
        method: &str,
        path: &str,
        extra: &[(&str, &str)],
        body: &[u8],
    ) -> Response {
        let (origin, cookie) = (self.origin(), format!("hc_session={}", self.cookie));
        let mut headers = vec![("Origin", origin.as_str()), ("Cookie", cookie.as_str())];
        headers.extend_from_slice(extra);
        let path = format!("/api/v1{path}");
        http_bytes(self.run.panel_addr, method, &path, &headers, body).await
    }

    /// Запрос токеном LLM, без cookie и `Origin`.
    pub async fn llm(&self, token: &str, method: &str, path: &str, body: Value) -> Response {
        let bearer = format!("Bearer {token}");
        let body = if body.is_null() {
            String::new()
        } else {
            body.to_string()
        };
        let path = format!("/api/v1{path}");
        let headers = [("Authorization", bearer.as_str())];
        http(self.run.panel_addr, method, &path, &headers, &body).await
    }

    /// Новый токен LLM: номер и значение.
    pub async fn new_token(&self, machines: &[i64], actions: &[&str]) -> (i64, String) {
        let body = json!({"name": "claude", "machines": machines, "actions": actions});
        let r = self.api("POST", "/tokens", body).await;
        assert_eq!(r.status, 201, "{}", r.body);
        let token = r.body["token"].as_str().unwrap().to_owned();
        assert!(token.starts_with("hcl_") && token.len() == 47);
        (r.body["id"].as_i64().unwrap(), token)
    }

    pub async fn mode(&self, token: i64, machine: i64, body: Value) {
        let path = format!("/tokens/{token}/modes/{machine}");
        let r = self.api("PUT", &path, body).await;
        assert_eq!(r.status, 200, "{}", r.body);
    }

    /// Перезапуск с другими параметрами.
    pub async fn restart_with(self, tune: impl FnOnce(&mut Config)) -> Self {
        let Self {
            run,
            dir,
            secret,
            cookie,
        } = self;
        run.stop().await;
        let mut config = Config {
            panel: "127.0.0.1:0".parse().unwrap(),
            agents: "127.0.0.1:0".parse().unwrap(),
            timing: quick(),
            sign_key: Some(homectl_manifest::public_key(&SECRET)),
            ..Config::new(&dir.0)
        };
        tune(&mut config);
        Self {
            run: start(config).await.unwrap(),
            dir,
            secret,
            cookie,
        }
    }

    pub async fn restart(self, limits: Limits) -> Self {
        let Self {
            run,
            dir,
            secret,
            cookie,
        } = self;
        run.stop().await;
        Self {
            run: run_limited(&dir.0, quick(), limits).await,
            dir,
            secret,
            cookie,
        }
    }

    pub async fn upload(
        &self,
        path: &str,
        manifest: &str,
        signature: Option<&str>,
        binary: &[u8],
    ) -> Response {
        let mut body = Vec::new();
        let mut part = |name: &str, bytes: &[u8]| {
            body.extend_from_slice(
                format!(
                    "--XX\r\nContent-Disposition: form-data; name=\"{name}\"; filename=\"f\"\r\n\r\n"
                )
                .as_bytes(),
            );
            body.extend_from_slice(bytes);
            body.extend_from_slice(b"\r\n");
        };
        part("manifest", manifest.as_bytes());
        if let Some(s) = signature {
            part("signature", s.as_bytes());
        }
        part("binary", binary);
        body.extend_from_slice(b"--XX--\r\n");
        let kind = [("Content-Type", "multipart/form-data; boundary=XX")];
        self.send("POST", path, &kind, &body).await
    }

    /// WebSocket панели; `None`: сервер отказал.
    pub async fn ws(&self, path: &str) -> Option<Ws> {
        self.ws_from(path, &self.origin()).await
    }

    pub async fn ws_from(&self, path: &str, origin: &str) -> Option<Ws> {
        let url = format!("ws://{}/api/v1{path}", self.run.panel_addr);
        let mut request = url.into_client_request().unwrap();
        let headers = request.headers_mut();
        headers.insert("Origin", origin.parse().unwrap());
        headers.insert(
            "Cookie",
            format!("hc_session={}", self.cookie).parse().unwrap(),
        );
        connect_async(request).await.ok().map(|(ws, _)| ws)
    }

    /// Прямой доступ к базе мимо сервера.
    pub fn db(&self) -> rusqlite::Connection {
        let c = rusqlite::Connection::open(self.dir.0.join("homectl.db")).unwrap();
        c.busy_timeout(WAIT).unwrap();
        c
    }

    /// Изменение `on` в базе занимает заметное время: за него клиент успевает уйти.
    pub fn slow_down(&self, on: &str) {
        self.db()
            .execute_batch(&format!(
                "CREATE TABLE numbers AS WITH RECURSIVE n(x) AS
                   (SELECT 1 UNION ALL SELECT x + 1 FROM n WHERE x < 2500) SELECT x FROM n;
                 CREATE TRIGGER slow BEFORE {on} BEGIN
                   SELECT count(*) FROM numbers a, numbers b WHERE a.x + b.x < 0; END"
            ))
            .unwrap();
    }

    /// Клиент отправил запрос и ушёл, не дождавшись ответа.
    pub async fn abandoned(&self, method: &str, path: &str, extra: &[(&str, &str)], body: &[u8]) {
        let request = self.send(method, path, extra, body);
        let early = timeout(Duration::from_millis(150), request).await;
        assert!(early.is_err(), "сервер ответил раньше, чем клиент ушёл");
    }

    /// Токен регистрации из строки подключения.
    pub async fn token(&self, name: &str) -> String {
        let r = self.api("POST", "/enroll", json!({"name": name})).await;
        assert_eq!(r.status, 201, "{}", r.body);
        let c = decode_connect(r.body["connect"].as_str().unwrap());
        assert_eq!(c["e"][0]["k"], self.run.server_key);
        assert_eq!(
            c["e"][0]["u"],
            format!("ws://{}/agent", self.run.agents_addr)
        );
        c["t"].as_str().unwrap().to_owned()
    }

    /// Новая машина, уже на связи.
    pub async fn machine(&self, name: &str) -> (Agent, Keypair, i64) {
        let key = generate_keypair().unwrap();
        let token = self.token(name).await;
        let mut agent = self.connect(&key).await;
        assert!(matches!(
            agent.hello(Some(&token)).await,
            Control::Welcome(_)
        ));
        let id = self.wait_online(name).await;
        (agent, key, id)
    }

    pub async fn connect(&self, key: &Keypair) -> Agent {
        Agent::connect(self.run.agents_addr, &self.run.server_key, key).await
    }

    pub async fn machines(&self) -> Vec<Value> {
        let r = self.api("GET", "/machines", Value::Null).await;
        r.body["machines"].as_array().unwrap().clone()
    }

    pub async fn wait_online(&self, name: &str) -> i64 {
        for _ in 0..500 {
            for m in self.machines().await {
                if m["name"] == name && m["online"] == true {
                    return m["id"].as_i64().unwrap();
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("{name} не на связи");
    }

    pub async fn run_task(&self, machine: i64) -> i64 {
        let r = self
            .api(
                "POST",
                "/tasks",
                json!({"machine": machine, "module": "exec", "action": "run", "args": {"cmd": "x"}}),
            )
            .await;
        assert_eq!((r.status, &r.body["state"]), (201, &json!("sent")));
        r.body["id"].as_i64().unwrap()
    }

    pub async fn task(&self, id: i64) -> Value {
        let r = self.api("GET", &format!("/tasks/{id}"), Value::Null).await;
        assert_eq!(r.status, 200, "{}", r.body);
        r.body
    }

    pub async fn wait_state(&self, id: i64, state: &str) -> Value {
        let mut last = Value::Null;
        for _ in 0..500 {
            last = self.task(id).await;
            if last["state"] == state {
                return last;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("ждали {state}, есть {}", last["state"]);
    }
}

pub fn decode_connect(line: &str) -> Value {
    let body = line.strip_prefix("hc1.").unwrap();
    serde_json::from_slice(&URL_SAFE_NO_PAD.decode(body).unwrap()).unwrap()
}

pub fn totp(secret: &[u8], shift: i64) -> String {
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let mut mac = Hmac::<sha1::Sha1>::new_from_slice(secret).unwrap();
    mac.update(&(now / 30 + shift).to_be_bytes());
    let h = mac.finalize().into_bytes();
    let at = (h[19] & 15) as usize;
    let n = u32::from_be_bytes(h[at..at + 4].try_into().unwrap()) & 0x7fff_ffff;
    format!("{:06}", n % 1_000_000)
}

pub struct Response {
    pub status: u16,
    pub head: String,
    pub body: Value,
    pub raw: Vec<u8>,
}

impl Response {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.head.lines().find_map(|l| {
            let (k, v) = l.split_once(": ")?;
            k.eq_ignore_ascii_case(name).then_some(v)
        })
    }

    pub fn session(&self) -> String {
        let cookie = self.header("set-cookie").unwrap();
        let value = cookie.strip_prefix("hc_session=").unwrap();
        value.split(';').next().unwrap().to_owned()
    }
}

pub async fn http(
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> Response {
    http_bytes(addr, method, path, headers, body.as_bytes()).await
}

pub async fn http_bytes(
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> Response {
    let mut tcp = TcpStream::connect(addr).await.unwrap();
    let mut text = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
    for (k, v) in headers {
        text += &format!("{k}: {v}\r\n");
    }
    text += &format!("Content-Length: {}\r\n\r\n", body.len());
    // На слишком большое тело сервер отвечает, не дочитав, и запись может сорваться.
    let _ = tcp.write_all(&[text.as_bytes(), body].concat()).await;
    let mut raw = Vec::new();
    let _ = timeout(WAIT, tcp.read_to_end(&mut raw)).await.unwrap();
    let end = raw.windows(4).position(|w| w == b"\r\n\r\n");
    let body = raw.split_off(end.expect("нет ответа") + 4);
    let head = String::from_utf8(raw).unwrap();
    Response {
        status: head.split(' ').nth(1).unwrap().parse().unwrap(),
        body: serde_json::from_slice(&body).unwrap_or(Value::Null),
        raw: body,
        head,
    }
}

pub type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

pub async fn raw_ws(addr: SocketAddr) -> Ws {
    connect_async(format!("ws://{addr}/agent")).await.unwrap().0
}

/// `None`: сервер закрыл соединение.
pub async fn next_wire(ws: &mut Ws) -> Option<Vec<u8>> {
    loop {
        match timeout(WAIT, ws.next()).await.expect("сервер молчит") {
            Some(Ok(Message::Binary(b))) => return Some(b.to_vec()),
            Some(Ok(Message::Close(_)) | Err(_)) | None => return None,
            Some(Ok(_)) => {}
        }
    }
}

pub struct Agent {
    pub ws: Ws,
    pub session: Session,
}

impl Agent {
    pub async fn connect(addr: SocketAddr, server_key: &str, key: &Keypair) -> Self {
        Self::over(raw_ws(addr).await, server_key, key).await
    }

    /// Как будто через прокси с другого адреса.
    pub async fn connect_from(s: &Server, ip: &str, key: &Keypair) -> Self {
        let url = format!("ws://{}/agent", s.run.agents_addr);
        let mut request = url.into_client_request().unwrap();
        let ip = ip.parse().unwrap();
        request.headers_mut().insert("X-Forwarded-For", ip);
        let ws = connect_async(request).await.unwrap().0;
        Self::over(ws, &s.run.server_key, key).await
    }

    async fn over(mut ws: Ws, server_key: &str, key: &Keypair) -> Self {
        let server: [u8; 32] = STANDARD.decode(server_key).unwrap().try_into().unwrap();
        let (noise, first) = Initiator::start(&key.private, &server).unwrap();
        ws.send(Message::Binary(first.into())).await.unwrap();
        let reply = next_wire(&mut ws).await.unwrap();
        Self {
            ws,
            session: noise.finish(&reply).unwrap(),
        }
    }

    pub async fn hello(&mut self, token: Option<&str>) -> Control {
        self.hello_proto(token, 1).await
    }

    pub async fn hello_proto(&mut self, token: Option<&str>, proto: u32) -> Control {
        self.hello_with(json!({"proto_min": proto, "proto_max": proto, "enroll_token": token}))
            .await
    }

    pub async fn hello_with(&mut self, extra: Value) -> Control {
        let mut hello = json!({
            "t": "hello", "proto_min": 1, "proto_max": 1, "agent_version": "0.1.0",
            "hostname": "test", "os": "linux", "arch": "x86_64",
            "meta": {"user": "anna"},
        });
        let fields = hello.as_object_mut().unwrap();
        fields.extend(extra.as_object().unwrap().clone());
        self.json(hello).await;
        self.recv().await.expect("нет ответа на hello")
    }

    pub async fn plain(&mut self, plain: &[u8]) {
        let wire = self.session.encrypt(plain).unwrap();
        // Сервер мог уже закрыть соединение, это проверит чтение.
        let _ = self.ws.send(Message::Binary(wire.into())).await;
    }

    pub async fn json(&mut self, value: Value) {
        self.plain(
            &Frame::Control(value.to_string().as_bytes())
                .encode()
                .unwrap(),
        )
        .await;
    }

    pub async fn data(&mut self, id: i64, stream: u8, bytes: &[u8]) {
        let id = id as u64;
        self.plain(&Frame::Data { id, stream, bytes }.encode().unwrap())
            .await;
    }

    pub async fn recv(&mut self) -> Option<Control> {
        match self.next().await? {
            In::Control(msg) => Some(msg),
            In::Data(..) => panic!("данных от сервера не ждали"),
        }
    }

    pub async fn next(&mut self) -> Option<In> {
        let wire = next_wire(&mut self.ws).await?;
        let plain = self.session.decrypt(&wire).unwrap();
        Some(match Frame::decode(&plain).unwrap() {
            Frame::Control(json) => In::Control(Control::parse(json).unwrap()),
            Frame::Data { id, stream, bytes } => In::Data(id, stream, bytes.to_vec()),
        })
    }

    /// Собирает поток, возвращая окно, до управляющего сообщения.
    pub async fn stream(&mut self, id: u64, stream: u8) -> (Vec<u8>, Control) {
        let mut out = Vec::new();
        loop {
            match self.next().await.expect("соединение закрыто") {
                In::Data(i, s, bytes) => {
                    assert_eq!((i, s), (id, stream));
                    out.extend_from_slice(&bytes);
                    let n = bytes.len();
                    self.json(json!({"t": "credit", "id": id, "stream": stream, "bytes": n}))
                        .await;
                }
                In::Control(msg) => return (out, msg),
            }
        }
    }

    pub async fn expect_task(&mut self, id: i64) {
        match self.recv().await {
            Some(Control::Task(t)) => assert_eq!(t.id, id as u64),
            other => panic!("ждали задачу, пришло {other:?}"),
        }
    }

    pub async fn done(&mut self, id: i64, status: Status) {
        let done = Done {
            id: id as u64,
            status,
            exit_code: Some(0),
            result: Value::Null,
            error: None,
        };
        let json = Control::Done(done).to_json().unwrap();
        self.plain(&Frame::Control(&json).encode().unwrap()).await;
    }

    /// Соединение живо: сервер отвечает на ping, и до ответа ничего другого не пришло.
    pub async fn assert_alive(&mut self) {
        self.json(json!({"t": "ping", "seq": 77})).await;
        match self.recv().await {
            Some(Control::Pong(p)) => assert_eq!(p.seq, 77),
            other => panic!("ждали pong, пришло {other:?}"),
        }
    }

    pub async fn assert_closed(&mut self) {
        if let Some(msg) = self.recv().await {
            panic!("ждали разрыва, пришло {msg:?}");
        }
    }
}

#[derive(Debug)]
pub enum In {
    Control(Control),
    Data(u64, u8, Vec<u8>),
}

pub fn reject_code(msg: Control) -> String {
    match msg {
        Control::Reject(r) => r.code,
        other => panic!("ждали reject, пришло {other:?}"),
    }
}

pub fn sha(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

pub fn manifest(name: &str, version: &str, binary: &[u8]) -> String {
    json!({"component": "module", "name": name, "version": version, "api": 1,
    "target": "x86_64-unknown-linux-gnu", "size": binary.len(), "sha256": sha(binary),
    "actions": [
        {"name": "write", "input": "file", "dangerous": true},
        {"name": "read", "dangerous": false},
    ]})
    .to_string()
}

/// Машина с модулем `files`, манифест которого сервер спросил у агента.
pub async fn with_files(s: &Server, signed: bool) -> (Agent, i64) {
    let (mut agent, _, machine) = s.machine("pc").await;
    let text = manifest("files", "1.0.0", b"bin");
    let own = json!({"name": "files", "version": "1.0.0", "sha256": sha(b"bin")});
    agent.json(json!({"t": "modules", "modules": [own]})).await;
    match agent.recv().await {
        Some(Control::ModuleDescribe(m)) => assert_eq!(m.name, "files"),
        other => panic!("{other:?}"),
    }
    let signature = signed.then(|| homectl_manifest::sign(&SECRET, text.as_bytes()));
    agent
        .json(
            json!({"t": "module_manifest", "name": "files", "manifest": text,
                     "signature": signature}),
        )
        .await;
    agent.assert_alive().await;
    (agent, machine)
}

pub async fn new_input(s: &Server, machine: i64, input: Value) -> Response {
    let body = json!({"machine": machine, "module": "files", "action": "write",
                      "args": {"path": "/tmp/x"}, "input": input});
    s.api("POST", "/tasks", body).await
}

pub async fn put(s: &Server, id: i64, from: usize, part: &[u8], total: usize) -> Response {
    let range = format!("bytes {from}-{}/{total}", from + part.len() - 1);
    let headers = [("Content-Range", range.as_str())];
    s.send("PUT", &format!("/tasks/{id}/input"), &headers, part)
        .await
}

/// Самый маленький APK: «файлы», блок подписи с одной записью, оглавление и конец.
pub fn fake_apk() -> Vec<u8> {
    let mut pair = 10u64.to_le_bytes().to_vec();
    pair.extend(0x7109_871au32.to_le_bytes());
    pair.extend(b"signed");
    let size = (pair.len() + 24) as u64;
    let mut out = b"PK\x03\x04 files".to_vec();
    out.extend(size.to_le_bytes());
    out.extend(pair);
    out.extend(size.to_le_bytes());
    out.extend(b"APK Sig Block 42");
    let directory = out.len() as u32;
    out.extend(b"directoryPK\x05\x06");
    out.extend([0; 12]);
    out.extend(directory.to_le_bytes());
    out.extend([0; 2]);
    out
}
