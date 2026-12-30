//! Настоящий `homectl` против поддельного HTTP-сервера в самом тесте.

#[path = "../../../tools/test_program.rs"]
mod test_program;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    path::PathBuf,
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicU32, Ordering},
        Arc, Mutex,
    },
    thread,
};
use test_program::program;

const TOKEN: &str = "hcl_0123456789012345678901234567890123456789012";

#[derive(Clone, Debug, PartialEq)]
struct Seen {
    /// `GET /tasks/7`
    what: String,
    range: String,
    body: Vec<u8>,
}

enum Reply {
    Json(u16, Value),
    Bytes(Vec<u8>),
    /// Обещает полную длину, но обрывает после стольких байт.
    Cut(Vec<u8>, usize),
    /// Запрос прочитан, соединение закрыто без ответа.
    Drop,
}

/// Каждый запрос получает номер по порядку среди таких же.
type Handler = dyn Fn(&Seen, usize) -> Reply + Send + Sync;

struct Server {
    url: String,
    log: Arc<Mutex<Vec<Seen>>>,
}

impl Server {
    fn start(handler: impl Fn(&Seen, usize) -> Reply + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let log = Arc::new(Mutex::new(Vec::new()));
        let (shared, handler) = (log.clone(), Arc::new(handler));
        // Поток живёт до конца процесса теста: ждать его некому.
        thread::spawn(move || {
            for tcp in listener.incoming().flatten() {
                let (log, handler) = (shared.clone(), handler.clone());
                thread::spawn(move || serve(tcp, &log, &*handler));
            }
        });
        Self { url, log }
    }

    fn seen(&self) -> Vec<String> {
        self.log
            .lock()
            .unwrap()
            .iter()
            .map(|s| s.what.clone())
            .collect()
    }

    fn body(&self, what: &str) -> Value {
        let log = self.log.lock().unwrap();
        serde_json::from_slice(&log.iter().find(|s| s.what == what).unwrap().body).unwrap()
    }
}

fn serve(tcp: TcpStream, log: &Mutex<Vec<Seen>>, handler: &Handler) {
    let mut r = BufReader::new(tcp);
    loop {
        let mut head = Vec::new();
        loop {
            let mut line = String::new();
            if r.read_line(&mut line).unwrap_or(0) == 0 {
                return;
            }
            if line == "\r\n" {
                break;
            }
            head.push(line.trim_end().to_owned());
        }
        let header = |name: &str| {
            let found = head.iter().find_map(|l| l.strip_prefix(name));
            found.unwrap_or_default().to_owned()
        };
        let wanted = if head[0].contains("/assistants/claim ") {
            String::new()
        } else {
            format!("Bearer {TOKEN}")
        };
        assert_eq!(header("Authorization: "), wanted);
        let mut body = vec![0; header("Content-Length: ").parse().unwrap_or(0)];
        r.read_exact(&mut body).unwrap();
        let line = head[0].strip_suffix(" HTTP/1.1").unwrap();
        let seen = Seen {
            what: line.replacen("/api/v1", "", 1),
            range: header("Content-Range: "),
            body,
        };
        let number = {
            let mut log = log.lock().unwrap();
            log.push(seen.clone());
            log.iter().filter(|s| s.what == seen.what).count()
        };
        let (status, body, sent) = match handler(&seen, number) {
            Reply::Json(status, v) => {
                let b = v.to_string().into_bytes();
                (status, b.clone(), b.len())
            }
            Reply::Bytes(b) => (200, b.clone(), b.len()),
            Reply::Cut(b, n) => (200, b, n),
            Reply::Drop => return,
        };
        let head = format!(
            "HTTP/1.1 {status} X\r\nContent-Length: {}\r\n\r\n",
            body.len()
        );
        let out = r.get_mut();
        let ok = out
            .write_all(head.as_bytes())
            .and_then(|()| out.write_all(&body[..sent]));
        if ok.is_err() || sent < body.len() {
            return;
        }
    }
}

struct Home(PathBuf);

