//! Поддельный сервер и агент в потоке теста.
#![allow(dead_code)]

use base64::{engine::general_purpose as b64, Engine};
use homectl_agent::{
    runner::{Agent, Stopper},
    state::Data,
};
use homectl_noise::{accept, generate_keypair, Keypair, Session};
use homectl_proto::{
    msg::{Credit, Done, Eof, Hello, Id, Reject, RunAsWire, TaskMsg, UpdateGet, Welcome},
    Control, Frame,
};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    fs, io,
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU32, Ordering},
    thread::JoinHandle,
    time::{Duration, Instant},
};
use tungstenite::{Message, WebSocket};

/// Предел ожидания: в норме всё приходит за миллисекунды.
const WAIT: Duration = Duration::from_secs(20);

pub struct Server {
    listener: TcpListener,
    pub keys: Keypair,
}

impl Server {
    pub fn new() -> Self {
        Self {
            listener: TcpListener::bind("127.0.0.1:0").unwrap(),
            keys: generate_keypair().unwrap(),
        }
    }

    pub fn url(&self) -> String {
        format!("ws://{}/agent", self.listener.local_addr().unwrap())
    }

    pub fn endpoint(&self, priority: u32) -> Value {
        json!({"u": self.url(), "k": b64::STANDARD.encode(self.keys.public), "p": priority})
    }

    pub fn connect_string(&self, token: &str) -> String {
        connect_string(&[self.endpoint(0)], token)
    }

    /// Следующее соединение агента и его `hello`, ответа ещё нет.
    pub fn accept(&self) -> (Peer, Hello) {
        self.listener.set_nonblocking(true).unwrap();
        let until = Instant::now() + WAIT;
        let tcp = loop {
            match self.listener.accept() {
                Ok((tcp, _)) => break tcp,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    assert!(Instant::now() < until, "агент не подключился");
                    std::thread::sleep(Duration::from_millis(2));
                }
                Err(e) => panic!("{e}"),
            }
        };
        tcp.set_nonblocking(false).unwrap();
        tcp.set_nodelay(true).unwrap();
        tcp.set_read_timeout(Some(WAIT)).unwrap();
        let mut ws = tungstenite::accept(tcp).unwrap();
        let first = ws.read().unwrap().into_data();
        let a = accept(&self.keys.private, &first).unwrap();
        ws.send(Message::binary(a.reply)).unwrap();
        let mut peer = Peer {
            ws,
            session: a.session,
            key: a.peer,
        };
        match peer.recv() {
            Msg::Control(Control::Hello(h)) => (peer, h),
            m => panic!("{m:?}"),
        }
    }

    /// Никто не подключался.
    pub fn assert_nobody(&self) {
        self.listener.set_nonblocking(true).unwrap();
        assert!(self.listener.accept().is_err());
    }

    pub fn welcome(&self) -> (Peer, Hello) {
        let (mut peer, hello) = self.accept();
        peer.send(Control::Welcome(Welcome {
            proto: 1,
            server_time: 0,
        }));
        (peer, hello)
    }
}

pub fn connect_string(endpoints: &[Value], token: &str) -> String {
    let json = json!({"e": endpoints, "t": token}).to_string();
    format!("hc1.{}", b64::URL_SAFE_NO_PAD.encode(json))
}

#[derive(Debug, PartialEq)]
pub enum Msg {
    Control(Control),
    Data(u64, u8, Vec<u8>),
}

pub struct Peer {
    ws: WebSocket<TcpStream>,
    session: Session,
    pub key: [u8; 32],
}

impl Peer {
    pub fn send(&mut self, c: Control) {
        self.frame(&Frame::Control(&c.to_json().unwrap()).encode().unwrap());
    }

    pub fn frame(&mut self, plain: &[u8]) {
        let wire = self.session.encrypt(plain).unwrap();
        self.ws.send(Message::binary(wire)).unwrap();
    }

    pub fn data(&mut self, id: u64, bytes: &[u8]) {
        let stream = 0;
        self.frame(&Frame::Data { id, stream, bytes }.encode().unwrap());
    }

    pub fn credit(&mut self, id: u64, stream: u8, bytes: u64) {
        self.send(Control::Credit(Credit { id, stream, bytes }));
    }

