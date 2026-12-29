//! Установщик одним файлом: подключение до установки. Сама установка проверяется в `install.rs`.

mod common;

use common::*;
use homectl_agent::{
    installer::{enroll, Machine, Ui},
    own::Own,
    sysinfo::privileged,
};
use homectl_proto::{
    msg::{Hello, Pair},
    setup::{encode, Setup, MAGIC},
    Control,
};
use serde_json::json;
use std::{
    fs,
    io::{self, Write},
    path::PathBuf,
    process::{Command, Stdio},
    sync::{Arc, Mutex},
    thread::JoinHandle,
    time::Duration,
};

/// Отвечает «да» заданное число раз и запоминает сказанное.
#[derive(Clone, Default)]
struct Human {
    yes: usize,
    said: Arc<Mutex<Vec<String>>>,
}

impl Ui for Human {
    fn say(&mut self, text: &str) {
        self.said.lock().unwrap().push(text.into());
    }
    fn confirm(&mut self, question: &str) -> bool {
        self.say(question);
        self.yes = self.yes.wrapping_sub(1);
        self.yes != usize::MAX
    }
}

impl Human {
    fn heard(&self, text: &str) -> usize {
        let said = self.said.lock().unwrap();
        said.iter().filter(|s| s.contains(text)).count()
    }
}

fn setup(server: &Server, token: Option<&str>) -> Setup {
    serde_json::from_value(json!({"e": [server.endpoint(0)], "t": token})).unwrap()
}

type Enrolled = JoinHandle<io::Result<Machine>>;

fn start(server: &Server, token: Option<&'static str>, yes: usize) -> (Enrolled, Human) {
    let human = Human {
        yes,
        ..Human::default()
    };
    let mut ui = human.clone();
    let endpoints = setup(server, token).e.iter().map(Into::into).collect();
    let run = move || enroll(endpoints, token, Duration::from_millis(20), &mut ui);
    (std::thread::spawn(run), human)
}

fn code(p: &mut Peer, code: &str) {
    p.send(Control::Pair(Pair {
        code: code.into(),
        expires_in_s: 900,
    }));
}

fn asks_for_pairing(h: &Hello) {
    assert!(h.pair && h.temporary && h.enroll_token.is_none() && h.modules.is_empty());
}

fn public(m: &Machine) -> [u8; 32] {
    // Открытого ключа в `Machine` нет, поэтому он узнаётся рукопожатием.
    let server = homectl_noise::generate_keypair().unwrap();
    let (_, first) = homectl_noise::Initiator::start(&m.key, &server.public).unwrap();
    homectl_noise::accept(&server.private, &first).unwrap().peer
}

#[test]
fn invitation_goes_as_a_token() {
    let server = Server::new();
    let (t, human) = start(&server, Some("invite"), 0);
    // Обрыв до ответа: тот же ключ и то же приглашение.
    let (p, hello) = server.accept();
    assert_eq!(hello.enroll_token.as_deref(), Some("invite"));
    assert!(!hello.pair && hello.temporary);
    let key = p.key;
    p.drop_connection();
    let (p, hello) = server.welcome();
    assert_eq!(
        (p.key, hello.enroll_token.as_deref()),
        (key, Some("invite"))
    );
    assert_eq!(public(&t.join().unwrap().ok().unwrap()), key);
    assert_eq!(human.heard("invite"), 0);
}

#[test]
fn dead_invitation_is_not_retried() {
    let server = Server::new();
    let (t, human) = start(&server, Some("invite"), 5);
    server.accept().0.reject("bad_token", 0);
    let e = t.join().unwrap().err().unwrap().to_string();
    assert!(e.contains("больше не действует"), "{e}");
    assert_eq!(human.heard("Попробовать ещё раз"), 0);
}