impl Home {
    fn new(url: &str) -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let name = format!("homectl-клиент-{}-{n}", std::process::id());
        let home = Self(std::env::temp_dir().join(name));
        let _ = fs::remove_dir_all(&home.0);
        fs::create_dir_all(&home.0).unwrap();
        let r = home.run_with(&["login", url], &format!("{TOKEN}\n"));
        assert_eq!(r.exit, 0, "{}", r.err);
        assert!(!r.out.contains("hcl_") && !r.err.contains("hcl_"));
        home
    }

    fn path(&self, name: &str) -> String {
        self.0.join(name).to_str().unwrap().to_owned()
    }

    fn files(&self) -> Vec<String> {
        let all = fs::read_dir(&self.0).unwrap();
        let mut all: Vec<String> = all
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| n != "client.json")
            .collect();
        all.sort();
        all
    }

    fn run(&self, args: &[&str]) -> Run {
        self.run_with(args, "")
    }

    fn run_with(&self, args: &[&str], stdin: &str) -> Run {
        let mut child = Command::new(program("homectl"))
            .args(["--config", &self.path("client.json")])
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let _ = child.stdin.take().unwrap().write_all(stdin.as_bytes());
        let out = child.wait_with_output().unwrap();
        Run {
            exit: out.status.code().unwrap(),
            out: String::from_utf8(out.stdout).unwrap(),
            err: String::from_utf8(out.stderr).unwrap(),
        }
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Run {
    exit: i32,
    out: String,
    err: String,
}

fn machines() -> Reply {
    Reply::Json(
        200,
        json!({"machines": [
            {"id": 3, "name": "ноут", "online": true, "os": "windows", "arch": "x86_64",
             "agent_version": "0.1.0", "last_seen": 1},
        ]}),
    )
}

fn created(state: &str) -> Reply {
    let status = if state == "pending_approval" {
        202
    } else {
        201
    };
    Reply::Json(status, json!({"id": 7, "state": state}))
}

/// Задача 7 проходит эти состояния по одному на запрос и застывает в последнем.
fn task(states: &[&str], number: usize, extra: Value) -> Reply {
    let state = states[(number - 1).min(states.len() - 1)];
    let mut t = json!({"id": 7, "machine": 3, "module": "exec", "action": "run", "state": state,
                       "exit_code": null, "result": null, "error": null, "stdout": "",
                       "stderr": "", "artifacts": [],
                       "truncated": {"stdout": false, "stderr": false}});
    for (k, v) in extra.as_object().unwrap() {
        t[k] = v.clone();
    }
    Reply::Json(200, t)
}

/// Сервер, на котором задача 7 проходит `states`.
fn simple(states: &'static [&'static str], extra: Value) -> Server {
    Server::start(move |s, n| match s.what.as_str() {
        "GET /machines" => machines(),
        "POST /tasks" => created(states[0]),
        "GET /tasks/7" => task(states, n, extra.clone()),
        _ => Reply::Json(
            404,
            json!({"error": {"code": "not_found", "message": "нет"}}),
        ),
    })
}

#[test]
fn run_passes_output_and_exit_code() {
    let extra = json!({"exit_code": 3, "stdout": "привет\n", "stderr": "беда\n"});
    let server = simple(&["sent", "running", "ok"], extra);
    let home = Home::new(&server.url);
    let r = home.run(&["run", "--timeout", "5", "НОУТ", "dir", "/b", "--json"]);
    assert_eq!(
        (r.exit, r.out.as_str(), r.err.as_str()),
        (3, "привет\n", "беда\n")
    );
    let mut body = server.body("POST /tasks");
    let unique = body.as_object_mut().unwrap().remove("request_id").unwrap();
    assert_eq!(unique.as_str().unwrap().len(), 32);
    assert_eq!(
        body,
        json!({"machine": 3, "module": "exec", "action": "run", "run_as": "user",
               "args": {"cmd": "dir /b --json"}, "timeout_ms": 5000})
    );

    let r = home.run(&["--json", "run", "3", "dir"]);
    assert_eq!((r.exit, r.err.as_str()), (3, ""));
    let v: Value = serde_json::from_str(&r.out).unwrap();
    assert_eq!(
        (&v["stdout"], &v["exit_code"]),
        (&json!("привет\n"), &json!(3))
    );

    let r = home.run(&["run", "--no-wait", "3", "dir"]);
    assert_eq!((r.exit, r.out.as_str()), (0, "7\n"));
}

#[test]
fn approval_is_awaited() {
    let server = simple(
        &["pending_approval", "pending_approval", "running", "ok"],
        json!({"exit_code": 0}),
    );
    let home = Home::new(&server.url);
    let r = home.run(&["run", "ноут", "x"]);
    assert_eq!(r.exit, 0);
    assert_eq!(r.err.matches("ждёт подтверждения").count(), 1, "{}", r.err);

    let server = simple(&["pending_approval", "denied"], json!({}));
    let r = Home::new(&server.url).run(&["run", "ноут", "x"]);
    assert_eq!(r.exit, 254);
    assert!(r.err.contains("отклонил"), "{}", r.err);

    // Срок подтверждения и машина не в сети дают одно состояние, но разный смысл.
    let error = |code: &str| json!({"error": {"code": code, "message": "срок"}});
    let server = simple(&["pending_approval", "expired"], error("not_approved"));
    let r = Home::new(&server.url).run(&["--json", "ps", "ноут"]);
    assert_eq!(r.exit, 254);
    let v: Value = serde_json::from_str(&r.out).unwrap();
    assert_eq!(
        (&v["error"]["code"], &v["exit"]),
        (&json!("not_approved"), &json!(254))
    );
    let server = simple(&["expired"], error("offline"));
    let r = Home::new(&server.url).run(&["run", "ноут", "x"]);
    assert_eq!(r.exit, 253);
    assert!(r.err.contains("не в сети"));
}