    pub fn eof(&mut self, id: u64) {
        self.send(Control::Eof(Eof { id, stream: 0 }));
    }

    /// Данные передачи, начатой агентом.
    pub fn file(&mut self, id: u64, bytes: &[u8]) {
        let stream = 3;
        self.frame(&Frame::Data { id, stream, bytes }.encode().unwrap());
    }

    pub fn update_end(&mut self, id: u64) {
        self.send(Control::UpdateEnd(Id { id }));
    }

    pub fn cancel(&mut self, id: u64) {
        self.send(Control::Cancel(Id { id }));
    }

    pub fn reject(&mut self, code: &str, retry_after_s: u64) {
        self.reject_with(code, retry_after_s, false);
    }

    pub fn reject_with(&mut self, code: &str, retry_after_s: u64, update: bool) {
        self.send(Control::Reject(Reject {
            code: code.into(),
            server_min: 1,
            server_max: 1,
            update,
            retry_after_s,
        }));
    }

    pub fn update_get(&mut self) -> UpdateGet {
        match self.recv() {
            Msg::Control(Control::UpdateGet(g)) => g,
            m => panic!("{m:?}"),
        }
    }

    /// Отдаёт файл, соблюдая окно.
    pub fn serve(&mut self, bytes: &[u8]) {
        let get = self.update_get();
        assert_eq!(get.sha256, homectl_manifest::sha256_hex(bytes));
        assert!(get.id >= homectl_proto::frame::AGENT_ID_BASE);
        let mut window = homectl_proto::INITIAL_WINDOW as usize;
        for part in bytes.chunks(32 * 1024) {
            while window < part.len() {
                match self.recv() {
                    Msg::Control(Control::Credit(c)) => {
                        assert_eq!((c.id, c.stream), (get.id, 3));
                        window += c.bytes as usize;
                    }
                    m => panic!("{m:?}"),
                }
            }
            self.file(get.id, part);
            window -= part.len();
        }
        self.update_end(get.id);
    }

    pub fn try_recv(&mut self) -> Option<Msg> {
        loop {
            let wire = match self.ws.read() {
                Ok(Message::Binary(b)) => b,
                Ok(_) => continue,
                Err(_) => return None,
            };
            let plain = self.session.decrypt(&wire).unwrap();
            return Some(match Frame::decode(&plain).unwrap() {
                Frame::Control(j) => match Control::parse(j).unwrap() {
                    Control::Ping(s) => {
                        self.send(Control::Pong(s));
                        continue;
                    }
                    c => Msg::Control(c),
                },
                Frame::Data { id, stream, bytes } => {
                    assert!(!bytes.is_empty(), "пустой кадр");
                    Msg::Data(id, stream, bytes.to_vec())
                }
            });
        }
    }

    pub fn recv(&mut self) -> Msg {
        self.try_recv().expect("соединение закрыто или тишина")
    }

    /// Ждёт тишины: ничего не должно прийти.
    pub fn assert_silent(&mut self, wait: Duration) {
        self.ws.get_ref().set_read_timeout(Some(wait)).unwrap();
        let got = self.try_recv();
        self.ws.get_ref().set_read_timeout(Some(WAIT)).unwrap();
        assert_eq!(got, None);
    }

