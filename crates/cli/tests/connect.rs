//! Программа как модуль и как файл из панели против поддельного сервера. Домашний каталог
//! всегда временный.

#[path = "../../../tools/test_program.rs"]
mod test_program;

use homectl_proto::ticket::{self, Ticket};
use serde_json::{json, Value};
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::{Arc, Mutex},
    thread,
};

const TOKEN: &str = "hcl_0123456789012345678901234567890123456789012";
const CODE: &str = "секретный-код";

/// Адрес и полученные запросы: первая строка, есть ли токен, тело.
type Log = Arc<Mutex<Vec<(String, bool, String)>>>;

/// Код действует один раз, `machines` отвечает `status`.
fn server(status: u16) -> (String, Log) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let log = Log::default();
    let seen = log.clone();
    thread::spawn(move || {
        let mut spent = false;
        let right = json!({"code": CODE}).to_string();
        for tcp in listener.incoming().flatten() {
            let mut r = BufReader::new(tcp);
            let mut head = String::new();
            while !head.ends_with("\r\n\r\n") {
                if r.read_line(&mut head).unwrap_or(0) == 0 {
                    break;
                }
            }
            let length = head
                .lines()
                .find_map(|l| l.strip_prefix("Content-Length: "));
            let mut body = vec![0; length.map_or(0, |n| n.parse().unwrap())];
            r.read_exact(&mut body).unwrap();
            let body = String::from_utf8(body).unwrap();
            let line = head.lines().next().unwrap_or_default().to_owned();
            let (status, reply) = if line.starts_with("POST /api/v1/assistants/claim ") {
                let good = !spent && body == right;
                spent |= good;
                if good {
                    (200, json!({"id": 5, "name": "codex", "token": TOKEN}))
                } else {
                    let e = json!({"code": "bad_code", "message": "код не подходит"});
                    (404, json!({ "error": e }))
                }
            } else {
                (status, json!({"machines": []}))
            };
            let known = head.contains(&format!("Authorization: Bearer {TOKEN}\r\n"));
            seen.lock().unwrap().push((line, known, body));
            let reply = reply.to_string();
            let _ = write!(
                r.get_mut(),
                "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                reply.len()
            );
        }
    });
    (url, log)
}

/// В Linux файл, который ещё открыт на запись в запускаемом рядом процессе, не запустить.
static STARTS: Mutex<()> = Mutex::new(());

fn one_by_one() -> std::sync::MutexGuard<'static, ()> {
    STARTS.lock().unwrap_or_else(|e| e.into_inner())
}

struct Home(PathBuf);

impl Home {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("homectl-дом-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn file(&self, name: &str) -> PathBuf {
        self.0.join(".homectl").join(name)
    }

    fn installed(&self) -> PathBuf {
        self.file(&format!("homectl{}", std::env::consts::EXE_SUFFIX))
    }

    /// Копия программы с дописанными данными.
    fn copy(&self, name: &str, tail: &[u8]) -> PathBuf {
        let path = self
            .0
            .join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
        let from = test_program::program("homectl");
        let _guard = one_by_one();
        fs::copy(from, &path).unwrap();
        let mut f = fs::File::options().append(true).open(&path).unwrap();
        f.write_all(tail).unwrap();
        path
    }

    fn command(&self, program: &Path) -> Command {
        let mut c = Command::new(program);
        c.env("USERPROFILE", &self.0).env("HOME", &self.0);
        c.stdin(Stdio::piped());
        c.stdout(Stdio::piped()).stderr(Stdio::piped());
        c
    }

    fn run(&self, program: &Path, args: &[&str], stdin: &str) -> Output {
        let mut command = self.command(program);
        let guard = one_by_one();
        let mut child = command.args(args).spawn().unwrap();
        drop(guard);
        let _ = child.stdin.take().unwrap().write_all(stdin.as_bytes());
        child.wait_with_output().unwrap()
    }

    fn module(&self, url: &str) -> (Value, Output) {
        let start = json!({"t": "start", "api": 1, "id": 1, "action": "connect", "run_as": "user",
                           "args": {"url": url, "code": CODE}});
        let out = self.run(&self.copy("assistant", b""), &[], &format!("{start}\n"));
        (serde_json::from_slice(&out.stdout).unwrap(), out)
    }