#[test]
fn failures_have_codes() {
    let error = json!({"error": {"code": "module_crashed", "message": "упал\u{1b}[2J"}});
    let server = simple(&["error"], error);
    let home = Home::new(&server.url);
    let r = home.run(&["ps", "ноут"]);
    assert_eq!(r.exit, 253);
    assert!(r.err.contains("module_crashed") && !r.err.contains('\u{1b}'));
    assert_eq!(home.run(&["ps", "другой"]).exit, 255);
    assert_eq!(home.run(&["нечто"]).exit, 255);
    let r = home.run(&["--json", "ps"]);
    let v: Value = serde_json::from_str(&r.out).unwrap();
    assert_eq!(v["error"]["code"], "usage");
    // Просмотр неудачной задачи сам по себе удался, ожидание нет.
    assert_eq!(home.run(&["task", "7"]).exit, 0);
    assert_eq!(home.run(&["task", "--wait", "7"]).exit, 253);

    for (status, exit) in [(401, 255), (403, 254), (500, 255), (302, 255)] {
        let server = Server::start(move |_, _| {
            Reply::Json(status, json!({"error": {"code": "x", "message": "y"}}))
        });
        assert_eq!(Home::new(&server.url).run(&["machines"]).exit, exit);
    }
}

#[test]
fn broken_link_while_waiting_is_survived() {
    let server = Server::start(|s, n| match (s.what.as_str(), n) {
        ("GET /machines", _) => machines(),
        ("POST /tasks", _) => created("sent"),
        ("GET /tasks/7", 2 | 3) => Reply::Drop,
        ("GET /tasks/7", 4) => Reply::Json(502, json!(null)),
        ("GET /tasks/7", _) => task(&["running", "", "", "", "ok"], n, json!({"exit_code": 0})),
        _ => panic!("{}", s.what),
    });
    let r = Home::new(&server.url).run(&["run", "ноут", "x"]);
    assert_eq!(r.exit, 0, "{}", r.err);
    assert!(r.err.contains("пробую ещё"));
}

/// Ответ на создание потерян. Повтор идёт с тем же `request_id`, у другой задачи он свой.
#[test]
fn lost_creation_is_repeated_with_same_id() {
    let server = Server::start(|s, n| match (s.what.as_str(), n) {
        ("GET /machines", _) => machines(),
        ("POST /tasks", 1) => Reply::Drop,
        ("POST /tasks", 2) => Reply::Json(502, json!(null)),
        ("POST /tasks", _) => created("sent"),
        ("GET /tasks/7", n) => task(&["ok"], n, json!({"exit_code": 0})),
        _ => panic!("{}", s.what),
    });
    let home = Home::new(&server.url);
    assert_eq!(home.run(&["run", "ноут", "x"]).exit, 0);
    assert_eq!(home.run(&["run", "ноут", "x"]).exit, 0);
    let log = server.log.lock().unwrap();
    let posts: Vec<&Seen> = log.iter().filter(|s| s.what == "POST /tasks").collect();
    // Соединение после `GET /machines` общее, поэтому первый повтор мгновенный.
    assert_eq!(posts.len(), 4);
    assert!(posts[0] == posts[1] && posts[1] == posts[2]);
    assert_ne!(posts[2].body, posts[3].body);
}

/// Отказ сервера это ответ, а не обрыв: повторять нечего.
#[test]
fn refused_creation_is_not_repeated() {
    let server = Server::start(|s, _| match s.what.as_str() {
        "GET /machines" => machines(),
        _ => Reply::Json(
            429,
            json!({"error": {"code": "too_many_tasks", "message": "много"}}),
        ),
    });
    let r = Home::new(&server.url).run(&["run", "ноут", "x"]);
    assert_eq!(r.exit, 255);
    assert!(r.err.contains("too_many_tasks"), "{}", r.err);
    assert_eq!(server.seen(), ["GET /machines", "POST /tasks"]);
}

