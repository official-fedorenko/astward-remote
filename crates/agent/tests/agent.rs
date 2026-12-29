//! Агент против поддельного сервера, модуль: examples/testmod.rs.

mod common;

use common::*;
use homectl_proto::{
    msg::{ErrorMsg, ModuleInfo, ModuleName, Status},
    Control, INITIAL_WINDOW,
};
use serde_json::{json, Value};
use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

const ACTIONS: &[&str] = &[
    "echo", "flood", "tree", "deaf", "crash", "garbage", "stderr", "missing", "orphan", "events",
    "busy", "tidy",
];

fn testmod() -> PathBuf {
    built("examples/testmod")
}

fn dir(server: &Server) -> TempDir {
    let dir = TempDir::new();
    dir.config(json!({"endpoints": [server.endpoint(0)], "allow_unsigned_modules": true}));
    dir.install("test", &testmod(), ACTIONS);
    dir
}

fn setup() -> (Server, TempDir, TestAgent, Peer) {
    let server = Server::new();
    let dir = dir(&server);
    let agent = TestAgent::start(&dir);
    let (peer, _) = server.welcome();
    (server, dir, agent, peer)
}

fn body(n: usize) -> Vec<u8> {
    (0..n).map(|i| (i / 7) as u8).collect()
}

fn pids(peer: &mut Peer) -> Vec<u32> {
    let (name, v) = peer.event();
    assert_eq!(name, "pids");
    serde_json::from_value(v).unwrap()
}

#[test]
fn output_larger_than_window() {
    let (_s, _d, _a, mut p) = setup();
    let n = 1_000_003;
    p.task(1, "test", "flood", json!({"bytes": n}), Some(60_000));
    // Без credit приходит ровно окно, и чужая задача при этом работает.
    let mut got = Vec::new();
    while got.len() < INITIAL_WINDOW as usize {
        let Msg::Data(1, 1, b) = p.recv() else {
            panic!()
        };
        got.extend(b);
    }
    assert_eq!(got.len(), INITIAL_WINDOW as usize);
    p.assert_silent(Duration::from_millis(200));
    p.task(2, "test", "flood", json!({"bytes": 10}), Some(60_000));
    assert_eq!(p.finish(2).streams[&1], body(10));

    p.credit(1, 1, INITIAL_WINDOW);
    let f = p.finish(1);
    got.extend(&f.streams[&1]);
    assert!(got == body(n));
    assert_eq!(f.eofs, [1]);
    assert_eq!(f.done().status, Status::Ok);
    assert_eq!(f.done().result, json!({"sent": n}));
}

#[test]
fn input_larger_than_window_both_ways() {
    let (_s, _d, _a, mut p) = setup();
    p.task(1, "test", "echo", Value::Null, Some(60_000));
    let all = body(900_000);
    let (mut window, mut sent, mut got) = (INITIAL_WINDOW as usize, 0, Vec::new());
    // Встречные потоки: вход идёт, пока есть окно, вывод кредитуется.
    while got.len() < all.len() {
        while sent < all.len() && window > 0 {
            let n = window.min(32 * 1024).min(all.len() - sent);
            p.data(1, &all[sent..sent + n]);
            sent += n;
            window -= n;
        }
        match p.recv() {
            Msg::Data(1, 1, b) => {
                p.credit(1, 1, b.len() as u64);
                got.extend(b);
            }
            Msg::Control(Control::Credit(c)) => window += c.bytes as usize,
            m => panic!("{m:?}"),
        }
    }
    assert!(got == all);
    p.eof(1);
    assert_eq!(p.finish(1).done().exit_code, Some(0));
}

#[test]
fn deaf_module_gets_no_credit_and_is_cancelled() {
    let (_s, _d, _a, mut p) = setup();
    p.task(1, "test", "deaf", Value::Null, Some(60_000));
    for _ in 0..8 {
        p.data(1, &[0; 32 * 1024]);
    }
    p.cancel(1);
    let f = p.finish(1);
    assert_eq!(f.done().status, Status::Cancelled);
    assert!(f.credit < INITIAL_WINDOW);
}

