//! Агент против поддельного сервера, модуль: examples/testmod.rs.

mod common;

use common::*;
use homectl_proto::{
    msg::{ErrorMsg, ModuleName, Status},
    Control, INITIAL_WINDOW,
};
use serde_json::{json, Value};
use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

const ACTIONS: &[&str] = &[
    "echo", "flood", "tree", "deaf", "crash", "garbage", "stderr", "missing",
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
    p.task(1, "test", "tree", Value::Null, Some(300));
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
        (4, "core", "wol", "unknown_action"),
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