    /// Тишина, если не считать `credit`; соединение живо.
    pub fn assert_silent_but_credit(&mut self, wait: Duration) {
        let until = Instant::now() + wait;
        loop {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            self.ws.get_ref().set_read_timeout(Some(left)).unwrap();
            match self.ws.read() {
                Ok(Message::Binary(b)) => {
                    let plain = self.session.decrypt(&b).unwrap();
                    let Frame::Control(j) = Frame::decode(&plain).unwrap() else {
                        panic!("данные");
                    };
                    let c = Control::parse(j).unwrap();
                    match c {
                        Control::Credit(_) => {}
                        Control::Ping(s) => self.send(Control::Pong(s)),
                        c => panic!("{c:?}"),
                    }
                }
                Ok(m) => panic!("{m:?}"),
                Err(tungstenite::Error::Io(e))
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    break
                }
                Err(e) => panic!("{e}"),
            }
        }
        self.ws.get_ref().set_read_timeout(Some(WAIT)).unwrap();
    }

    /// Обрыв без прощания.
    pub fn drop_connection(self) {
        let _ = self.ws.get_ref().shutdown(std::net::Shutdown::Both);
    }

    pub fn start(
        &mut self,
        id: u64,
        module: &str,
        action: &str,
        args: Value,
        timeout_ms: Option<u64>,
    ) {
        self.start_as(RunAsWire::User, id, module, action, args, timeout_ms);
    }

    pub fn start_as(
        &mut self,
        run_as: RunAsWire,
        id: u64,
        module: &str,
        action: &str,
        args: Value,
        timeout_ms: Option<u64>,
    ) {
        self.send(Control::Task(TaskMsg {
            id,
            module: module.into(),
            action: action.into(),
            args,
            timeout_ms,
            run_as,
        }));
    }

    /// Запускает и ждёт `accepted`.
    pub fn task(
        &mut self,
        id: u64,
        module: &str,
        action: &str,
        args: Value,
        timeout_ms: Option<u64>,
    ) {
        self.start(id, module, action, args, timeout_ms);
        assert_eq!(self.recv(), Msg::Control(Control::Accepted(Id { id })));
    }

    /// Собирает задачу до `done`, выдавая `credit` на всё полученное.
    pub fn finish(&mut self, id: u64) -> Finished {
        let mut f = Finished::default();
        loop {
            match self.recv() {
                Msg::Data(i, stream, bytes) if i == id => {
                    self.credit(id, stream, bytes.len() as u64);
                    f.streams.entry(stream).or_default().extend(bytes);
                }
                Msg::Control(Control::Accepted(a)) if a.id == id => {}
                Msg::Control(Control::Eof(e)) if e.id == id => f.eofs.push(e.stream),
                Msg::Control(Control::Event(e)) if e.id == id => f.events.push((e.name, e.data)),
                Msg::Control(Control::Credit(c)) if c.id == id => f.credit += c.bytes,
                Msg::Control(Control::Done(d)) if d.id == id => {
                    f.done = Some(d);
                    return f;
                }
                m => panic!("неожиданно: {m:?}"),
            }
        }
    }

    pub fn event(&mut self) -> (String, Value) {
        match self.recv() {
            Msg::Control(Control::Event(e)) => (e.name, e.data),
            m => panic!("{m:?}"),
        }
    }
}

#[derive(Default, Debug)]
pub struct Finished {
    pub streams: HashMap<u8, Vec<u8>>,
    pub eofs: Vec<u8>,
    pub events: Vec<(String, Value)>,
    pub credit: u64,
    done: Option<Done>,
}

impl Finished {
    pub fn done(&self) -> &Done {
        self.done.as_ref().unwrap()
    }
    pub fn error(&self) -> &str {
        &self.done().error.as_ref().unwrap().code
    }
    pub fn text(&self, stream: u8) -> String {
        let bytes = self.streams.get(&stream).cloned().unwrap_or_default();
        String::from_utf8(bytes).unwrap()
    }
}

/// Манифест без подписи для бинарника этой платформы.
pub fn manifest(name: &str, version: &str, binary: &[u8], actions: &[&str]) -> String {
    let actions: Vec<Value> = actions.iter().map(|a| json!({"name": a})).collect();
    let v = json!({
        "component": "module", "name": name, "version": version, "api": 1,
        "target": homectl_manifest::host_target(), "size": binary.len(),
        "sha256": homectl_manifest::sha256_hex(binary), "actions": actions,
    });
    v.to_string()
}

/// Временный каталог данных, удаляется в конце.
pub struct TempDir(pub PathBuf);