#[test]
fn cancel_kills_the_whole_tree() {
    let (_s, _d, _a, mut p) = setup();
    p.task(1, "test", "tree", Value::Null, Some(60_000));
    let pids = pids(&mut p);
    assert!(pids.iter().all(|&p| alive(p)));
    let t = Instant::now();
    p.cancel(1);
    let f = p.finish(1);
    assert_eq!(f.done().status, Status::Cancelled);
    let took = t.elapsed();
    assert!(took >= Duration::from_millis(1900) && took < Duration::from_secs(4));
    pids.into_iter().for_each(assert_dies);
}

#[test]
fn cancel_does_not_wait_for_credit() {
    let (_s, _d, _a, mut p) = setup();
    p.task(
        1,
        "test",
        "flood",
        json!({"bytes": 1_000_000}),
        Some(60_000),
    );
    let mut got = 0;
    while got < INITIAL_WINDOW as usize {
        let Msg::Data(_, _, b) = p.recv() else {
            panic!()
        };
        got += b.len();
    }
    p.cancel(1);
    // Больше ни байта: сразу done.
    let f = p.finish(1);
    assert!(f.streams.is_empty());
    assert_eq!(f.done().status, Status::Cancelled);
}

#[test]
fn module_that_hears_cancel_stops_at_once() {
    let (_s, _d, _a, mut p) = setup();
    p.task(1, "test", "echo", Value::Null, None);
    // Запуск нового файла на Windows бывает долгим; отсчёт от живого модуля.
    p.data(1, b"x");
    assert_eq!(p.recv(), Msg::Data(1, 1, b"x".to_vec()));
    let t = Instant::now();
    p.cancel(1);
    let f = p.finish(1);
    assert_eq!(
        (f.done().status, f.done().exit_code),
        (Status::Cancelled, Some(9))
    );
    assert!(t.elapsed() < Duration::from_secs(2));
}

#[test]
fn timeout_is_enforced_by_agent() {
    let (_s, _d, _a, mut p) = setup();
    // В срок входит запуск трёх программ, а под нагрузкой Windows делает это секундами.
    p.task(1, "test", "tree", Value::Null, Some(5000));
    let pids = pids(&mut p);
    assert_eq!(p.finish(1).done().status, Status::Timeout);
    pids.into_iter().for_each(assert_dies);
}

#[test]
fn broken_modules_are_reported() {
    let (_s, _d, _a, mut p) = setup();
    for (id, action) in [(1, "crash"), (2, "garbage")] {
        p.task(id, "test", action, Value::Null, Some(60_000));
        let f = p.finish(id);
        assert_eq!(
            (f.done().status, f.error()),
            (Status::Error, "module_crashed")
        );
    }
    // Мегабайт stderr модуль не останавливает.
    p.task(3, "test", "stderr", Value::Null, Some(60_000));
    assert_eq!(p.finish(3).done().status, Status::Ok);
    // Манифест обещает действие, модуль его не знает.
    p.task(4, "test", "missing", Value::Null, Some(60_000));
    assert_eq!(p.finish(4).error(), "unknown_action");
}

#[test]
fn refused_tasks() {
    let server = Server::new();
    let dir = TempDir::new();
    dir.config(json!({"endpoints": [server.endpoint(0)], "disabled_modules": ["off"]}));
    dir.install("test", &testmod(), ACTIONS);
    dir.install("off", &testmod(), ACTIONS);
    dir.install("broken", &testmod(), ACTIONS);
    let exe = format!("broken{}", std::env::consts::EXE_SUFFIX);
    std::fs::write(dir.0.join("modules/broken").join(exe), "x").unwrap();
    let _agent = TestAgent::start(&dir);
    let (mut p, hello) = server.welcome();
    let seen: Vec<_> = hello
        .modules
        .iter()
        .map(|m| (m.name.as_str(), m.signed, m.disabled))
        .collect();
    assert_eq!(seen, [("off", false, true), ("test", false, false)]);
    for (id, module, action, code) in [
        (1, "test", "echo", "denied_by_local_policy"),
        (2, "off", "echo", "denied_by_local_policy"),
        (3, "none", "x", "unknown_module"),
        (4, "core", "zzz", "unknown_action"),
    ] {
        p.start(id, module, action, Value::Null, Some(1000));
        assert_eq!(p.finish(id).error(), code);
    }
}