#[test]
fn code_survives_a_broken_connection() {
    let server = Server::new();
    let (t, human) = start(&server, None, 0);
    let (mut p, hello) = server.accept();
    asks_for_pairing(&hello);
    let key = p.key;
    code(&mut p, "4821");
    // Пока владелец думает, приходит только `ping`.
    p.assert_silent_but_credit(Duration::from_millis(300));
    p.drop_connection();
    let (mut p, hello) = server.accept();
    asks_for_pairing(&hello);
    assert_eq!(p.key, key);
    code(&mut p, "4821");
    p.assert_silent_but_credit(Duration::from_millis(300));
    assert_eq!(human.heard("4821"), 1);
    assert_eq!(human.heard("код прежний"), 1);
    p.drop_connection();
    // Владелец согласился во время обрыва: сервер машину уже знает.
    let (_p, _) = server.welcome();
    assert_eq!(public(&t.join().unwrap().ok().unwrap()), key);
}

/// Заявку вытеснили, пока связи не было: код уже другой. Потом приём заявок выключили.
#[test]
fn replaced_code_is_shown_again() {
    let server = Server::new();
    let (t, human) = start(&server, None, 0);
    for text in ["4821", "7350"] {
        let (mut p, hello) = server.accept();
        asks_for_pairing(&hello);
        code(&mut p, text);
        p.assert_silent_but_credit(Duration::from_millis(300));
        assert_eq!(human.heard(text), 1);
        if text == "7350" {
            p.reject("pair_off", 60);
        } else {
            p.drop_connection();
        }
    }
    assert!(t.join().unwrap().is_err());
    assert_eq!(human.heard("код прежний"), 0);
    assert_eq!(human.heard("выключено в панели"), 1);
}

#[test]
fn refusals_can_be_retried() {
    let server = Server::new();
    let (t, human) = start(&server, None, 4);
    let (mut p, _) = server.accept();
    code(&mut p, "1111");
    p.reject("pair_expired", 0);
    server.accept().0.reject("pair_busy", 0);
    server.accept().0.reject("pair_off", 0);
    let (mut p, _) = server.accept();
    code(&mut p, "2222");
    p.reject("pair_denied", 0);
    let (mut p, _) = server.accept();
    code(&mut p, "3333");
    p.reject("pair_denied", 0);
    assert!(t.join().unwrap().is_err());
    let texts = ["1111", "2222", "3333"];
    for text in texts
        .iter()
        .chain(&["Время вышло", "слишком много", "разделе «Установщик»"])
    {
        assert_eq!(human.heard(text), 1, "{text}");
    }
    assert_eq!(human.heard("отклонил"), 2);
}

/// Программа агента с дописанным хвостом.
fn file(dir: &TempDir, tail: &[u8]) -> PathBuf {
    let name = format!("astward-remote-setup{}", std::env::consts::EXE_SUFFIX);
    let path = dir.0.join(name);
    fs::copy(built("homectl-agent"), &path).unwrap();
    let mut f = fs::OpenOptions::new().append(true).open(&path).unwrap();
    f.write_all(tail).unwrap();
    path
}

/// Права администратора не просит: иначе на экране появился бы запрос Windows.
fn run(program: &PathBuf, args: &[&str], answers: &str) -> (Option<i32>, String) {
    let mut c = Command::new(program);
    c.args(args).stdin(Stdio::piped());
    let c = c.stdout(Stdio::piped()).stderr(Stdio::piped());
    // Linux: соседний тест в миг запуска своей программы держит и этот файл открытым на запись.
    let mut child = loop {
        match c.spawn() {
            Err(e) if e.kind() == io::ErrorKind::ExecutableFileBusy => {
                std::thread::sleep(Duration::from_millis(10));
            }
            r => break r.unwrap(),
        }
    };
    let mut stdin = child.stdin.take().unwrap();
    // Программа могла закончить, не читая ответов.
    let _ = stdin.write_all(answers.as_bytes());
    drop(stdin);
    let o = child.wait_with_output().unwrap();
    let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
    (o.status.code(), text(&o.stdout) + &text(&o.stderr))
}