const PART: usize = 4 * 1024 * 1024;

/// Сервер, который принимает файл и рвёт связь на втором куске, успев записать его.
fn receiver(size: usize, stored: Arc<Mutex<Vec<u8>>>) -> Server {
    Server::start(move |s, n| {
        let mut stored = stored.lock().unwrap();
        match s.what.as_str() {
            "GET /machines" => machines(),
            "POST /tasks" => created("awaiting_input"),
            "GET /tasks/7/input" => Reply::Json(200, json!({"offset": stored.len(), "size": size})),
            "PUT /tasks/7/input" => {
                let range = s.range.strip_prefix("bytes ").unwrap();
                let (from, rest) = range.split_once('-').unwrap();
                let from: usize = from.parse().unwrap();
                let last = from + s.body.len() - 1;
                assert_eq!(rest, format!("{last}/{size}"));
                assert!(s.body.len() <= PART);
                if from != stored.len() {
                    let error = json!({"code": "bad_offset", "message": "продолжайте"});
                    return Reply::Json(409, json!({"offset": stored.len(), "error": error}));
                }
                if n == 3 {
                    let error = json!({"code": "busy", "message": "ещё пишется"});
                    return Reply::Json(409, json!({ "error": error }));
                }
                stored.extend_from_slice(&s.body);
                if n == 2 {
                    return Reply::Drop;
                }
                Reply::Json(
                    200,
                    json!({"offset": stored.len(), "state": "awaiting_input"}),
                )
            }
            "GET /tasks/7" => {
                let kind = json!({"module": "files", "action": "write"});
                task(&["pending_approval", "running", "ok"], n, kind)
            }
            _ => panic!("{}", s.what),
        }
    })
}

fn sample(n: usize) -> Vec<u8> {
    (0..n).map(|i| (i * 31 % 251) as u8).collect()
}

