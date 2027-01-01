//! Настоящий сервер в процессе и «телефон», который подключается строкой, как приложение.

#[path = "../../server/tests/common/mod.rs"]
mod common;

use common::*;
use futures_util::{SinkExt, StreamExt};
use homectl_android::phone::{App, Described, Facts, Info};
use homectl_manifest::{host_target, sha256_hex};
use serde_json::{json, Value};
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use tokio_tungstenite::tungstenite::Message;

fn described(template: &str) -> Described {
    let mut m: Value = serde_json::from_str(template).unwrap();
    m["version"] = "0.1.0".into();
    m["target"] = host_target().into();
    m["size"] = 3.into();
    m["sha256"] = sha256_hex(b"lib").into();
    let manifest = m.to_string();
    Described {
        signature: homectl_manifest::sign(&SECRET, manifest.as_bytes()),
        manifest,
    }
}

fn info() -> Info {
    let modules = [
        ("phone", include_str!("../manifests/phone.json")),
        ("screen", include_str!("../manifests/screen.json")),
        (
            "files",
            include_str!("../../../modules/files/manifest.template.json"),
        ),
    ];
    Info {
        name: "Телефон".into(),
        android: "15".into(),
        app: "0.1.0".into(),
        modules: modules.map(|(n, t)| (n.into(), described(t))).into(),
        storage: String::new(),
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
    let app = Arc::new(App::open(&dir.0).unwrap());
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
    let app = Arc::new(App::open(&dir.0).unwrap());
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
    let app = Arc::new(App::open(&dir.0).unwrap());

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
    let app = Arc::new(App::open(&dir.0).unwrap());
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
    let app = Arc::new(App::open(&dir.0).unwrap());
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

/// Телефон вместо Java: отвечает на просьбы и запоминает их.
struct Java {
    asked: Arc<Mutex<Vec<(String, Value)>>>,
    quit: Arc<AtomicBool>,
}

impl Java {
    fn new(
        app: &Arc<App>,
        answer: impl Fn(&str, &Value) -> (Value, Vec<u8>) + Send + Sync + 'static,
    ) -> Self {
        let (asked, quit) = (
            Arc::<Mutex<Vec<_>>>::default(),
            Arc::<AtomicBool>::default(),
        );
        let answer = Arc::new(answer);
        for _ in 0..4 {
            let (gate, asked, quit) = (app.gate().clone(), asked.clone(), quit.clone());
            let answer = answer.clone();
            std::thread::spawn(move || {
                while !quit.load(Ordering::Relaxed) {
                    let Some(text) = gate.take(Duration::from_millis(50)) else {
                        continue;
                    };
                    let ask: Value = serde_json::from_str(&text).unwrap();
                    let what = ask["do"].as_str().unwrap();
                    let (reply, blob) = answer(what, &ask["args"]);
                    asked
                        .lock()
                        .unwrap()
                        .push((what.to_owned(), ask["args"].clone()));
                    gate.put(
                        ask["id"].as_u64().unwrap(),
                        reply.to_string().as_bytes(),
                        blob,
                    );
                }
            });
        }
        Self { asked, quit }
    }

    fn asked(&self, what: &str) -> Vec<Value> {
        let all = self.asked.lock().unwrap();
        all.iter()
            .filter(|(w, _)| w == what)
            .map(|(_, a)| a.clone())
            .collect()
    }

    async fn wait(&self, what: &str, count: usize) -> Vec<Value> {
        for _ in 0..1000 {
            let all = self.asked(what);
            if all.len() >= count {
                return all;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("{what}: {:?}", self.asked(what));
    }
}

impl Drop for Java {
    fn drop(&mut self) {
        self.quit.store(true, Ordering::Relaxed);
    }
}

/// Подключённый телефон и его номер.
async fn phone(s: &Server, dir: &TempDir, info: Info) -> (Arc<App>, i64) {
    let r = s.api("POST", "/enroll", json!({"name": "phone"})).await;
    let line = r.body["connect"].as_str().unwrap().to_owned();
    std::fs::create_dir(&dir.0).unwrap();
    let app = Arc::new(App::open(&dir.0).unwrap());
    let a = app.clone();
    blocking(move || a.connect(info, &line)).await.unwrap();
    let id = s.wait_online("phone").await;
    (app, id)
}

#[tokio::test(flavor = "multi_thread")]
async fn phone_does_what_it_is_asked() {
    let s = Server::new().await;
    let dir = TempDir::new();
    let (app, id) = phone(&s, &dir, info()).await;
    let java = Java::new(&app, |what, args| match what {
        "more" => (json!({"ok": {"locked": true}}), vec![]),
        "apps" => (json!({"ok": {"apps": [{"package": "a.b"}]}}), vec![]),
        "torch" => (json!({"ok": {"on": args["on"]}}), vec![]),
        _ => {
            let fail = json!({"code": "no_privilege", "message": "Включите"});
            (json!({ "fail": fail }), vec![])
        }
    });
    let t = task(&s, id, "phone", "status", json!({})).await;
    assert_eq!(
        (&t["result"]["locked"], &t["result"]["android"]),
        (&json!(true), &json!("15"))
    );
    let t = task(&s, id, "phone", "apps", json!({})).await;
    assert_eq!(t["result"]["apps"][0]["package"], "a.b", "{t}");
    let t = task(&s, id, "phone", "torch", json!({"on": true})).await;
    assert_eq!(t["result"]["on"], true, "{t}");
    let t = task(&s, id, "phone", "locate", json!({})).await;
    assert_eq!(
        (&t["error"]["code"], &t["error"]["message"]),
        (&json!("no_privilege"), &json!("Включите")),
        "{t}"
    );
    // Без разрешения показ не начинается вовсе.
    let t = task(&s, id, "screen", "look", json!({})).await;
    assert_eq!(t["error"]["code"], "no_privilege", "{t}");
    drop(java);
    blocking(move || app.stop()).await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn files_of_the_phone() {
    let s = Server::new().await;
    let (dir, home) = (TempDir::new(), TempDir::new());
    std::fs::create_dir_all(home.0.join("DCIM")).unwrap();
    std::fs::write(home.0.join("DCIM/a.jpg"), vec![5; 300_000]).unwrap();
    let mut info = info();
    info.storage = home.0.to_str().unwrap().into();
    let (app, id) = phone(&s, &dir, info).await;
    let allowed = Arc::new(AtomicBool::new(false));
    let now = allowed.clone();
    let _java = Java::new(&app, move |_, _| {
        (
            json!({"ok": {"allowed": now.load(Ordering::Relaxed)}}),
            vec![],
        )
    });
    let at = |p: &str| home.0.join(p).to_str().unwrap().to_owned();

    // Android сам не отказывает: каталог казался бы пустым.
    let t = task(&s, id, "files", "list", json!({"path": at("DCIM")})).await;
    assert_eq!(t["error"]["code"], "no_privilege", "{t}");
    allowed.store(true, Ordering::Relaxed);
    let t = task(&s, id, "files", "list", json!({"path": at("DCIM")})).await;
    assert_eq!(t["result"]["entries"][0]["name"], "a.jpg", "{t}");
    let t = task(&s, id, "files", "read", json!({"path": at("DCIM/a.jpg")})).await;
    assert_eq!(
        (&t["state"], &t["artifacts"][0]["size"]),
        (&json!("ok"), &json!(300_000)),
        "{t}"
    );
    let t = task(&s, id, "files", "mkdir", json!({"path": at("новая")})).await;
    assert!(t["state"] == "ok" && home.0.join("новая").is_dir(), "{t}");
    // Ключ телефона лежит рядом, но через панель до него не дойти.
    let key = app.dir().join("agent.key");
    for path in [key.to_str().unwrap(), "/etc/passwd"] {
        let t = task(&s, id, "files", "read", json!({ "path": path })).await;
        assert_eq!(t["error"]["code"], "bad_args", "{t}");
    }

    // Запись с компьютера: данные идут в модуль тем же потоком, что и в отдельную программу.
    let data = b"from the panel".repeat(20_000);
    let args = json!({"path": at("новая/b.bin"), "size": data.len(), "sha256": sha(&data), "overwrite": false});
    let input = json!({"machine": id, "module": "files", "action": "write", "args": args,
        "input": {"size": data.len(), "sha256": sha(&data)}});
    let r = s.api("POST", "/tasks", input).await;
    assert_eq!(r.status, 201, "{}", r.body);
    let number = r.body["id"].as_i64().unwrap();
    let r = put(&s, number, 0, &data, data.len()).await;
    assert!(r.status < 300, "{}", r.body);
    s.wait_state(number, "ok").await;
    assert!(std::fs::read(home.0.join("новая/b.bin")).unwrap() == data);
    blocking(move || app.stop()).await;
}

fn record(kind: u8, parts: &[&[u8]]) -> Vec<u8> {
    let body = parts.concat();
    let mut all = (body.len() as u32 + 1).to_le_bytes().to_vec();
    all.push(kind);
    all.extend(body);
    all
}

fn press(down: bool, x: u16, y: u16) -> Vec<u8> {
    record(3, &[&[1, down.into()], &x.to_le_bytes(), &y.to_le_bytes()])
}

/// Вкладка браузера: режет поток картинки на записи.
struct Tab {
    ws: Ws,
    rest: Vec<u8>,
}

impl Tab {
    async fn open(s: &Server, task: i64) -> Self {
        let mut ws = s.ws(&format!("/tasks/{task}/stream")).await.unwrap();
        loop {
            match ws.next().await {
                Some(Ok(Message::Text(t))) => {
                    assert!(t.contains("live"), "{t}");
                    break;
                }
                Some(Ok(Message::Ping(_))) => {}
                other => panic!("{other:?}"),
            }
        }
        Self {
            ws,
            rest: Vec::new(),
        }
    }

    async fn send(&mut self, records: &[Vec<u8>]) {
        let all = [vec![0], records.concat()].concat();
        self.ws.send(Message::Binary(all.into())).await.unwrap();
    }

    /// Следующая запись или, если показ кончился, код ошибки.
    async fn next(&mut self) -> Result<Vec<u8>, String> {
        loop {
            if let Some(head) = self.rest.first_chunk::<4>() {
                let end = 4 + u32::from_le_bytes(*head) as usize;
                if self.rest.len() >= end {
                    let r = self.rest[4..end].to_vec();
                    self.rest.drain(..end);
                    return Ok(r);
                }
            }
            let wait = tokio::time::timeout(Duration::from_secs(10), self.ws.next());
            match wait.await.expect("картинки нет") {
                Some(Ok(Message::Binary(b))) => {
                    assert_eq!(b[0], 4);
                    self.rest.extend_from_slice(&b[1..]);
                }
                Some(Ok(Message::Text(t))) => {
                    let end: Value = serde_json::from_str(&t).unwrap();
                    return Err(end["error"]["code"].as_str().unwrap_or("").into());
                }
                Some(Ok(_)) => {}
                other => return Err(format!("{other:?}")),
            }
        }
    }

    async fn kinds(&mut self, count: usize) -> Vec<Vec<u8>> {
        let mut all = Vec::new();
        for _ in 0..count {
            all.push(self.next().await.unwrap());
        }
        all
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn live_screen_of_the_phone() {
    let s = Server::new().await;
    let dir = TempDir::new();
    let (app, id) = phone(&s, &dir, info()).await;
    let shots = AtomicBool::new(false);
    let java = Java::new(&app, move |what, args| match what {
        "shot" => {
            // Второй подряд снимок приходит раньше, чем разрешает Android.
            if args["session"] != 0 && !shots.swap(true, Ordering::Relaxed) {
                return (json!({"fail": {"code": "soon", "message": ""}}), vec![]);
            }
            let place = if args["whole"] == true {
                json!([0, 0, 500, 1000])
            } else {
                json!([10, 20, 30, 40])
            };
            let about = json!({"real": [1000, 2000], "size": [500, 1000], "place": place});
            (json!({ "ok": about }), b"jpeg".to_vec())
        }
        _ => (json!({"ok": {}}), vec![]),
    });
    let t = task(&s, id, "screen", "look", json!({"max_side": 1000})).await;
    assert_eq!(
        (&t["artifacts"][0]["size"], &t["result"]["screen_height"]),
        (&json!(4), &json!(2000)),
        "{t}"
    );

    let open = || async {
        let body = json!({"machine": id, "module": "screen", "action": "control",
            "args": {"max_side": 1000, "codecs": "jpeg,h264"}, "timeout_ms": null});
        let r = s.api("POST", "/tasks", body).await;
        r.body["id"]
            .as_i64()
            .unwrap_or_else(|| panic!("{}", r.body))
    };
    let first = open().await;
    let mut tab = Tab::open(&s, first).await;
    // hello, состояние, кадр целиком из одной плитки, потом только изменившееся.
    let all = tab.kinds(6).await;
    let hello: Value = serde_json::from_slice(&all[0][1..]).unwrap();
    assert_eq!(
        (
            all[0][0],
            &hello["width"],
            &hello["displays"][0]["height"],
            &hello["control"]
        ),
        (1, &json!(500), &json!(2000), &json!(true))
    );
    let kinds: Vec<u8> = all.iter().map(|r| r[0]).collect();
    assert_eq!(kinds, [1, 7, 2, 3, 2, 3]);
    assert_eq!((all[2][13], all[4][13]), (1, 0));
    assert!(all[3].ends_with(b"jpeg"));
    assert_eq!(all[5][5..13], [10, 0, 20, 0, 30, 0, 40, 0]);
    // Без подтверждений телефон больше двух кадров не шлёт.
    let before = java.asked("shot").len();
    tokio::time::sleep(Duration::from_millis(900)).await;
    assert_eq!(java.asked("shot").len(), before);
    tab.send(&[record(1, &[&2u32.to_le_bytes()])]).await;
    assert_eq!(tab.next().await.unwrap()[0], 2);

    // Касание, кнопка «Домой» и текст доходят по порядку.
    tab.send(&[press(true, 32768, 32768), press(false, 32768, 32768)])
        .await;
    tab.send(&[record(5, &[&0xacu16.to_le_bytes(), &[1]])])
        .await;
    tab.send(&[record(6, &["привет".as_bytes()])]).await;
    let touch = &java.wait("touch", 1).await[0];
    assert_eq!(touch["strokes"][0]["points"], json!([[500, 1000]]));
    assert_eq!(java.wait("key", 1).await, [json!({"key": "home"})]);
    assert_eq!(java.wait("text", 1).await, [json!({"text": "привет"})]);
    assert_eq!(java.wait("watch", 1).await[0]["on"], true);

    // Экран открыли в другом месте: прежний показ кончился, новый начинается целиком.
    let second = open().await;
    let end = loop {
        if let Err(e) = tab.next().await {
            break e;
        }
    };
    assert_eq!(end, "replaced");
    let mut tab = Tab::open(&s, second).await;
    let all = tab.kinds(4).await;
    assert_eq!((all[0][0], all[2][13]), (1, 1));
    let off = |w: &Value| w["on"] == false;
    let gone = java.wait("watch", 3).await;
    assert_eq!(gone.iter().filter(|w| off(w)).count(), 1, "{gone:?}");
    assert_ne!(gone[0]["session"], gone[2]["session"]);

    // Показ отменили: телефон узнаёт, что на него больше не смотрят.
    s.api("DELETE", &format!("/tasks/{second}"), Value::Null)
        .await;
    s.wait_state(second, "cancelled").await;
    assert!(off(&java.wait("watch", 4).await[3]));
    drop(java);
    blocking(move || app.stop()).await;
}