#[test]
fn binary_is_checked_before_every_start() {
    let (_s, dir, _a, mut p) = setup();
    let exe = format!("test{}", std::env::consts::EXE_SUFFIX);
    let exe = dir.0.join("modules/test").join(exe);
    let mut bytes = std::fs::read(&exe).unwrap();
    *bytes.last_mut().unwrap() ^= 1;
    std::fs::write(&exe, bytes).unwrap();
    p.task(1, "test", "echo", Value::Null, Some(60_000));
    assert_eq!(p.finish(1).error(), "internal");
}

#[test]
fn lost_connection_stops_tasks_and_reconnects() {
    let (s, _d, _a, mut p) = setup();
    p.task(1, "test", "tree", Value::Null, Some(60_000));
    let pids = pids(&mut p);
    p.drop_connection();
    pids.into_iter().for_each(assert_dies);
    let (mut p, _) = s.welcome();
    p.task(2, "test", "flood", json!({"bytes": 5}), Some(60_000));
    assert_eq!(p.finish(2).streams[&1], body(5));
}

/// Ждёт, пока модуль `tidy` начнёт работу.
fn start_tidy(p: &mut Peer, file: &std::path::Path, noise: &str) {
    let args = json!({"path": file, "noise": noise});
    p.task(1, "test", "tidy", args, Some(60_000));
    assert_eq!(p.event().0, "ready");
    if !noise.is_empty() {
        // Окно кончается, и модуль стоит на записи.
        std::thread::sleep(Duration::from_millis(300));
    }
}

#[test]
fn lost_connection_lets_the_module_tidy_up() {
    for noise in ["", "x"] {
        let (s, dir, _a, mut p) = setup();
        let file = dir.0.join("tidy");
        start_tidy(&mut p, &file, noise);
        p.drop_connection();
        let until = Instant::now() + Duration::from_secs(5);
        while !file.exists() {
            assert!(Instant::now() < until, "модуль убит без отмены");
            std::thread::sleep(Duration::from_millis(10));
        }
        s.welcome();
    }
}

#[test]
fn reconnect_does_not_wait_for_the_module() {
    // Модуль отмену не слышит и живёт весь отпущенный срок. Под нагрузкой сервер может
    // не успеть его застать, поэтому попыток несколько.
    let seen = (0..5).any(|_| {
        let (s, _d, _a, mut p) = setup();
        p.task(1, "test", "tree", Value::Null, Some(60_000));
        let pids = pids(&mut p);
        p.drop_connection();
        let (_p, _) = s.welcome();
        let is_alive = alive(pids[0]);
        pids.into_iter().for_each(assert_dies);
        is_alive
    });
    assert!(seen, "новое соединение ждало старую задачу");
}

#[test]
fn stopped_agent_leaves_nothing_behind() {
    let (_s, dir, agent, mut p) = setup();
    let file = dir.0.join("tidy");
    start_tidy(&mut p, &file, "");
    p.task(2, "test", "tree", Value::Null, Some(60_000));
    let pids = pids(&mut p);
    let since = Instant::now();
    drop(agent);
    // Агент уже вышел: всё, что будет после, на его совести.
    assert!(file.exists(), "модулю не дали прибрать");
    assert!(since.elapsed() < Duration::from_secs(3));
    pids.into_iter().for_each(assert_dies);
}

/// Процесс, вышедший из задания, держит файл модуля. Агент его не трогает, но дожидается.
/// С идущей задачей ответ другой: `busy_module_is_replaced_or_refused`.
#[cfg(windows)]
#[test]
fn module_removal_waits_for_a_leftover_process() {
    let (_s, dir, _a, mut p) = setup();
    p.task(1, "test", "orphan", Value::Null, None);
    let pid = pids(&mut p)[0];
    p.finish(1);
    let args = json!({"name": "test"});
    p.task(2, "core", "module_remove", args, Some(60_000));
    // Дольше, чем ждут идущую задачу.
    std::thread::sleep(Duration::from_secs(5));
    assert!(alive(pid), "агент завершил процесс модуля");
    kill(pid);
    assert!(versions(&mut p).is_empty());
    assert_eq!(p.finish(2).done().status, Status::Ok);
    assert!(!dir.0.join("modules").join("test").exists());
}