    fn names(&self) -> Vec<String> {
        let all = fs::read_dir(self.0.join(".homectl")).unwrap();
        let mut all: Vec<_> = all
            .map(|f| f.unwrap().file_name().into_string().unwrap())
            .collect();
        all.sort();
        all
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn silent(out: &Output) {
    for part in [&out.stdout, &out.stderr] {
        let text = String::from_utf8_lossy(part);
        assert!(!text.contains(TOKEN) && !text.contains(CODE), "{text}");
    }
}

fn tail(url: &str) -> Vec<u8> {
    let ticket = Ticket {
        u: url.into(),
        c: CODE.into(),
    };
    ticket::encode(&ticket).unwrap()
}

#[test]
fn module_connects() {
    let (url, log) = server(200);
    let home = Home::new("module");
    fs::create_dir(home.0.join(".homectl")).unwrap();
    fs::write(home.file("client.json"), "владельца").unwrap();
    fs::write(home.file("codex.json"), "чужой").unwrap();
    let (done, out) = home.module(&url);
    silent(&out);
    assert_eq!(done["t"], "done", "{done}");
    let result = &done["result"];
    let exe = format!("homectl{}", std::env::consts::EXE_SUFFIX);
    let mut want = vec![
        "assistant.md",
        "client.json",
        "codex-2.json",
        "codex.json",
        &exe,
    ];
    want.sort();
    assert_eq!(home.names(), want);
    assert_eq!(
        fs::read_to_string(home.file("client.json")).unwrap(),
        "владельца"
    );
    assert_eq!(
        fs::read_to_string(home.file("codex.json")).unwrap(),
        "чужой"
    );
    let program = fs::read(test_program::program("homectl")).unwrap();
    assert!(fs::read(home.installed()).unwrap() == program);
    for (key, file) in [
        ("program", home.installed()),
        ("config", home.file("codex-2.json")),
        ("guide", home.file("assistant.md")),
    ] {
        assert_eq!(result[key], file.to_str().unwrap());
        let message = result["message"].as_str().unwrap();
        assert!(message.contains(file.to_str().unwrap()), "{message}");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let mode = fs::metadata(home.file("codex-2.json")).unwrap().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    let seen = log.lock().unwrap().clone();
    let lines: Vec<_> = seen
        .iter()
        .map(|(l, known, _)| (l.as_str(), *known))
        .collect();
    assert_eq!(
        lines,
        [
            ("POST /api/v1/assistants/claim HTTP/1.1", false),
            ("GET /api/v1/machines HTTP/1.1", true)
        ]
    );
    // Полученным доступом можно пользоваться.
    let config = home.file("codex-2.json");
    let args = ["--config", config.to_str().unwrap(), "machines"];
    assert!(home.run(&home.installed(), &args, "").status.success());

    // Код второй раз не подходит, и файлы от этого не меняются.
    let (fail, out) = home.module(&url);
    silent(&out);
    assert_eq!(
        (&fail["t"], &fail["code"]),
        (&json!("fail"), &json!("bad_code"))
    );
    assert_eq!(home.names(), want);
}

#[test]
fn downloaded_file_connects() {
    let (url, _) = server(200);
    let home = Home::new("file");
    let file = home.copy("astward-remote-connect (1)", &tail(&url));
    let out = home.run(&file, &[], "\n");
    silent(&out);
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(
        text.contains(home.file("codex.json").to_str().unwrap()),
        "{text}"
    );
    let program = fs::read(test_program::program("homectl")).unwrap();
    assert!(
        fs::read(home.installed()).unwrap() == program,
        "код остался в программе"
    );
    // С аргументами это обычный клиент.
    let out = home.run(&file, &["--help"], "");
    assert!(String::from_utf8(out.stdout)
        .unwrap()
        .contains("homectl login"));

    let out = home.run(&file, &[], "");
    silent(&out);
    assert!(!out.status.success());
    assert!(String::from_utf8(out.stderr)
        .unwrap()
        .contains("код не подходит"));

    let broken = home.copy("broken", ticket::MAGIC);
    let out = home.run(&broken, &[], "");
    assert!(String::from_utf8(out.stderr).unwrap().contains("испорчены"));
}

#[test]
fn failed_check_leaves_no_access() {
    let (url, _) = server(401);
    let home = Home::new("check");
    let (fail, out) = home.module(&url);
    silent(&out);
    assert_eq!(fail["t"], "fail");
    assert!(!home.file("codex.json").exists());

    let (url, _) = server(401);
    let out = home.run(&home.copy("refused", &tail(&url)), &[], "");
    silent(&out);
    assert!(!out.status.success());
    assert!(!home.file("codex.json").exists());
}

/// Сервер мог уже засчитать подключение: файл доступа остаётся, но только у скачанного файла.
#[test]
fn unclear_check_keeps_access_of_file() {
    let home = Home::new("unclear");
    let (url, _) = server(500);
    let (fail, _) = home.module(&url);
    assert_eq!(fail["t"], "fail");
    assert!(!home.file("codex.json").exists());

    let (url, _) = server(500);
    let out = home.run(&home.copy("lost", &tail(&url)), &[], "");
    silent(&out);
    assert!(!out.status.success());
    let access = home.file("codex.json");
    assert!(access.exists());
    let text = String::from_utf8(out.stdout).unwrap();
    let command = format!("--config \"{}\" machines", access.display());
    assert!(
        text.contains(&command) && text.contains("10 минут"),
        "{text}"
    );
}

/// Без данных в конце всё как раньше: справка, и ничего не записано.
#[test]
fn plain_start_is_the_same() {
    let home = Home::new("plain");
    let out = home.run(&home.copy("homectl", b""), &[], "");
    assert!(out.status.success());
    assert!(String::from_utf8(out.stdout)
        .unwrap()
        .contains("homectl login"));
    assert!(!home.0.join(".homectl").exists());
}

/// Прежняя программа работает: её файл Windows заменить не даст.
#[test]
fn busy_program_is_moved_aside() {
    let (url, _) = server(200);
    let home = Home::new("busy");
    fs::create_dir(home.0.join(".homectl")).unwrap();
    // Ждёт токен из stdin. Лишние байты отличают её от новой.
    let program = home.copy("старая", b"old");
    fs::rename(program, home.installed()).unwrap();
    let guard = one_by_one();
    let mut busy = home
        .command(&home.installed())
        .args(["login", "https://panel.example.com"])
        .spawn()
        .unwrap();
    drop(guard);
    let (done, _) = home.module(&url);
    assert_eq!(done["t"], "done", "{done}");
    let program = fs::read(test_program::program("homectl")).unwrap();
    assert!(fs::read(home.installed()).unwrap() == program);
    assert_eq!(
        home.names().iter().any(|n| n.ends_with(".old0")),
        cfg!(windows)
    );
    assert!(busy.try_wait().unwrap().is_none());
    drop(busy.stdin.take());
    busy.wait().unwrap();
}
