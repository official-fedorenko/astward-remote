//! Агент внутри приложения: встроенный модуль, отказы и смена сети.

mod common;

use common::*;
use homectl_agent::{
    embed::{Builtin, Embedded, Host},
    runner::{Agent, Nudge, Stopper},
    state::Data,
};
use homectl_module_sdk::{Done, Inputs, Out, Task};
use homectl_proto::{
    msg::{ModuleName, RunAsWire},
    Control,
};
use serde_json::{json, Value};
use std::{
    sync::{mpsc::channel, Arc, Mutex},
    thread::JoinHandle,
    time::{Duration, Instant},
};

struct Phone {
    stopper: Stopper,
    nudge: Nudge,
    states: Arc<Mutex<Vec<String>>>,
    thread: Option<JoinHandle<()>>,
}

impl Phone {
    fn start(dir: &TempDir, tune: impl FnOnce(&mut Agent)) -> Self {
        let text = manifest("phone", "0.1.0", b"lib", &["status"]);
        let run = |t: Task, _: Inputs, _: &Out| Ok(Done::result(json!({"echo": t.args})));
        let module = Builtin::new("phone", &text, None, Arc::new(run)).unwrap();
        let host = Host {
            hostname: "Телефон".into(),
            os: "android".into(),
            version: "9.8.7".into(),
            meta: [("android".to_owned(), "15".to_owned())].into(),
        };
        let stopper = Stopper::new().unwrap();
        let app = Embedded {
            host,
            modules: vec![module],
        };
        let data = Data::open(dir.0.clone()).unwrap();
        let mut agent = Agent::embedded(data, stopper.clone(), app).unwrap();
        agent.backoff_min = Duration::from_millis(20);
        let states = Arc::<Mutex<Vec<String>>>::default();
        let to = states.clone();
        agent.on_status = Some(Box::new(move |s| to.lock().unwrap().push(s.state.clone())));
        tune(&mut agent);
        let nudge = agent.nudge();
        let thread = Some(std::thread::spawn(move || {
            agent.run();
        }));
        Self {
            stopper,
            nudge,
            states,
            thread,
        }
    }
}

impl Drop for Phone {
    fn drop(&mut self) {
        self.stopper.stop();
        let _ = self.thread.take().unwrap().join();
    }
}

fn dir(server: &Server, disabled: &[&str]) -> TempDir {
    let dir = TempDir::new();
    dir.config(json!({"endpoints": [server.endpoint(0)], "disabled_modules": disabled}));
    dir
}

#[test]
fn app_describes_itself_and_runs_its_module() {
    let server = Server::new();
    let dir = dir(&server, &[]);
    let phone = Phone::start(&dir, |_| {});
    let (mut p, hello) = server.welcome();
    assert_eq!(
        (hello.hostname.as_str(), hello.os.as_str()),
        ("Телефон", "android")
    );
    assert_eq!(
        (hello.agent_version.as_str(), hello.net.len()),
        ("9.8.7", 0)
    );
    assert_eq!(hello.meta["android"], "15");
    assert!(hello.meta["uptime_s"].parse::<u64>().unwrap() > 0);
    assert!(!hello.meta.contains_key("install_path"));
    let m = &hello.modules[0];
    assert_eq!(
        (hello.modules.len(), m.name.as_str(), m.signed),
        (1, "phone", false)
    );
    p.send(Control::ModuleDescribe(ModuleName {
        name: "phone".into(),
    }));
    match p.recv() {
        Msg::Control(Control::ModuleManifest(m)) => assert!(m.manifest.contains("status")),
        m => panic!("{m:?}"),
    }

    p.task(1, "phone", "status", json!({"a": 1}), Some(60_000));
    let f = p.finish(1);
    assert_eq!(f.done().result, json!({"echo": {"a": 1}}));
    p.start(2, "phone", "other", Value::Null, Some(60_000));
    assert_eq!(p.finish(2).error(), "unknown_action");
    p.start_as(
        RunAsWire::System,
        3,
        "phone",
        "status",
        json!({}),
        Some(60_000),
    );
    if !hello.privileged {
        assert_eq!(p.finish(3).error(), "no_privilege");
    } else {
        p.finish(3);
    }
    for (id, action) in [
        (4, "module_install"),
        (5, "module_remove"),
        (6, "uninstall"),
    ] {
        p.task(id, "core", action, json!({"name": "phone"}), Some(60_000));
        assert_eq!(p.finish(id).error(), "denied_by_local_policy", "{action}");
    }
    assert!(phone.states.lock().unwrap().ends_with(&["online".into()]));
}

#[test]
fn local_ban_covers_the_builtin_module() {
    let server = Server::new();
    let dir = dir(&server, &["phone"]);
    let _phone = Phone::start(&dir, |_| {});
    let (mut p, hello) = server.welcome();
    assert!(hello.modules[0].disabled);
    p.start(1, "phone", "status", json!({}), Some(60_000));
    assert_eq!(p.finish(1).error(), "denied_by_local_policy");
}

#[test]
fn network_change_cuts_the_pause() {
    let server = Server::new();
    let dir = dir(&server, &[]);
    // Паузу здесь закончит только смена сети: она случайная, но почти всегда дольше минуты.
    let phone = Phone::start(&dir, |a| a.backoff_min = Duration::from_secs(100_000));
    let (p, _) = server.accept();
    p.drop_connection();
    std::thread::sleep(Duration::from_millis(300));
    server.assert_nobody();
    phone.nudge.network_changed();
    server.welcome();
}

#[test]
fn network_change_does_not_hurry_a_refused_phone() {
    let server = Server::new();
    let dir = dir(&server, &[]);
    let phone = Phone::start(&dir, |_| {});
    let (mut p, _) = server.accept();
    p.reject("revoked", 0);
    assert!(p.try_recv().is_none());
    phone.nudge.network_changed();
    std::thread::sleep(Duration::from_millis(300));
    server.assert_nobody();
}

#[test]
fn network_change_checks_the_link() {
    let server = Server::new();
    let dir = dir(&server, &[]);
    let limit = Duration::from_secs(1);
    let phone = Phone::start(&dir, |a| a.probe_limit = limit);
    let (mut p, _) = server.welcome();
    // Сервер отвечает, соединение остаётся.
    phone.nudge.network_changed();
    p.assert_silent(limit * 2);
    p.task(1, "phone", "status", json!({}), Some(60_000));
    p.finish(1);
    // Вместо ответа на ping пришёл другой кадр: связь жива, хоть и медленная.
    phone.nudge.network_changed();
    std::thread::sleep(limit / 4);
    p.credit(99, 1, 1);
    std::thread::sleep(limit * 2);
    server.assert_nobody();
    p.task(2, "phone", "status", json!({}), Some(60_000));
    p.finish(2);
    // Пришедшее до смены сети ничего не доказывает, даже если ещё не прочитано, а дальше сервер
    // молчит: ждать 70 с незачем.
    for _ in 0..2000 {
        p.credit(99, 1, 1);
    }
    let (tx, rx) = channel::<()>();
    let silent = std::thread::spawn(move || {
        let _ = rx.recv();
        drop(p);
    });
    let since = Instant::now();
    phone.nudge.network_changed();
    server.welcome();
    assert!(since.elapsed() >= limit);
    drop(tx);
    silent.join().unwrap();
}