#[test]
fn registration_token_lives_until_welcome() {
    let server = Server::new();
    let dir = TempDir::new();
    let data = homectl_agent::state::Data::open(dir.0.clone()).unwrap();
    assert!(data.register(&server.connect_string("tok")).unwrap());
    let _agent = TestAgent::start(&dir);
    // Обрыв до welcome: токен ещё нужен.
    let (peer, hello) = server.accept();
    assert_eq!(hello.enroll_token.as_deref(), Some("tok"));
    let key = peer.key;
    peer.drop_connection();
    let (peer, hello) = server.welcome();
    assert_eq!(
        (hello.enroll_token.as_deref(), peer.key),
        (Some("tok"), key)
    );
    peer.drop_connection();
    let (_peer, hello) = server.welcome();
    assert_eq!(hello.enroll_token, None);
    let text = std::fs::read_to_string(dir.0.join("config.json")).unwrap();
    assert!(!text.contains("tok\""));
}

#[test]
fn rejected_agent_waits() {
    let server = Server::new();
    let dir = dir(&server);
    let _agent = TestAgent::start(&dir);
    let (mut p, _) = server.accept();
    p.reject("unknown_device", 0);
    assert_eq!(p.try_recv(), None);
    let data = homectl_agent::state::Data::open(dir.0.clone()).unwrap();
    let until = Instant::now() + Duration::from_secs(5);
    while data.status().is_none_or(|s| s.state != "rejected") {
        assert!(Instant::now() < until);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(data.status().unwrap().detail.contains("unknown_device"));
}

#[test]
fn addresses_are_tried_by_priority() {
    let (first, second) = (Server::new(), Server::new());
    let dir = TempDir::new();
    // Первый по приоритету адрес не отвечает: его порт сразу закрыт.
    let mut dead = first.endpoint(1);
    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    dead["u"] = json!(format!("ws://{}/agent", closed.local_addr().unwrap()));
    drop(closed);
    dir.config(json!({"endpoints": [second.endpoint(3), first.endpoint(2), dead]}));
    let _agent = TestAgent::start(&dir);
    let (peer, _) = first.welcome();
    drop(first);
    peer.drop_connection();
    second.welcome();
}

#[test]
fn protocol_errors() {
    let (s, _d, _a, mut p) = setup();
    let unknown = r#"{"t":"future"}"#.as_bytes();
    p.frame(&homectl_proto::Frame::Control(unknown).encode().unwrap());
    let error = |code: &str, reference: &str| {
        Msg::Control(Control::Error(ErrorMsg {
            code: code.into(),
            reference: reference.into(),
        }))
    };
    assert_eq!(p.recv(), error("unknown_type", "future"));
    // Данные и отмена неизвестной задачи игнорируются без credit.
    p.data(77, b"x");
    p.cancel(77);
    p.send(Control::ModuleDescribe(ModuleName { name: "zz".into() }));
    assert_eq!(p.recv(), error("unknown_module", "zz"));
    p.send(Control::ModuleDescribe(ModuleName {
        name: "test".into(),
    }));
    let Msg::Control(Control::ModuleManifest(m)) = p.recv() else {
        panic!()
    };
    assert!(m.manifest.contains("\"echo\"") && m.signature.is_none());
    // Известный тип с мусором рвёт соединение.
    let bad = br#"{"t":"task","id":"x"}"#;
    p.frame(&homectl_proto::Frame::Control(bad).encode().unwrap());
    while p.try_recv().is_some() {}
    s.welcome();
}

fn install(p: &mut Peer, id: u64, manifest: &str) {
    let args = json!({"manifest": manifest, "signature": null});
    p.task(id, "core", "module_install", args, Some(60_000));
}

/// `modules` приходит до `done`; лишние `credit` за хвост файла пропускаются.
fn modules(p: &mut Peer) -> Vec<ModuleInfo> {
    loop {
        match p.recv() {
            Msg::Control(Control::Credit(_)) => {}
            Msg::Control(Control::Modules(m)) => return m.modules,
            m => panic!("{m:?}"),
        }
    }
}

fn versions(p: &mut Peer) -> Vec<(String, String)> {
    modules(p)
        .into_iter()
        .map(|m| (m.name, m.version))
        .collect()
}

fn pair(name: &str, version: &str) -> (String, String) {
    (name.into(), version.into())
}

#[test]
fn modules_are_installed_replaced_and_removed_without_restart() {
    let (_s, dir, _a, mut p) = setup();
    let bytes = std::fs::read(testmod()).unwrap();
    assert!(bytes.len() > 2 * INITIAL_WINDOW as usize);

    install(
        &mut p,
        1,
        &common::manifest("extra", "1.0.0", &bytes, ACTIONS),
    );
    p.serve(&bytes);
    let both = [pair("extra", "1.0.0"), pair("test", "0.1.0")];
    assert_eq!(versions(&mut p), both);
    assert_eq!(p.finish(1).done().result["changed"], true);
    p.task(2, "extra", "flood", json!({"bytes": 5}), Some(60_000));
    assert_eq!(p.finish(2).streams[&1], body(5));

    // Та же версия второй раз не скачивается, старая не ставится.
    install(
        &mut p,
        3,
        &common::manifest("extra", "1.0.0", &bytes, ACTIONS),
    );
    assert_eq!(p.finish(3).done().result["changed"], false);
    install(
        &mut p,
        4,
        &common::manifest("extra", "0.9.0", &bytes, ACTIONS),
    );
    assert_eq!(p.finish(4).error(), "bad_args");

    // Другой бинарник: к концу файла просто дописан байт.
    let mut newer = bytes.clone();
    newer.push(0);
    let text = common::manifest("extra", "1.1.0", &newer, ACTIONS);
    install(&mut p, 5, &text);
    p.serve(&newer);
    assert_eq!(versions(&mut p)[0], pair("extra", "1.1.0"));
    assert_eq!(p.finish(5).done().status, Status::Ok);
    p.send(Control::ModuleDescribe(ModuleName {
        name: "extra".into(),
    }));
    let Msg::Control(Control::ModuleManifest(m)) = p.recv() else {
        panic!()
    };
    assert_eq!(m.manifest, text);
    p.task(6, "extra", "flood", json!({"bytes": 5}), Some(60_000));
    p.finish(6);

    p.task(
        7,
        "core",
        "module_remove",
        json!({"name": "extra"}),
        Some(60_000),
    );
    assert_eq!(versions(&mut p), [pair("test", "0.1.0")]);
    assert_eq!(p.finish(7).done().status, Status::Ok);
    p.start(8, "extra", "flood", json!({"bytes": 5}), Some(60_000));
    assert_eq!(p.finish(8).error(), "unknown_module");
    for (id, name) in [(9, "extra"), (10, "../x")] {
        p.task(
            id,
            "core",
            "module_remove",
            json!({"name": name}),
            Some(60_000),
        );
        assert_eq!(p.finish(id).done().status, Status::Error);
    }
    assert_eq!(entries(&dir), ["test"]);

    // Удаление не открывает дорогу старой версии, пока запрет не снят на самой машине.
    let old = common::manifest("extra", "1.0.0", &bytes, ACTIONS);
    install(&mut p, 11, &old);
    assert_eq!(p.finish(11).error(), "bad_args");
    std::fs::write(dir.0.join("versions.json"), "мусор").unwrap();
    install(&mut p, 12, &old);
    assert_eq!(p.finish(12).error(), "internal");
    std::fs::write(dir.0.join("versions.json"), "{}").unwrap();
    install(&mut p, 13, &old);
    p.serve(&bytes);
    assert_eq!(versions(&mut p)[0], pair("extra", "1.0.0"));
    assert_eq!(p.finish(13).done().status, Status::Ok);
}

fn entries(dir: &TempDir) -> Vec<String> {
    let list = std::fs::read_dir(dir.0.join("modules")).unwrap();
    let mut names: Vec<_> = list
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

#[test]
fn failed_install_changes_nothing() {
    let (s, dir, _a, mut p) = setup();
    let bytes = std::fs::read(testmod()).unwrap();
    let text = common::manifest("test", "2.0.0", &bytes, ACTIONS);
    let sent = |p: &mut Peer, id: u64| {
        let f = p.finish(id);
        assert_eq!((f.done().status, f.error()), (Status::Error, "internal"));
    };
    // Файла на сервере нет.
    install(&mut p, 1, &text);
    let id = p.update_get().id;
    p.update_end(id);
    sent(&mut p, 1);
    // Обрезан, подменён, длиннее обещанного.
    let mut other = bytes.clone();
    other[0] ^= 1;
    let small = common::manifest("test", "2.0.0", b"1234", ACTIONS);
    for (id, manifest, part) in [
        (2, &small, &b"123"[..]),
        (3, &small, b"4321"),
        (4, &small, b"12345"),
    ] {
        install(&mut p, id, manifest);
        let get = p.update_get().id;
        p.file(get, part);
        p.update_end(get);
        sent(&mut p, id);
    }
    // Отмена посередине.
    install(&mut p, 5, &text);
    let get = p.update_get().id;
    p.file(get, &bytes[..1000]);
    p.cancel(5);
    assert_eq!(p.finish(5).done().status, Status::Cancelled);
    // Обрыв посередине.
    install(&mut p, 6, &text);
    let get = p.update_get().id;
    p.file(get, &bytes[..1000]);
    p.drop_connection();
    let (mut p, hello) = s.welcome();
    assert_eq!(hello.modules[0].version, "0.1.0");
    p.task(7, "test", "flood", json!({"bytes": 5}), Some(60_000));
    assert_eq!(p.finish(7).streams[&1], body(5));
    let until = Instant::now() + Duration::from_secs(5);
    while entries(&dir) != ["test"] {
        assert!(Instant::now() < until, "{:?}", entries(&dir));
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn busy_module_is_replaced_or_refused() {
    let (_s, _d, _a, mut p) = setup();
    p.task(1, "test", "echo", Value::Null, Some(60_000));
    p.data(1, b"x");
    assert_eq!(p.recv(), Msg::Data(1, 1, b"x".to_vec()));
    p.task(
        2,
        "core",
        "module_remove",
        json!({"name": "test"}),
        Some(60_000),
    );
    if cfg!(windows) {
        // Windows не даёт переименовать каталог работающей программы.
        assert_eq!(p.finish(2).error(), "module_busy");
    } else {
        assert!(versions(&mut p).is_empty());
        assert_eq!(p.finish(2).done().status, Status::Ok);
    }
    p.data(1, b"y");
    assert_eq!(p.recv(), Msg::Data(1, 1, b"y".to_vec()));
}

#[test]
fn install_obeys_local_policy() {
    let server = Server::new();
    let dir = TempDir::new();
    dir.config(json!({"endpoints": [server.endpoint(0)], "disabled_modules": ["off", "core.wol"]}));
    let _agent = TestAgent::start(&dir);
    let (mut p, _) = server.welcome();
    for (id, name) in [(1, "off"), (2, "extra")] {
        install(&mut p, id, &common::manifest(name, "1.0.0", b"x", ACTIONS));
        assert_eq!(p.finish(id).error(), "denied_by_local_policy");
    }
    p.start(
        3,
        "core",
        "wol",
        json!({"mac": "02:00:00:00:00:01"}),
        Some(1000),
    );
    assert_eq!(p.finish(3).error(), "denied_by_local_policy");
}

#[test]
fn interrupted_replace_is_rolled_back_at_start() {
    let server = Server::new();
    let dir = dir(&server);
    let modules = dir.0.join("modules");
    std::fs::rename(modules.join("test"), modules.join(".old-test")).unwrap();
    std::fs::create_dir(modules.join(".new-test")).unwrap();
    let _agent = TestAgent::start(&dir);
    let (_p, hello) = server.welcome();
    assert_eq!(hello.modules.len(), 1);
    assert_eq!(entries(&dir), ["test"]);
}

#[test]
fn wol_checks_arguments() {
    let (_s, _d, _a, mut p) = setup();
    let mac = "02:00:00:00:00:01";
    for (id, args) in [
        (1, json!({"mac": "xx"})),
        (2, json!({"mac": mac, "broadcast": "8.8.8.8"})),
        (3, json!({"mac": mac, "broadcast": 5})),
    ] {
        p.task(id, "core", "wol", args, Some(60_000));
        assert_eq!(p.finish(id).error(), "bad_args");
    }
}

#[test]
fn silent_interactive_task_is_closed() {
    let server = Server::new();
    let dir = dir(&server);
    let _agent = TestAgent::with(&dir, |a| a.idle_limit = Duration::from_secs(5));
    let (mut p, _) = server.welcome();
    p.task(1, "test", "echo", Value::Null, None);
    let start = Instant::now();
    // Ввод отодвигает срок. В него входит и запуск модуля, поэтому он не короткий.
    for _ in 0..4 {
        p.data(1, b"x");
        assert_eq!(p.recv(), Msg::Data(1, 1, b"x".to_vec()));
        std::thread::sleep(Duration::from_millis(1500));
    }
    assert_eq!(p.finish(1).done().status, Status::Timeout);
    assert!(start.elapsed() > Duration::from_secs(9));
}

#[test]
fn crash_is_reported_while_a_descendant_holds_stdout() {
    let (_s, _d, _a, mut p) = setup();
    let start = Instant::now();
    p.task(1, "test", "orphan", Value::Null, None);
    let pid = pids(&mut p)[0];
    let f = p.finish(1);
    assert!(start.elapsed() < Duration::from_secs(10));
    assert_eq!(f.error(), "module_crashed");
    assert!(alive(pid));
    kill(pid);
}

#[test]
fn oversized_module_event_is_dropped() {
    let (_s, _d, _a, mut p) = setup();
    p.task(1, "test", "events", Value::Null, Some(60_000));
    assert_eq!(p.finish(1).events, [("small".into(), json!(1))]);
}

#[test]
fn busy_module_hears_cancel_behind_unread_input() {
    let (_s, _d, _a, mut p) = setup();
    p.task(1, "test", "busy", Value::Null, Some(60_000));
    // Под нагрузкой запуск длится дольше, чем даётся после отмены.
    assert_eq!(p.event().0, "ready");
    for i in 0..100 {
        p.data(1, &[i; 100]);
        p.send(Control::Event(homectl_proto::msg::Event {
            id: 1,
            name: "x".into(),
            data: json!(i),
        }));
    }
    for _ in 0..1000 {
        p.eof(1);
    }
    std::thread::sleep(Duration::from_millis(300));
    p.cancel(1);
    let f = p.finish(1);
    assert_eq!(f.events, [("cleaned".into(), json!(1))]);
    assert_eq!(f.done().status, Status::Cancelled);
}

/// Владелец правит конфиг, пока агент ждёт сервера.
#[test]
fn welcome_keeps_manual_config_changes() {
    let server = Server::new();
    let dir = dir(&server);
    let path = dir.0.join("config.json");
    let read = || -> Value { serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap() };
    let mut c = read();
    c["enroll_token"] = json!("tok");
    dir.config(c.clone());
    let _agent = TestAgent::start(&dir);
    let (mut p, hello) = server.accept();
    assert_eq!(hello.enroll_token.as_deref(), Some("tok"));
    c["disabled_modules"] = json!(["exec"]);
    dir.config(c);
    p.send(Control::Welcome(homectl_proto::msg::Welcome {
        proto: 1,
        server_time: 0,
    }));
    p.task(1, "test", "flood", json!({"bytes": 1}), Some(60_000));
    p.finish(1);
    let c = read();
    assert_eq!(c["disabled_modules"], json!(["exec"]));
    assert_eq!(c.get("enroll_token"), None);
}

fn reconfigure(p: &mut Peer, id: u64, to: Value) {
    p.task(
        id,
        "core",
        "reconfigure",
        json!({"endpoints": to}),
        Some(60_000),
    );
}

#[test]
fn new_addresses_are_kept_after_welcome() {
    let (_s, dir, _a, mut p) = setup();
    for (id, bad) in [
        (1, json!([])),
        (2, json!([{"url": "http://x", "key": "x"}])),
    ] {
        reconfigure(&mut p, id, bad);
        assert_eq!(p.finish(id).error(), "bad_args");
    }
    let other = Server::new();
    reconfigure(&mut p, 3, json!([other.endpoint(0)]));
    assert_eq!(p.finish(3).done().status, Status::Ok);
    let (mut p, _) = other.welcome();
    p.task(4, "test", "flood", json!({"bytes": 1}), Some(60_000));
    p.finish(4);
    let c: Value =
        serde_json::from_slice(&std::fs::read(dir.0.join("config.json")).unwrap()).unwrap();
    assert_eq!(c["endpoints"][0]["url"], json!(other.url()));
    assert_eq!(c.get("previous_endpoints"), None);
}

/// Вторая смена до разрыва по первой: проверенный адрес не теряется.
#[test]
fn two_changes_in_a_row_keep_the_working_address() {
    let server = Server::new();
    let dir = dir(&server);
    let _a = TestAgent::with(&dir, |a| a.trial_limit = Duration::from_secs(3));
    let (mut p, _) = server.welcome();
    let (first, second) = (Server::new(), Server::new());
    for (id, to) in [(1, &first), (2, &second)] {
        let args = json!({"endpoints": [to.endpoint(0)]});
        p.start(id, "core", "reconfigure", args, Some(60_000));
        // Ответ на первую ждать нельзя, а порядок записи важен.
        let config = || std::fs::read_to_string(dir.0.join("config.json")).unwrap_or_default();
        while !config().contains(&to.url()) {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    let c = std::fs::read_to_string(dir.0.join("config.json")).unwrap();
    let c: Value = serde_json::from_str(&c).unwrap();
    assert_eq!(c["endpoints"][0]["url"], json!(second.url()));
    assert_eq!(c["previous_endpoints"][0]["url"], json!(server.url()));
    // Ни один из новых не ответил: снова прежний.
    server.welcome();
    let c = std::fs::read_to_string(dir.0.join("config.json")).unwrap();
    assert!(
        c.contains(&server.url()) && !c.contains(&second.url()),
        "{c}"
    );
}

#[cfg(unix)]
#[test]
fn key_readable_by_others_is_refused_and_config_is_hidden() {
    use homectl_agent::state::Data;
    use std::{fs, os::unix::fs::PermissionsExt};
    let dir = TempDir::new();
    dir.config(json!({}));
    let mode = |name: &str, mode| {
        fs::set_permissions(dir.0.join(name), fs::Permissions::from_mode(mode)).unwrap()
    };
    mode("config.json", 0o644);
    Data::open(dir.0.clone()).unwrap().key().unwrap();
    let m = fs::metadata(dir.0.join("config.json")).unwrap();
    assert_eq!(m.permissions().mode() & 0o777, 0o600);
    mode("agent.key", 0o644);
    let e = Data::open(dir.0.clone()).err().unwrap().to_string();
    assert!(e.contains("agent.key") && e.contains("644"), "{e}");
}

/// Срок испытания пережил перезапуск агента, а отказ нового сервера не усыпляет на час.
#[test]
fn old_addresses_return_without_welcome() {
    let (server, dir, agent, mut p) = setup();
    let other = Server::new();
    reconfigure(&mut p, 1, json!([other.endpoint(0)]));
    assert_eq!(p.finish(1).done().status, Status::Ok);
    drop(other.accept());
    drop(agent);
    let _agent = TestAgent::with(&dir, |a| a.trial_limit = Duration::from_secs(2));
    let start = Instant::now();
    other.accept().0.reject("unknown_device", 3600);
    server.welcome();
    assert!(start.elapsed() > Duration::from_millis(1500));
    let c = std::fs::read_to_string(dir.0.join("config.json")).unwrap();
    assert!(
        c.contains(&server.url()) && !c.contains(&other.url()),
        "{c}"
    );
}

#[test]
fn agent_started_by_hand_is_not_uninstalled() {
    let (_s, dir, _a, mut p) = setup();
    p.task(1, "core", "uninstall", Value::Null, Some(60_000));
    assert_eq!(p.finish(1).error(), "internal");
    assert!(dir.0.join("config.json").exists());
}

#[test]
fn parallel_installs_keep_each_other() {
    let (_s, _d, _a, mut p) = setup();
    let bytes = [b"xa".as_slice(), b"xb"];
    for round in 0..40u64 {
        let version = format!("1.0.{round}");
        for (i, name) in ["xa", "xb"].into_iter().enumerate() {
            let text = common::manifest(name, &version, bytes[i], ACTIONS);
            let args = json!({"manifest": text, "signature": null});
            let id = round * 2 + i as u64 + 1;
            p.start(id, "core", "module_install", args, Some(60_000));
        }
        let (mut done, mut last) = (0, Vec::new());
        while done < 2 {
            match p.recv() {
                Msg::Control(Control::UpdateGet(g)) => {
                    let ours = |b: &&&[u8]| homectl_manifest::sha256_hex(b) == g.sha256;
                    p.file(g.id, bytes.iter().find(ours).unwrap());
                    p.update_end(g.id);
                }
                Msg::Control(Control::Modules(m)) => last = m.modules,
                Msg::Control(Control::Done(d)) => {
                    assert_eq!(d.status, Status::Ok, "{d:?}");
                    done += 1;
                }
                Msg::Control(Control::Accepted(_)) => {}
                m => panic!("{m:?}"),
            }
        }
        let got: Vec<_> = last.iter().map(|m| (&*m.name, &*m.version)).collect();
        assert_eq!(got, [("test", "0.1.0"), ("xa", &version), ("xb", &version)]);
    }
}
