//! Модуль настоящим процессом через stdin/stdout.

#[path = "../../../tools/test_program.rs"]
mod test_program;

use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    sync::atomic::{AtomicU32, Ordering},
};
use test_program::program;

struct Dir(PathBuf);

impl Dir {
    fn new() -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("homectl-файлы-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Dir(dir)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Module {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
}

impl Module {
    fn start(action: &str, args: Value) -> Self {
        let mut child = Command::new(program("files"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut m = Module {
            stdin: child.stdin.take(),
            stdout: BufReader::new(child.stdout.take().unwrap()),
            child,
        };
        m.send(
            json!({"t": "start", "api": 1, "id": 1, "action": action, "args": args,
                      "run_as": "user", "timeout_ms": null}),
        );
        m
    }

    fn send(&mut self, v: Value) {
        let stdin = self.stdin.as_mut().unwrap();
        // Модуль вправе закончить раньше, чем прочитает всё.
        let _ = stdin.write_all(format!("{v}\n").as_bytes());
    }

    fn data(&mut self, bytes: &[u8]) {
        for part in bytes.chunks(32 * 1024) {
            self.send(json!({"t": "data", "b64": STANDARD.encode(part)}));
        }
    }

    fn next(&mut self) -> Value {
        let mut line = String::new();
        self.stdout.read_line(&mut line).unwrap();
        assert!(line.len() <= 64 * 1024 + 1);
        serde_json::from_str(&line).unwrap_or_else(|e| panic!("{line:?}: {e}"))
    }

    /// Читает до последней строки: события, поток 3, итог.
    fn finish(mut self) -> (Vec<Value>, Vec<u8>, Value) {
        let (mut events, mut data) = (Vec::new(), Vec::new());
        loop {
            let v = self.next();
            match v["t"].as_str().unwrap() {
                "data" => {
                    assert_eq!(v["stream"], 3);
                    data.extend(STANDARD.decode(v["b64"].as_str().unwrap()).unwrap());
                }
                "eof" => assert_eq!(v["stream"], 3),
                "event" => events.push(v),
                _ => {
                    self.child.wait().unwrap();
                    return (events, data, v);
                }
            }
        }
    }

    fn eof(mut self) -> Value {
        self.send(json!({"t": "eof"}));
        self.finish().2
    }
}

impl Drop for Module {
    fn drop(&mut self) {
        self.stdin = None;
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn call(action: &str, args: Value) -> Value {
    Module::start(action, args).finish().2
}

fn ok(v: Value) -> Value {
    assert_eq!(v["t"], "done", "{v}");
    v["result"].clone()
}

fn failed(v: Value, code: &str) {
    assert_eq!((&v["t"], &v["code"]), (&json!("fail"), &json!(code)), "{v}");
}

fn sha(b: &[u8]) -> String {
    Sha256::digest(b)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn part(p: &Path) -> PathBuf {
    let mut s = p.as_os_str().to_owned();
    s.push(".homectl-part");
    s.into()
}

fn body(n: usize) -> Vec<u8> {
    (0..n).map(|i| (i * 31 % 251) as u8).collect()
}

/// Ссылка на каталог. Junction не требует прав, в отличие от символической ссылки.
fn link_dir(target: &Path, link: &Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).unwrap();
    #[cfg(windows)]
    assert!(Command::new("cmd")
        .args(["/c", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .stdout(Stdio::null())
        .status()
        .unwrap()
        .success());
}

/// Начинает запись и возвращает модуль вместе с данными события `resume`.
fn write(path: &Path, data: &[u8]) -> (Module, Value) {
    let args = json!({"path": path, "size": data.len(), "sha256": sha(data)});
    let mut m = Module::start("write", args);
    let v = m.next();
    assert_eq!(v["name"], "resume", "{v}");
    (m, v["data"].clone())
}

#[test]
fn round_trip_with_russian_and_long_path() {
    let d = Dir::new();
    // Длиннее MAX_PATH (260), каждое имя в пределах 255 байт.
    let deep = (0..6).fold(d.0.join("Мои документы"), |p, i| {
        p.join(format!("{i}-{}", "длинное имя ".repeat(5).trim()))
    });
    assert!(deep.to_str().unwrap().chars().count() > 300);
    failed(call("mkdir", json!({"path": deep})), "bad_args");
    ok(call("mkdir", json!({"path": deep, "parents": true})));

    let file = deep.join("Отчёт за год.bin");
    let data = body(200_000);
    let (mut m, resume) = write(&file, &data);
    assert_eq!(resume, json!({"offset": 0, "sha256_prefix": sha(b"")}));
    m.data(&data);
    ok(m.eof());
    assert!(!part(&file).exists());

    let (events, got, end) = Module::start("read", json!({"path": file})).finish();
    ok(end);
    assert_eq!(
        events[0]["data"],
        json!({"stream": 3, "name": "Отчёт за год.bin", "size": data.len()})
    );
    assert!(got == data);

    let moved = deep.join("Новое имя.bin");
    ok(call("rename", json!({"path": file, "to": moved})));
    let s = ok(call("stat", json!({"path": moved})));
    assert_eq!(
        (&s["type"], &s["size"]),
        (&json!("file"), &json!(data.len()))
    );
    let l = ok(call("list", json!({"path": deep})));
    assert_eq!(l["entries"][0]["name"], "Новое имя.bin");
    ok(call("delete", json!({"path": moved})));
    failed(call("stat", json!({"path": moved})), "bad_args");
}

#[test]
fn interrupted_write_resumes() {
    let d = Dir::new();
    let file = d.0.join("файл");
    let data = body(300_000);
    let half = 5 * 32 * 1024;

    let (mut m, _) = write(&file, &data);
    m.data(&data[..half]);
    // Агент исчез: stdin закрылся без eof.
    m.stdin = None;
    assert_eq!(m.finish().2["t"], "fail");
    assert!(!file.exists());
    assert!(fs::read(part(&file)).unwrap() == data[..half]);

    let (mut m, resume) = write(&file, &data);
    assert_eq!(
        resume,
        json!({"offset": half, "sha256_prefix": sha(&data[..half])})
    );
    m.data(&data[half..]);
    ok(m.eof());
    assert!(fs::read(&file).unwrap() == data);
}

#[test]
fn foreign_part_is_reset() {
    let d = Dir::new();
    let file = d.0.join("f");
    let data = body(50_000);
    fs::write(part(&file), b"other file").unwrap();
    let (mut m, resume) = write(&file, &data);
    assert_eq!(resume["offset"], 10);
    m.send(json!({"t": "event", "name": "resume_reset", "data": {}}));
    m.data(&data);
    ok(m.eof());
    assert!(fs::read(&file).unwrap() == data);

    // `.part` длиннее нового файла точно чужой.
    let file = d.0.join("g");
    fs::write(part(&file), body(60_000)).unwrap();
    let (mut m, resume) = write(&file, &data);
    assert_eq!(resume["offset"], 0);
    m.data(&data);
    ok(m.eof());
    assert!(fs::read(&file).unwrap() == data);
}

#[test]
fn bad_input_leaves_target_alone() {
    let d = Dir::new();
    let file = d.0.join("f");
    let data = body(40_000);

    // Верный размер, неверное содержимое.
    let (mut m, _) = write(&file, &data);
    let mut wrong = data.clone();
    wrong[20_000] ^= 1;
    m.data(&wrong);
    failed(m.eof(), "bad_args");
    assert!(!file.exists() && !part(&file).exists());

    // Меньше объявленного: остаток можно докачать.
    let (mut m, _) = write(&file, &data);
    m.data(&data[..100]);
    failed(m.eof(), "bad_args");
    assert!(!file.exists() && part(&file).exists());

    // Больше объявленного (в `.part` уже 100 байт).
    let (mut m, _) = write(&file, &data);
    m.data(&data);
    failed(m.finish().2, "bad_args");
    fs::remove_file(part(&file)).unwrap();

    // Сброс посреди данных.
    let (mut m, _) = write(&file, &data);
    m.data(&data[..1]);
    m.send(json!({"t": "event", "name": "resume_reset", "data": {}}));
    failed(m.finish().2, "bad_args");
    assert!(!file.exists());

    for args in [
        json!({"path": file}),
        json!({"path": file, "size": -1, "sha256": sha(b"")}),
        json!({"path": file, "size": 1, "sha256": "xyz"}),
        json!({"path": "f", "size": 1, "sha256": sha(b"")}),
    ] {
        failed(call("write", args), "bad_args");
    }
}

#[test]
fn existing_file_needs_overwrite() {
    let d = Dir::new();
    let (a, b) = (d.0.join("a"), d.0.join("b"));
    fs::write(&a, "a").unwrap();
    fs::write(&b, "b").unwrap();
    let args =
        |overwrite: bool| json!({"path": a, "size": 0, "sha256": sha(b""), "overwrite": overwrite});
    failed(call("write", args(false)), "bad_args");
    assert_eq!(fs::read(&a).unwrap(), b"a");
    ok(Module::start("write", args(true)).eof());
    assert_eq!(fs::read(&a).unwrap(), b"");

    failed(call("rename", json!({"path": b, "to": a})), "bad_args");
    ok(call(
        "rename",
        json!({"path": b, "to": a, "overwrite": true}),
    ));
    assert_eq!(fs::read(&a).unwrap(), b"b");
    // Смена только регистра не считается затиранием.
    ok(call("rename", json!({"path": a, "to": d.0.join("A")})));
}

#[test]
fn second_writer_is_refused() {
    let d = Dir::new();
    let file = d.0.join("f");
    let data = body(1000);
    let (mut first, _) = write(&file, &data);
    let args = json!({"path": file, "size": 1000, "sha256": sha(&data)});
    failed(call("write", args), "internal");
    first.data(&data);
    ok(first.eof());
    assert!(fs::read(&file).unwrap() == data);
}

#[test]
fn big_list_goes_to_stream() {
    let d = Dir::new();
    let small = ok(call("list", json!({"path": d.0})));
    assert_eq!(
        small,
        json!({"entries": [], "count": 0, "truncated": false})
    );
    for i in 0..600 {
        fs::write(d.0.join(format!("файл номер {i:04}")), "").unwrap();
    }
    let (events, data, end) = Module::start("list", json!({"path": d.0})).finish();
    assert!(events.is_empty());
    assert_eq!(ok(end), Value::Null);
    let v: Value = serde_json::from_slice(&data).unwrap();
    assert_eq!((&v["count"], &v["truncated"]), (&json!(600), &json!(false)));
    assert_eq!(v["entries"].as_array().unwrap().len(), 600);
    assert_eq!(v["entries"][599]["name"], "файл номер 0599");
    let args = json!({"path": d.0, "after": "файл номер 0597"});
    assert_eq!(ok(call("list", args))["count"], 2);
}

#[test]
fn delete_is_careful() {
    let d = Dir::new();
    let (dir, outside) = (d.0.join("dir"), d.0.join("outside"));
    fs::create_dir(&dir).unwrap();
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("keep"), "x").unwrap();
    fs::write(dir.join("x"), "x").unwrap();
    link_dir(&outside, &dir.join("link"));
    link_dir(&outside, &d.0.join("link2"));
    let s = ok(call("stat", json!({"path": dir.join("link")})));
    assert_eq!(s["type"], "symlink");
    failed(call("delete", json!({"path": dir})), "bad_args");
    assert!(dir.join("x").exists());
    ok(call("delete", json!({"path": dir, "recursive": true})));
    ok(call(
        "delete",
        json!({"path": d.0.join("link2"), "recursive": true}),
    ));
    assert!(!dir.exists() && !d.0.join("link2").exists());
    assert!(outside.join("keep").exists());
}

/// Черта в конце превращала ссылку в каталог за ней.
#[test]
fn trailing_slash_does_not_follow_link() {
    let d = Dir::new();
    let (home, link) = (d.0.join("home"), d.0.join("link"));
    for tail in ["/", "//", "/.", "/./"] {
        fs::create_dir_all(&home).unwrap();
        fs::write(home.join("keep"), "x").unwrap();
        link_dir(&home, &link);
        let path = format!("{}{tail}", link.to_str().unwrap());
        assert_eq!(ok(call("stat", json!({"path": path})))["type"], "symlink");
        ok(call("delete", json!({"path": path, "recursive": true})));
        assert!(home.join("keep").exists(), "{tail}");
        assert!(fs::symlink_metadata(&link).is_err());
    }
}

/// Имя, которое само помещается, а с суффиксом временного файла уже нет.
#[test]
fn long_names_are_written() {
    let d = Dir::new();
    // Отличие только в конце: временные имена не должны совпасть.
    let names = ["я".repeat(125) + "1", "я".repeat(125) + "2"];
    let mut open: Vec<Module> = names
        .iter()
        .map(|n| {
            let (m, resume) = write(&d.0.join(n), b"data");
            assert_eq!(resume["offset"], 0);
            m
        })
        .collect();
    for m in &mut open {
        m.data(b"data");
    }
    for m in open {
        ok(m.eof());
    }
    for n in &names {
        assert_eq!(fs::read(d.0.join(n)).unwrap(), b"data");
    }
    assert_eq!(fs::read_dir(&d.0).unwrap().count(), 2);
}

/// `.part` рядом принадлежит другой программе.
#[test]
fn foreign_part_file_survives() {
    let d = Dir::new();
    let (file, foreign) = (d.0.join("video"), d.0.join("video.part"));
    fs::write(&foreign, "чужое").unwrap();
    let (mut m, resume) = write(&file, b"new");
    assert_eq!(resume["offset"], 0);
    m.data(b"new");
    ok(m.eof());
    assert_eq!(fs::read(&file).unwrap(), b"new");
    assert_eq!(fs::read(&foreign).unwrap(), "чужое".as_bytes());
}

#[cfg(windows)]
#[test]
fn safe_actions_refuse_network() {
    for path in [
        r"\\127.0.0.1\нет\x",
        "//127.0.0.1/нет/x",
        r"\\?\UNC\127.0.0.1\нет\x",
    ] {
        for action in ["list", "stat"] {
            let v = call(action, json!({ "path": path }));
            assert!(v["message"].as_str().unwrap().contains("сетевые"), "{v}");
            failed(v, "bad_args");
        }
    }
}

/// Имя ссылки и имя цели указывают на одно и то же, но это разные файлы.
#[cfg(windows)]
#[test]
fn rename_link_onto_its_target() {
    let d = Dir::new();
    let (target, link) = (d.0.join("target"), d.0.join("link"));
    fs::create_dir(&target).unwrap();
    link_dir(&target, &link);
    failed(
        call("rename", json!({"path": link, "to": target})),
        "bad_args",
    );
    assert!(link.exists());
    assert!(!fs::symlink_metadata(&target).unwrap().is_symlink());
}

#[cfg(unix)]
#[test]
fn access_is_kept_and_part_is_private() {
    use std::os::unix::fs::{chown, MetadataExt, PermissionsExt};
    let d = Dir::new();
    let mode = |p: &Path| fs::metadata(p).unwrap().mode() & 0o7777;
    let set = |p: &Path, m| fs::set_permissions(p, fs::Permissions::from_mode(m)).unwrap();
    let secret = d.0.join("secret");
    fs::write(&secret, "old").unwrap();
    set(&secret, 0o640);
    // Другая из своих групп: сменить её можно и без root.
    let own = fs::metadata(&secret).unwrap().gid();
    let ids = Command::new("id").arg("-G").output().unwrap().stdout;
    let ids = String::from_utf8(ids).unwrap();
    let other = ids.split_whitespace().map(|g| g.parse().unwrap());
    let gid = other.into_iter().find(|&g: &u32| g != own).unwrap_or(own);
    chown(&secret, None, Some(gid)).unwrap();

    let args = json!({"path": secret, "size": 3, "sha256": sha(b"new"), "overwrite": true});
    let mut m = Module::start("write", args);
    m.next();
    assert_eq!(mode(&part(&secret)), 0o600);
    m.data(b"new");
    ok(m.eof());
    assert_eq!(fs::read(&secret).unwrap(), b"new");
    assert_eq!(
        (mode(&secret), fs::metadata(&secret).unwrap().gid()),
        (0o640, gid)
    );

    // Новый файл получает обычные права, как у любого другого.
    let (plain, new) = (d.0.join("plain"), d.0.join("new"));
    fs::write(&plain, "").unwrap();
    let (mut m, _) = write(&new, b"x");
    assert_eq!(mode(&part(&new)), 0o600);
    m.data(b"x");
    ok(m.eof());
    assert_eq!(mode(&new), mode(&plain));
}

/// Испорченный `.homectl-part` удаляется, пока ещё заблокирован: иначе в промежутке его имя
/// заняла бы другая загрузка. Порядок виден по событиям inotify.
#[cfg(target_os = "linux")]
#[test]
fn bad_part_is_removed_under_lock() {
    use std::os::{fd::FromRawFd, unix::ffi::OsStrExt};
    let d = Dir::new();
    let file = d.0.join("f");
    let (mut m, _) = write(&file, b"good");
    let dir = std::ffi::CString::new(d.0.as_os_str().as_bytes()).unwrap();
    // SAFETY: дескриптор проверен и дальше принадлежит `File`, строка жива до конца вызова.
    let mut events = unsafe {
        let fd = libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC);
        assert!(fd >= 0);
        let mask = libc::IN_CLOSE_WRITE | libc::IN_DELETE;
        assert!(libc::inotify_add_watch(fd, dir.as_ptr(), mask) >= 0);
        fs::File::from_raw_fd(fd)
    };
    m.data(b"evil");
    failed(m.eof(), "bad_args");
    let mut buf = [0u8; 4096];
    let n = std::io::Read::read(&mut events, &mut buf).unwrap();
    assert!(n >= 16);
    let first = u32::from_ne_bytes(buf[4..8].try_into().unwrap());
    assert_eq!(first & libc::IN_DELETE, libc::IN_DELETE, "{first:#x}");
}

#[test]
fn odd_targets_are_refused() {
    let d = Dir::new();
    assert_eq!(call("read", json!({"path": d.0}))["t"], "fail");
    failed(call("nope", json!({})), "unknown_action");
    #[cfg(unix)]
    {
        let fifo = d.0.join("fifo");
        assert!(Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success());
        failed(call("read", json!({"path": fifo})), "bad_args");
        // Ссылка на месте `.part` не должна увести запись в другой файл.
        std::os::unix::fs::symlink(d.0.join("victim"), d.0.join("w.homectl-part")).unwrap();
        let args = json!({"path": d.0.join("w"), "size": 0, "sha256": sha(b"")});
        assert_eq!(call("write", args)["t"], "fail");
        assert!(!d.0.join("victim").exists());
    }
}