#[test]
fn put_continues_after_break() {
    let data = sample(PART * 3 + 1000);
    let stored = Arc::new(Mutex::new(Vec::new()));
    let server = receiver(data.len(), stored.clone());
    let home = Home::new(&server.url);
    fs::write(home.path("файл"), &data).unwrap();
    let r = home.run(&["put", "ноут", &home.path("файл"), "C:\\x"]);
    assert_eq!(r.exit, 0, "{}", r.err);
    assert!(*stored.lock().unwrap() == data);
    let sha: String = Sha256::digest(&data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let body = server.body("POST /tasks");
    assert_eq!(body["input"], json!({"size": data.len(), "sha256": sha}));
    assert_eq!(body["args"], json!({"path": "C:\\x", "overwrite": false}));
    // Дошедший кусок второй раз не отправлялся: 4 куска и один отказ «ещё пишется».
    let puts = server
        .seen()
        .iter()
        .filter(|s| s.starts_with("PUT"))
        .count();
    assert_eq!(puts, 5);
}

#[test]
fn put_resumes_by_number() {
    let data = sample(PART + 1000);
    let stored = Arc::new(Mutex::new(data[..PART].to_vec()));
    let server = receiver(data.len(), stored.clone());
    let home = Home::new(&server.url);
    fs::write(home.path("f"), &data).unwrap();
    let r = home.run(&["put", "--resume", "7", &home.path("f")]);
    assert_eq!(r.exit, 0, "{}", r.err);
    assert!(*stored.lock().unwrap() == data);
    let seen = server.seen();
    assert!(!seen.contains(&"POST /tasks".to_owned()));
    assert_eq!(seen.iter().filter(|s| s.starts_with("PUT")).count(), 1);
}

/// Ответ на последний кусок потерян, а задача уже кончилась и запись о файле удалена.
#[test]
fn put_believes_task_state() {
    let gone = || {
        Reply::Json(
            404,
            json!({"error": {"code": "not_found", "message": "нет"}}),
        )
    };
    let server = Server::start(move |s, n| match s.what.as_str() {
        "GET /machines" => machines(),
        "POST /tasks" => created("awaiting_input"),
        // Первый обрыв клиент повторяет сразу, поэтому нужен и второй.
        "PUT /tasks/7/input" => Reply::Drop,
        "GET /tasks/7/input" => gone(),
        "GET /tasks/7" => task(&["ok"], n, json!({})),
        _ => panic!("{}", s.what),
    });
    let home = Home::new(&server.url);
    fs::write(home.path("f"), "x").unwrap();
    let r = home.run(&["put", "ноут", &home.path("f"), "/x"]);
    assert_eq!(r.exit, 0, "{}", r.err);
}

/// Под ошибочным номером другая или уже законченная задача: это не успех.
#[test]
fn resume_checks_task() {
    let write = json!({"module": "files", "action": "write"});
    for (kind, state, text) in [
        (json!({}), "ok", "не отправка файла"),
        (json!({}), "running", "не отправка файла"),
        (write.clone(), "ok", "уже закончена (ok)"),
        (write.clone(), "expired", "уже закончена (expired)"),
    ] {
        let server = Server::start(move |s, n| match s.what.as_str() {
            "GET /tasks/7" => task(&[state], n, kind.clone()),
            _ => Reply::Json(
                404,
                json!({"error": {"code": "not_found", "message": "нет"}}),
            ),
        });
        let home = Home::new(&server.url);
        fs::write(home.path("f"), "data").unwrap();
        let r = home.run(&["put", "--resume", "7", &home.path("f")]);
        assert_eq!((r.exit, r.out.as_str()), (255, ""));
        assert!(r.err.contains(text), "{}", r.err);
        assert!(!server.seen().iter().any(|s| s.starts_with("PUT")));
    }
}

#[cfg(target_os = "linux")]
fn homectl(home: &Home, args: &[&str]) -> Command {
    let mut c = Command::new(program("homectl"));
    c.args(["--config", &home.path("client.json")]);
    c.args(args).stdin(Stdio::null());
    c
}

#[cfg(target_os = "linux")]
#[test]
fn unwritten_output_is_failure() {
    let server = simple(&["ok"], json!({"exit_code": 0, "stdout": "важное\n"}));
    let home = Home::new(&server.url);
    for args in [&["run", "ноут", "x"][..], &["--json", "machines"]] {
        let full = fs::OpenOptions::new().write(true).open("/dev/full");
        let out = homectl(&home, args).stdout(full.unwrap()).output().unwrap();
        assert_eq!(out.status.code(), Some(255));
        assert!(String::from_utf8(out.stderr)
            .unwrap()
            .contains("не записан"));
    }
    // Закрытый канал не ошибка: читателю хватило.
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let status = homectl(&home, &["machines"]).stdout(writer).status();
    assert_eq!(status.unwrap().code(), Some(0));
}

/// В настоящем терминале опасное вычищено, с `--raw` и в канале вывод нетронут.
#[cfg(target_os = "linux")]
#[test]
fn terminal_output_is_cleaned() {
    use std::os::fd::{FromRawFd, OwnedFd};
    const EVIL: &str = "\x1b]52;c;QQ==\x07\x1b[31mцвет\n";
    let server = simple(
        &["ok"],
        json!({"exit_code": 0, "stdout": EVIL, "stderr": EVIL}),
    );
    let home = Home::new(&server.url);
    let on_terminal = |args: &[&str]| {
        let (mut master, mut slave) = (0, 0);
        let none = std::ptr::null_mut();
        // SAFETY: оба дескриптора после проверки принадлежат только нам.
        let (master, slave) = unsafe {
            let made = libc::openpty(&mut master, &mut slave, none, none.cast(), none.cast());
            assert_eq!(made, 0);
            (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave))
        };
        let mut c = homectl(&home, args);
        c.stdout(slave.try_clone().unwrap()).stderr(slave);
        assert!(c.status().unwrap().success());
        // Копии конца терминала закрываются вместе с командой, иначе чтение не кончится.
        drop(c);
        let mut out = Vec::new();
        // После закрытия другого конца Linux отдаёт остаток и затем EIO.
        let _ = fs::File::from(master).read_to_end(&mut out);
        String::from_utf8(out).unwrap()
    };
    let shown = on_terminal(&["run", "ноут", "x"]);
    assert_eq!(shown.matches("\x1b[31mцвет").count(), 2, "{shown:?}");
    assert!(
        !shown.contains("\x1b]") && !shown.contains('\x07'),
        "{shown:?}"
    );
    let raw = on_terminal(&["run", "--raw", "ноут", "x"]);
    assert_eq!(raw.matches("\x1b]52").count(), 2, "{raw:?}");
    let piped = home.run(&["run", "ноут", "x"]);
    assert_eq!((piped.out.as_str(), piped.err.as_str()), (EVIL, EVIL));
}