impl TempDir {
    pub fn new() -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        // Номер процесса повторяется, а каталоги прерванных прогонов остаются.
        // Случайность из std: этот файл подключают и тесты модулей.
        let id = std::hash::BuildHasher::hash_one(&std::hash::RandomState::new(), n) as u32;
        let name = format!("homectl-test-{}-{n}-{id:08x}", std::process::id());
        let dir = std::env::temp_dir().join(name);
        assert!(!dir.exists(), "{dir:?} уже есть");
        homectl_agent::access::create_dir(&dir, homectl_agent::access::Access::Private).unwrap();
        Self(dir)
    }

    pub fn config(&self, v: Value) {
        fs::write(self.0.join("config.json"), v.to_string()).unwrap();
    }

    /// Кладёт бинарник как модуль с манифестом без подписи.
    pub fn install(&self, name: &str, binary: &Path, actions: &[&str]) {
        let dir = self.0.join("modules").join(name);
        let bytes = fs::read(binary).unwrap();
        let manifest = manifest(name, "0.1.0", &bytes, actions);
        // Уборщики Temp удаляют пустые каталоги, поэтому пустым он не ждёт, а если всё-таки
        // пропал, создаётся снова.
        let write = || {
            fs::create_dir_all(&dir)?;
            fs::write(dir.join("manifest.json"), &manifest)
        };
        if write().is_err() {
            write().unwrap();
        }
        // copy, а не write: на Linux нужен бит запуска.
        let to = dir.join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
        fs::copy(binary, to).unwrap();
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        // Windows отпускает файл убитого процесса не сразу.
        for _ in 0..50 {
            if fs::remove_dir_all(&self.0).is_ok() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// Собранный бинарник: ищется вверх от теста. `CARGO_BIN_EXE_*` не годится: тесты Windows
/// собираются в WSL, и путь там линуксовый.
pub fn built(relative: &str) -> PathBuf {
    let name = format!("{relative}{}", std::env::consts::EXE_SUFFIX);
    let exe = std::env::current_exe().unwrap();
    exe.ancestors()
        .skip(1)
        .map(|d| d.join(&name))
        .find(|p| p.is_file())
        .unwrap_or_else(|| panic!("{name} не собран"))
}

pub struct TestAgent {
    stopper: Stopper,
    thread: Option<JoinHandle<()>>,
}

impl TestAgent {
    pub fn start(dir: &TempDir) -> Self {
        Self::with(dir, |_| {})
    }

    pub fn with(dir: &TempDir, tune: impl FnOnce(&mut Agent)) -> Self {
        let mut agent = Agent::new(Data::open(dir.0.clone()).unwrap()).unwrap();
        agent.backoff_min = Duration::from_millis(20);
        tune(&mut agent);
        let stopper = agent.stopper();
        let thread = Some(std::thread::spawn(move || {
            agent.run();
        }));
        Self { stopper, thread }
    }
}

impl Drop for TestAgent {
    fn drop(&mut self) {
        self.stopper.stop();
        let _ = self.thread.take().unwrap().join();
    }
}

#[cfg(unix)]
pub fn alive(pid: u32) -> bool {
    // Зомби уже завершён, просто ещё не собран.
    fs::read_to_string(format!("/proc/{pid}/stat"))
        .is_ok_and(|s| !s.rsplit(')').next().unwrap().trim_start().starts_with('Z'))
}

#[cfg(windows)]
pub fn alive(pid: u32) -> bool {
    use std::ffi::c_void;
    #[link(name = "kernel32")]
    extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
        fn WaitForSingleObject(h: *mut c_void, ms: u32) -> u32;
        fn CloseHandle(h: *mut c_void) -> i32;
    }
    const SYNCHRONIZE: u32 = 0x0010_0000;
    const WAIT_TIMEOUT: u32 = 258;
    unsafe {
        let h = OpenProcess(SYNCHRONIZE, 0, pid);
        if h.is_null() {
            return false;
        }
        let r = WaitForSingleObject(h, 0);
        CloseHandle(h);
        r == WAIT_TIMEOUT
    }
}

/// Только для процессов, которые запустил сам тест.
pub fn kill(pid: u32) {
    let pid = pid.to_string();
    let mut c = if cfg!(windows) {
        let mut c = std::process::Command::new("taskkill");
        c.args(["/F", "/T", "/PID", &pid]);
        c
    } else {
        let mut c = std::process::Command::new("kill");
        c.args(["-9", &pid]);
        c
    };
    assert!(c.output().unwrap().status.success());
}

pub fn assert_dies(pid: u32) {
    let until = Instant::now() + Duration::from_secs(5);
    while alive(pid) {
        assert!(Instant::now() < until, "процесс {pid} остался");
        std::thread::sleep(Duration::from_millis(10));
    }
}
