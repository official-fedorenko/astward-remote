//! Настоящий сервер в процессе и «телефон», который подключается строкой, как приложение.

#[path = "../../server/tests/common/mod.rs"]
mod common;

use common::*;
use homectl_android::phone::{App, Facts, Info};
use homectl_manifest::{host_target, sha256_hex};
use serde_json::{json, Value};
use std::time::Duration;

fn info() -> Info {
    let template = include_str!("../manifest.template.json");
    let mut m: Value = serde_json::from_str(template).unwrap();
    m["version"] = "0.1.0".into();
    m["target"] = host_target().into();
    m["size"] = 3.into();
    m["sha256"] = sha256_hex(b"lib").into();
    let manifest = m.to_string();
    Info {
        name: "Телефон".into(),
        android: "15".into(),
        app: "0.1.0".into(),
        signature: homectl_manifest::sign(&SECRET, manifest.as_bytes()),
        manifest,
    }
}

async fn task(s: &Server, machine: i64, module: &str, action: &str, args: Value) -> Value {
    let body = json!({"machine": machine, "module": module, "action": action, "args": args});
    let r = s.api("POST", "/tasks", body).await;
    assert_eq!(r.status, 201, "{}", r.body);
    let id = r.body["id"].as_i64().unwrap();
    for _ in 0..1000 {
        let t = s.task(id).await;
        if t["state"] != "sent" && t["state"] != "running" {
            return t;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("задача {module}.{action} не закончилась");
}

/// `App::stop` и `App::connect` ждут поток агента, а сервер работает в этом же runtime.
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    tokio::task::spawn_blocking(f).await.unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn phone_connects_and_answers() {
    let s = Server::new().await;
    let r = s.api("POST", "/enroll", json!({"name": "phone"})).await;
    let line = r.body["connect"].as_str().unwrap().to_owned();
    let dir = TempDir::new();
    std::fs::create_dir(&dir.0).unwrap();
    let app = std::sync::Arc::new(App::open(&dir.0).unwrap());
    assert_eq!(app.state()["paired"], false);
    assert!(app.start(info()).is_err());

    let a = app.clone();
    blocking(move || a.connect(info(), &line)).await.unwrap();
    let id = s.wait_online("phone").await;
    let m = s.machines().await.remove(0);
    assert_eq!(
        (&m["os"], &m["hostname"]),
        (&json!("android"), &json!("Телефон"))
    );
    // Повторный запуск не создаёт второго агента.
    app.start(info()).unwrap();

    app.facts(Facts {
        battery: Some(77),
        temperature: Some(31.5),
        charging: Some(true),
        network: Some("wifi".into()),
    });
    let t = task(&s, id, "phone", "status", json!({})).await;
    let r = &t["result"];
    assert_eq!(
        (&r["battery"], &r["network"]),
        (&json!(77), &json!("wifi")),
        "{t}"
    );
    assert_eq!(
        (&r["android"], &r["charging"]),
        (&json!("15"), &json!(true))
    );
    let t = task(&s, id, "phone", "report", json!({})).await;
    let sum = &t["result"]["summary"];
    assert_eq!(
        (&sum["battery_to"], &sum["breaks"]),
        (&json!(77), &json!(0)),
        "{t}"
    );
    assert_eq!(t["result"]["events"][0]["e"], "start");

    // Удалить приложение и поставить в него модуль с сервера нельзя.
    let t = task(&s, id, "core", "uninstall", json!({})).await;
    assert_eq!(t["error"]["code"], "denied_by_local_policy", "{t}");

    let state = app.state();
    assert_eq!(
        (&state["running"], &state["link"]["state"]),
        (&json!(true), &json!("online"))
    );
    let a = app.clone();
    blocking(move || a.stop()).await;
    let state = app.state();
    assert_eq!(
        (&state["paired"], &state["running"]),
        (&json!(true), &json!(false))
    );
    // Остановка владельцем это не обрыв и не падение.
    assert_eq!(
        (&state["summary"]["breaks"], &state["summary"]["restarts"]),
        (&json!(0), &json!(0))
    );
    let last = state["events"].as_array().unwrap().last().unwrap();
    assert_eq!(last["e"], "stop");

    // Токен уже использован, дальше работает ключ телефона.
    app.start(info()).unwrap();
    assert_eq!(s.wait_online("phone").await, id);
    let a = app.clone();
    blocking(move || a.stop()).await;
}

/// Строка верная, но записать её не вышло: сначала не пишется ключ, потом адреса.
#[tokio::test(flavor = "multi_thread")]
async fn failed_registration_returns_the_old_connection() {
    let s = Server::new().await;
    let mut lines = Vec::new();
    for name in ["phone", "other"] {
        let r = s.api("POST", "/enroll", json!({"name": name})).await;
        lines.push(r.body["connect"].as_str().unwrap().to_owned());
    }
    let dir = TempDir::new();
    std::fs::create_dir(&dir.0).unwrap();
    let app = std::sync::Arc::new(App::open(&dir.0).unwrap());
    let connect = |line: &str| {
        let (a, line) = (app.clone(), line.to_owned());
        blocking(move || a.connect(info(), &line))
    };
    connect(&lines[0]).await.unwrap();
    let id = s.wait_online("phone").await;
    let read = |file| std::fs::read(app.dir().join(file)).unwrap();
    // Первая связь стирает использованный токен.
    while String::from_utf8_lossy(&read("config.json")).contains("enroll_token\": \"") {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let before = (read("agent.key"), read("config.json"));
    for file in ["agent.key.tmp", "config.json.tmp"] {
        // Каталог на месте временного файла не даёт его создать.
        let blocker = app.dir().join(file);
        std::fs::create_dir(&blocker).unwrap();
        assert!(connect(&lines[1]).await.is_err(), "{file}");
        std::fs::remove_dir(&blocker).unwrap();
        let after = (read("agent.key"), read("config.json"));
        assert!(after == before, "{file}: прежнее подключение изменилось");
        let mut state = app.state();
        for _ in 0..1000 {
            if state["running"] == true && state["link"]["state"] == "online" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
            state = app.state();
        }
        assert_eq!(state["link"]["state"], "online", "{file}: {state}");
        let t = task(&s, id, "phone", "status", json!({})).await;
        assert!(t["result"]["uptime_s"].is_number(), "{file}: {t}");
    }
    // Остановленного владельцем неудача не запускает.
    let a = app.clone();
    blocking(move || a.stop()).await;
    std::fs::create_dir(app.dir().join("agent.key.tmp")).unwrap();
    assert!(connect(&lines[1]).await.is_err());
    assert_eq!(app.state()["running"], false);
}

/// Файл приложения с настройками, как его отдаёт сервер.
fn stamped(s: &Server, dir: &TempDir, token: Option<&str>) -> std::path::PathBuf {
    use homectl_proto::{apk, setup};
    let e = setup::Endpoint {
        u: format!("ws://{}/agent", s.run.agents_addr),
        k: s.run.server_key.clone(),
        p: 10,
    };
    let setup = setup::Setup {
        e: vec![e],
        t: token.map(Into::into),
    };
    let path = dir.0.join("app.apk");
    std::fs::write(&path, apk::stamp(&fake_apk(), &setup).unwrap()).unwrap();
    path
}

async fn join_state(app: &App, ready: impl Fn(&Value) -> bool) -> Value {
    for _ in 0..1000 {
        let j = app.state()["join"].clone();
        if ready(&j) {
            return j;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("{}", app.state());
}

#[tokio::test(flavor = "multi_thread")]
async fn app_connects_itself_with_an_invitation() {
    let s = Server::new().await;
    let on = json!({"enabled": true});
    s.api("PUT", "/installers/link", on).await;
    let dir = TempDir::new();
    std::fs::create_dir(&dir.0).unwrap();
    let app = std::sync::Arc::new(App::open(&dir.0).unwrap());

    // Обычный APK, без настроек.
    let plain = dir.0.join("plain.apk");
    std::fs::write(&plain, fake_apk()).unwrap();
    assert!(!app.join(info(), &plain).unwrap());
    assert_eq!(app.state()["join"], Value::Null);

    let bad = stamped(&s, &dir, Some("чужое"));
    assert!(app.join(info(), &bad).unwrap());
    let j = join_state(&app, |j| j["busy"] == false).await;
    assert!(j["detail"].as_str().unwrap().contains("Приглашение"), "{j}");
    assert_eq!(app.state()["paired"], false);

    let invite: String = s
        .db()
        .query_row(
            "SELECT value FROM settings WHERE name = 'installer_link'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let invite: Value = serde_json::from_str(&invite).unwrap();
    let good = stamped(&s, &dir, invite["token"].as_str());
    assert!(app.join(info(), &good).unwrap());
    s.wait_online("Телефон").await;
    let j = join_state(&app, |j| j["busy"] == false).await;
    assert_eq!(j["detail"], "");
    assert_eq!(app.state()["paired"], true);
    let m = s.machines().await;
    assert_eq!((m.len(), &m[0]["os"]), (1, &json!("android")));
    blocking(move || app.stop()).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn app_shows_the_code_and_waits() {
    let s = Server::new().await;
    let dir = TempDir::new();
    std::fs::create_dir(&dir.0).unwrap();
    let app = std::sync::Arc::new(App::open(&dir.0).unwrap());
    let file = stamped(&s, &dir, None);
    for decision in ["deny", "accept"] {
        assert!(app.join(info(), &file).unwrap());
        // Повторный вызов второй заявки не создаёт.
        assert!(app.join(info(), &file).unwrap());
        let j = join_state(&app, |j| j["code"] != "").await;
        let list = s.api("GET", "/pairings", Value::Null).await.body;
        let list = list["pairings"].as_array().unwrap().clone();
        assert_eq!(list.len(), 1);
        assert_eq!(
            (&list[0]["code"], &list[0]["hostname"], &list[0]["os"]),
            (&j["code"], &json!("Телефон"), &json!("android"))
        );
        let path = format!("/pairings/{}", list[0]["id"]);
        let r = s.api("POST", &path, json!({"decision": decision})).await;
        assert_eq!(r.status, 200, "{}", r.body);
        let j = join_state(&app, |j| j["busy"] == false).await;
        assert_eq!(j["code"], "");
        let refused = j["detail"].as_str().unwrap().contains("отклонил");
        assert_eq!(refused, decision == "deny", "{j}");
        assert_eq!(app.state()["paired"], decision == "accept");
    }
    s.wait_online("Телефон").await;
    blocking(move || app.stop()).await;
}

/// Человек передумал ждать кода: заявка с телефона уходит, а строка подключает одну машину.
#[tokio::test(flavor = "multi_thread")]
async fn line_replaces_the_waiting_code() {
    let s = Server::new().await;
    let r = s.api("POST", "/enroll", json!({"name": "phone"})).await;
    let line = r.body["connect"].as_str().unwrap().to_owned();
    let dir = TempDir::new();
    std::fs::create_dir(&dir.0).unwrap();
    let app = std::sync::Arc::new(App::open(&dir.0).unwrap());
    let file = stamped(&s, &dir, None);
    app.join(info(), &file).unwrap();
    join_state(&app, |j| j["code"] != "").await;
    let a = app.clone();
    blocking(move || a.connect(info(), &line)).await.unwrap();
    s.wait_online("phone").await;
    assert_eq!(app.state()["join"], Value::Null);
    let gone = |v: &Value| v["pairings"][0]["online"] == false;
    let mut left = 1000;
    while !gone(&s.api("GET", "/pairings", Value::Null).await.body) {
        left -= 1;
        assert!(left > 0, "заявка всё ещё на связи");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(s.machines().await.len(), 1);

    // Остановка во время ожидания тоже отменяет его.
    app.join(info(), &file).unwrap();
    join_state(&app, |j| j["code"] != "").await;
    let a = app.clone();
    blocking(move || a.stop()).await;
    let state = app.state();
    assert_eq!(
        (&state["join"], &state["running"], &state["paired"]),
        (&Value::Null, &json!(false), &json!(true))
    );
}

/// Приложение зовёт `start` каждую минуту: отчёт от этого расти не должен.
#[test]
fn repeated_failed_start_is_one_start() {
    let dir = TempDir::new();
    std::fs::create_dir(&dir.0).unwrap();
    let app = App::open(&dir.0).unwrap();
    let key = "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=";
    let config = json!({"endpoints": [{"url": "ws://127.0.0.1:1/agent", "key": key}]});
    std::fs::write(app.dir().join("config.json"), config.to_string()).unwrap();
    std::fs::write(app.dir().join("agent.key"), "мусор").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let private = std::fs::Permissions::from_mode(0o600);
        std::fs::set_permissions(app.dir().join("agent.key"), private).unwrap();
    }
    for _ in 0..3 {
        app.start(info()).unwrap();
        for _ in 0..1000 {
            if app.state()["running"] == false {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(app.state()["link"]["state"], "failed");
    }
    let state = app.state();
    assert_eq!(state["events"].as_array().unwrap().len(), 1, "{state}");
}