/// Замена сокета проверяет то же, что замена `/dev/null`, но без root и без вреда.
#[cfg(unix)]
#[test]
fn get_replaces_only_files() {
    let server = sender(b"new".to_vec(), "screenshot.jpg", None);
    let home = Home::new(&server.url);
    let (socket, link) = (home.path("s"), home.path("l"));
    let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let r = home.run(&["get", "--overwrite", "ноут", "/x", &socket]);
    assert_eq!(r.exit, 255);
    assert!(r.err.contains("не обычный файл"), "{}", r.err);
    assert!(server.seen().is_empty());
    // Ссылка заменяется сама, её цель остаётся.
    fs::write(home.path("t"), "old").unwrap();
    std::os::unix::fs::symlink(home.path("t"), &link).unwrap();
    assert_eq!(
        home.run(&["get", "--overwrite", "ноут", "/x", &link]).exit,
        0
    );
    assert_eq!(fs::read(&link).unwrap(), b"new");
    assert_eq!(fs::read(home.path("t")).unwrap(), b"old");

    let requests = server.seen().len();
    let device = home.path("d");
    std::os::unix::fs::symlink("/dev/null", &device).unwrap();
    // Стандартный вывод здесь обычный файл, но ссылка в /dev общая для всех программ.
    let log = fs::File::create(home.path("log")).unwrap();
    let mut c = Command::new(program("homectl"));
    c.args(["--config", &home.path("client.json"), "get", "--overwrite"]);
    c.args(["ноут", "/x", "/dev/stdout"]).stdin(Stdio::null());
    let stdout = c.stdout(log).output().unwrap();
    let err = String::from_utf8(stdout.stderr).unwrap();
    assert!(err.contains("не обычный файл"), "{err}");
    let r = home.run(&["get", "--overwrite", "ноут", "/x", &device]);
    assert!(
        r.exit == 255 && r.err.contains("не обычный файл"),
        "{}",
        r.err
    );
    assert!(fs::symlink_metadata(&device).unwrap().is_symlink());
    assert_eq!(server.seen().len(), requests);
}

#[test]
fn stuck_upload_ends() {
    let server = Server::start(|s, _| match s.what.as_str() {
        "GET /machines" => machines(),
        "POST /tasks" => created("awaiting_input"),
        "PUT /tasks/7/input" => Reply::Json(409, json!({"offset": 0})),
        _ => panic!("{}", s.what),
    });
    let home = Home::new(&server.url);
    fs::write(home.path("f"), "x").unwrap();
    let r = home.run(&["put", "ноут", &home.path("f"), "/x"]);
    assert_eq!(r.exit, 255, "{}", r.err);
    assert_eq!(server.seen().len(), 4);
}

/// Задача 7 с одним файлом, чьё имя пытается выйти из каталога.
fn sender(data: Vec<u8>, name: &'static str, first: Option<usize>) -> Server {
    Server::start(move |s, n| match s.what.as_str() {
        "GET /machines" => machines(),
        "POST /tasks" => created("sent"),
        "GET /tasks/7" => {
            let artifact = json!({"name": name, "size": data.len()});
            task(&["ok"], n, json!({ "artifacts": [artifact] }))
        }
        "GET /tasks/7/artifacts/..%2F..%2Fevil" | "GET /tasks/7/artifacts/screenshot.jpg" => {
            match first {
                Some(cut) if n == 1 => Reply::Cut(data.clone(), cut),
                _ => Reply::Bytes(data.clone()),
            }
        }
        _ => panic!("{}", s.what),
    })
}

#[test]
fn get_writes_only_where_told() {
    let data = sample(300_000);
    let server = sender(data.clone(), "../../evil", Some(100_000));
    let home = Home::new(&server.url);
    let target = home.path("мой файл");
    let r = home.run(&["get", "ноут", "/etc/x", &target]);
    assert_eq!(r.exit, 0, "{}", r.err);
    assert!(fs::read(&target).unwrap() == data);
    assert_eq!(home.files(), ["мой файл"]);

    // Существующее не затирается, и владельца не беспокоят зря.
    fs::write(&target, "моё").unwrap();
    let before = server.seen().len();
    assert_eq!(home.run(&["get", "ноут", "/etc/x", &target]).exit, 255);
    let dir = home.0.to_str().unwrap().to_owned();
    assert_eq!(home.run(&["get", "ноут", "/etc/x", &dir]).exit, 255);
    assert_eq!(server.seen().len(), before);
    assert_eq!(fs::read(&target).unwrap(), "моё".as_bytes());
    let r = home.run(&["get", "--overwrite", "ноут", "/etc/x", &target]);
    assert_eq!(r.exit, 0, "{}", r.err);
    assert!(fs::read(&target).unwrap() == data);
    assert_eq!(home.files(), ["мой файл"]);
}

#[test]
fn failed_get_leaves_nothing() {
    let server = simple(&["denied"], json!({}));
    let home = Home::new(&server.url);
    assert_eq!(home.run(&["get", "ноут", "/x", &home.path("f")]).exit, 254);
    assert!(home.files().is_empty());
}