fn open(path: &PathBuf) -> Own {
    Own::read(fs::File::open(path).unwrap(), path.clone()).unwrap()
}

#[test]
fn tail_is_cut_off() {
    let (dir, server) = (TempDir::new(), Server::new());
    let original = fs::read(built("homectl-agent")).unwrap();
    let path = file(&dir, &encode(&setup(&server, Some("t"))).unwrap());
    let to = dir.0.join("copy");
    for (from, token) in [(path, Some("t")), (built("homectl-agent"), None)] {
        let own = open(&from);
        assert_eq!(own.setup.as_ref().and_then(|s| s.t.as_deref()), token);
        // Второй раз копируется при повторной попытке установки.
        for _ in 0..2 {
            own.copy_to(&mut fs::File::create(&to).unwrap()).unwrap();
            assert!(fs::read(&to).unwrap() == original);
        }
    }
}

/// Пока программа работает, её файл не подменить; удалить себя она может.
#[test]
fn own_file_is_held() {
    let me = std::env::current_exe().unwrap();
    let own = Own::open().unwrap();
    assert!(own.setup.is_none());
    println!("встроенный диск: {}", own.is_on_builtin_disk());
    #[cfg(windows)]
    {
        assert_eq!(own.path.file_name(), me.file_name());
        assert!(fs::rename(&me, me.with_extension("moved")).is_err());
        assert!(fs::OpenOptions::new().append(true).open(&me).is_err());
    }
    #[cfg(unix)]
    {
        let (dir, path) = (TempDir::new(), me);
        let (a, b) = (dir.0.join("a"), dir.0.join("b"));
        fs::copy(&path, &a).unwrap();
        let own = open(&a);
        fs::write(&b, "чужое").unwrap();
        fs::rename(&b, &a).unwrap();
        assert!(own.delete().is_err() && a.exists());
        own.copy_to(&mut fs::File::create(&b).unwrap()).unwrap();
        assert!(fs::read(&b).unwrap() == fs::read(&path).unwrap());
    }
}

#[test]
fn broken_tail_is_an_error() {
    let dir = TempDir::new();
    let empty: Setup = serde_json::from_value(json!({"e": []})).unwrap();
    let junk = [b"{]".as_slice(), &2u32.to_le_bytes(), MAGIC].concat();
    let huge = [b"{}".as_slice(), &u32::MAX.to_le_bytes(), MAGIC].concat();
    for tail in [junk, huge, encode(&empty).unwrap()] {
        let program = file(&dir, &tail);
        let (code, text) = run(&program, &["--no-elevate"], "");
        assert_eq!(code, Some(1), "{text}");
        assert!(text.contains("скачайте файл заново"), "{text}");
        // Явный режим работает и у такого файла.
        let data = dir.0.join("none");
        let data = data.to_str().unwrap();
        let (code, text) = run(&program, &["-status", "--data", data], "");
        assert_eq!(code, Some(0), "{text}");
        fs::remove_file(program).unwrap();
    }
}

/// Без согласия человека программа даже не обращается к серверу.
#[test]
fn nothing_happens_without_consent() {
    if privileged() {
        return;
    }
    let (dir, server) = (TempDir::new(), Server::new());
    let program = file(
        &dir,
        &encode(&setup(&server, Some("secret-invite"))).unwrap(),
    );
    let name = format!("homectl-test-no-{}", std::process::id());
    let args = ["--no-elevate", "--service-name", &name];
    for answers in ["", "y\nн\n"] {
        let (code, text) = run(&program, &args, answers);
        assert_eq!(code, Some(1), "{text}");
        assert!(text.contains("ничего не установлено"), "{text}");
        assert!(!text.contains("secret-invite") && !text.contains("Подключаюсь"));
    }
    server.assert_nobody();
}