#[test]
fn screenshot_format_follows_name() {
    let server = sender(b"\xff\xd8\xff".to_vec(), "screenshot.jpg", None);
    let home = Home::new(&server.url);
    let target = home.path("экран.JPG");
    let r = home.run(&["--json", "screenshot", "--display", "2", "ноут", &target]);
    assert_eq!(r.exit, 0, "{}", r.err);
    let v: Value = serde_json::from_str(&r.out).unwrap();
    assert_eq!(v, json!({"id": 7, "path": target, "size": 3}));
    let args = json!({"format": "jpeg", "display": 2});
    assert_eq!(server.body("POST /tasks")["args"], args);
    assert_eq!(
        home.run(&["screenshot", "ноут", &home.path("x.bmp")]).exit,
        255
    );
}

/// Экран: задача 7 с картинкой `screen.jpg` или без неё.
fn screen(result: Value, picture: Option<&'static [u8]>) -> Server {
    Server::start(move |s, n| match s.what.as_str() {
        "GET /machines" => machines(),
        "POST /tasks" => created("sent"),
        "GET /tasks/7" => {
            let files = picture.map(|p| json!({"name": "screen.jpg", "size": p.len()}));
            let files: Vec<Value> = files.into_iter().collect();
            task(&["ok"], n, json!({"result": result, "artifacts": files}))
        }
        "GET /tasks/7/artifacts/screen.jpg" => Reply::Bytes(picture.unwrap().to_vec()),
        _ => panic!("{}", s.what),
    })
}

const VIEW: &str = "1:-1920,0,1920,1080:0,0,1920,1080:1568,882";

#[test]
fn look_saves_picture() {
    let result = json!({"view": VIEW, "width": 1568, "height": 882, "cursor": {"x": 5, "y": 6},
                        "window": {"title": "Блок\u{1b}[2Jнот", "elevated": true}});
    let server = screen(result, Some(b"\xff\xd8\xff"));
    let home = Home::new(&server.url);
    let target = home.path("экран.jpg");
    let look = ["look", "ноут", "-o", &target, "--max-side", "800"];
    let r = home.run(&look);
    assert_eq!(r.exit, 0, "{}", r.err);
    for part in [&target, VIEW, "1568x882", "Блок", "администратора", "5,6"] {
        assert!(r.out.contains(part), "{part}: {}", r.out);
    }
    assert!(!r.out.contains('\u{1b}'));
    assert_eq!(fs::read(&target).unwrap(), b"\xff\xd8\xff");
    let args = json!({"format": "jpeg", "max_side": 800});
    assert_eq!(server.body("POST /tasks")["args"], args);

    // Чужое не затирается, и владельца не беспокоят зря.
    let before = server.seen().len();
    assert_eq!(home.run(&look).exit, 255);
    assert_eq!(server.seen().len(), before);
    assert_eq!(home.run(&[&look[..], &["--overwrite"]].concat()).exit, 0);

    // Без -o: каждый раз новый файл.
    let mut made = Vec::new();
    for _ in 0..2 {
        let r = home.run(&[
            "--json", "look", "--view", VIEW, "--area", "1,2,3,4", "ноут",
        ]);
        let v: Value = serde_json::from_str(&r.out).unwrap();
        let path = PathBuf::from(v["path"].as_str().unwrap());
        assert!(path.starts_with(std::env::temp_dir()), "{path:?}");
        assert_eq!(v["result"]["view"], VIEW);
        assert_eq!(fs::read(&path).unwrap(), b"\xff\xd8\xff");
        made.push(path);
    }
    assert_ne!(made[0], made[1]);
    for path in made {
        fs::remove_file(path).unwrap();
    }
}

#[test]
fn act_keeps_steps_private() {
    const STEPS: &str = r#"[{"do":"text","text":"секрет-7"},{"do":"key","keys":"enter"}]"#;
    let result = json!({"view": "1:$(calc)", "window": null, "cursor": null, "done": 1, "total": 2,
                        "stopped": {"step": 2, "code": "user_active"}});
    let server = screen(result, None);
    let home = Home::new(&server.url);
    let r = home.run_with(&["act", "ноут", "--view", VIEW, "--no-look"], STEPS);
    assert_eq!(r.exit, 1, "{}", r.err);
    assert!(
        r.out.contains("1 из 2") && r.out.contains("user_active"),
        "{}",
        r.out
    );
    // Строку вставляют в следующую команду.
    assert!(!r.out.contains("calc"), "{}", r.out);
    let args = json!({"view": VIEW, "look": false, "steps": STEPS});
    assert_eq!(server.body("POST /tasks")["args"], args);
    assert!(!format!("{}{}", r.out, r.err).contains("секрет-7"));

    // Файл из PowerShell начинается с невидимого знака.
    let file = home.path("шаги.json");
    fs::write(&file, format!("\u{feff}{STEPS}\r\n")).unwrap();
    assert_eq!(home.run(&["act", "ноут", "--steps", &file]).exit, 1);
    let log = server.log.lock().unwrap();
    let last = log.iter().rfind(|s| s.what == "POST /tasks").unwrap();
    let body: Value = serde_json::from_slice(&last.body).unwrap();
    assert_eq!(body["args"], json!({ "steps": STEPS }));
    let before = log.len();
    drop(log);

    let long = format!("[\"{}\"]", "секрет-7".repeat(2000));
    let many = format!("[{}1]", "1,".repeat(50));
    for bad in ["", "[]", "{\"секрет-7\":1}", "[\"секрет-7\"", &long, &many] {
        let r = home.run_with(&["act", "ноут"], bad);
        assert_eq!(r.exit, 255);
        assert!(!r.err.contains("секрет-7"), "{}", r.err);
    }
    let r = home.run(&["act", "ноут", "--steps", STEPS]);
    assert!(r.exit == 255 && !r.err.contains("секрет-7"), "{}", r.err);
    assert_eq!(server.log.lock().unwrap().len(), before);
}

#[test]
fn wait_tells_if_not_met() {
    for (met, exit) in [(true, 0), (false, 1)] {
        let server = screen(json!({"view": VIEW, "met": met}), Some(b"\xff\xd8"));
        let home = Home::new(&server.url);
        let target = home.path("a.jpg");
        let r = home.run(&[
            "wait", "ноут", "--until", "still", "--limit", "900", "-o", &target,
        ]);
        assert_eq!(r.exit, exit, "{}", r.err);
        assert_eq!(r.out.contains("не дождались"), !met);
        let args = json!({"until": "still", "limit_ms": 900});
        assert_eq!(server.body("POST /tasks")["args"], args);
    }
}

#[test]
fn tables_and_call() {
    let result = json!({"count": 1, "truncated": true, "entries": [
        {"name": "отчёт\u{1b}.txt", "type": "file", "size": 2048, "modified": 0}]});
    let server = simple(&["ok"], json!({ "result": result }));
    let home = Home::new(&server.url);
    let r = home.run(&["machines"]);
    assert!(
        r.out.contains("ноут") && r.out.contains("windows x86_64"),
        "{}",
        r.out
    );
    let r = home.run(&["ls", "ноут", "C:\\"]);
    assert!(
        r.out.contains("2.0 КиБ") && r.out.contains("1970-01-01 00:00"),
        "{}",
        r.out
    );
    assert!(r.out.contains("--after") && !r.out.contains('\u{1b}'));
    let args = r#"{"pid":5,"started":6}"#;
    let r = home.run(&["call", "--system", "ноут", "processes.kill", args]);
    assert_eq!(r.exit, 0, "{}", r.err);
    let log = server.log.lock().unwrap();
    let last = log.iter().rfind(|s| s.what == "POST /tasks").unwrap();
    let body: Value = serde_json::from_slice(&last.body).unwrap();
    assert_eq!(
        (&body["action"], &body["run_as"]),
        (&json!("kill"), &json!("system"))
    );
    assert_eq!(body["args"], json!({"pid": 5, "started": 6}));
}

#[test]
fn cancel_asks_server() {
    let server = Server::start(|s, _| {
        assert_eq!(s.what, "DELETE /tasks/7");
        Reply::Json(202, json!({"id": 7, "state": "running"}))
    });
    assert_eq!(Home::new(&server.url).run(&["cancel", "7"]).exit, 0);
}

#[test]
fn login_refuses_bad_input() {
    let home = Home::new("http://127.0.0.1:1");
    let old = fs::read(home.path("client.json")).unwrap();
    let token = format!("{TOKEN}\n");
    assert_eq!(
        home.run_with(&["login", "https://a"], "не токен\n").exit,
        255
    );
    assert_eq!(home.run_with(&["login", "ftp://a"], &token).exit, 255);
    assert_eq!(fs::read(home.path("client.json")).unwrap(), old);
    // Повторный вход заменяет настройки.
    assert_eq!(home.run_with(&["login", "https://b"], &token).exit, 0);
    assert_ne!(fs::read(home.path("client.json")).unwrap(), old);
    assert!(home.files().is_empty());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let path = home.path("client.json");
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(home.run(&["machines"]).err.contains("chmod 600"));
    }
}
