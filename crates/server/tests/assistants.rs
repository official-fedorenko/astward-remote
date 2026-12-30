//! Кнопка «Подключить нейросеть»: код, токен и ход подключения.
mod common;

use common::*;
use homectl_proto::{
    msg::{RunAsWire, Status, TaskMsg},
    ticket, Control,
};
use homectl_server::Limits;
use serde_json::{json, Value};
use std::time::Duration;

const LINUX: &str = "x86_64-unknown-linux-gnu";

fn code(r: &Response) -> (u16, &str) {
    (r.status, r.body["error"]["code"].as_str().unwrap_or(""))
}

fn text(version: &str, binary: &[u8]) -> String {
    json!({"component": "module", "name": "assistant", "version": version, "api": 1,
    "target": LINUX, "size": binary.len(), "sha256": sha(binary),
    "actions": [{"name": "connect", "dangerous": true, "args": [
        {"name": "url", "type": "string", "required": true},
        {"name": "code", "type": "string", "required": true, "secret": true}]}]})
    .to_string()
}

/// Загружает на сервер подписанный модуль.
async fn upload(s: &Server) {
    let text = text("0.2.0", b"client");
    let signature = homectl_manifest::sign(&SECRET, text.as_bytes());
    let r = s.upload("/modules", &text, Some(&signature), b"client");
    assert_eq!(r.await.status, 201);
}

fn order(machine: i64, host: Option<i64>) -> Value {
    json!({"name": "Codex", "machines": [machine], "mode": "ask", "ttl_s": null, "host": host})
}

async fn create(s: &Server, body: Value) -> i64 {
    let r = s.api("POST", "/assistants", body).await;
    assert_eq!(r.status, 201, "{}", r.body);
    assert_eq!(r.body.as_object().unwrap().len(), 1, "кода в ответе нет");
    r.body["id"].as_i64().unwrap()
}

async fn claim_from(s: &Server, code: &str, ip: &str) -> Response {
    let body = json!({ "code": code }).to_string();
    let path = "/api/v1/assistants/claim";
    let from = [("X-Forwarded-For", ip)];
    http(s.run.panel_addr, "POST", path, &from, &body).await
}

async fn claim(s: &Server, code: &str) -> Response {
    claim_from(s, code, "9.9.9.9").await
}

async fn entry(s: &Server, id: i64) -> Value {
    let list = s.api("GET", "/tokens", Value::Null).await.body;
    let all = list["tokens"].as_array().unwrap();
    all.iter().find(|t| t["id"] == id).unwrap().clone()
}

async fn wait(s: &Server, id: i64, state: &str) -> Value {
    for _ in 0..500 {
        let t = entry(s, id).await;
        if t["connect"]["state"] == state {
            return t;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("ждали {state}, есть {}", entry(s, id).await);
}

async fn task(agent: &mut Agent, module: &str) -> TaskMsg {
    match agent.recv().await {
        Some(Control::Task(t)) if t.module == module => t,
        other => panic!("ждали {module}, пришло {other:?}"),
    }
}

async fn finish(agent: &mut Agent, id: u64, result: Value) {
    let done = json!({"t": "done", "id": id, "status": "ok", "exit_code": 0, "result": result});
    agent.json(done).await;
}

async fn fail(agent: &mut Agent, id: u64, code: &str) {
    let error = json!({"code": code, "message": "причина"});
    let done = json!({"t": "done", "id": id, "status": "error", "error": error});
    agent.json(done).await;
}

/// На машине уже стоит модуль новее того, что на сервере.
async fn has_newer(agent: &mut Agent) {
    let own = json!({"name": "assistant", "version": "0.3.0", "sha256": sha(b"newer")});
    agent.json(json!({"t": "modules", "modules": [own]})).await;
    let Some(Control::ModuleDescribe(_)) = agent.recv().await else {
        panic!("манифест не спросили");
    };
    let text = text("0.3.0", b"newer");
    let signature = homectl_manifest::sign(&SECRET, text.as_bytes());
    let m = json!({"t": "module_manifest", "name": "assistant", "manifest": text,
                   "signature": signature});
    agent.json(m).await;
    agent.assert_alive().await;
}

/// Ни в базе, ни в журнале сервера этих строк нет.
async fn nowhere(s: &Server, secrets: &[&str]) {
    let mut seen = Vec::new();
    for file in ["homectl.db", "homectl.db-wal"] {
        seen.extend(std::fs::read(s.dir.0.join(file)).unwrap_or_default());
    }
    for path in ["/audit?limit=500", "/tasks?limit=100", "/tokens"] {
        seen.extend(s.api("GET", path, Value::Null).await.raw);
    }
    for secret in secrets {
        let found = seen.windows(secret.len()).any(|w| w == secret.as_bytes());
        assert!(!found, "секрет сохранился");
    }
}

#[tokio::test]
async fn host_gets_module_then_access() {
    let s = Server::new().await;
    let (mut agent, _, machine) = s.machine("pc").await;
    let r = s.api("POST", "/assistants", order(machine, Some(machine)));
    assert_eq!(code(&r.await), (409, "no_assistant_module"));
    upload(&s).await;
    let mut body = order(machine, Some(machine));
    body["mode"] = "full".into();
    body["ttl_s"] = 3600.into();
    let id = create(&s, body).await;

    let install = task(&mut agent, "core").await;
    assert_eq!(install.action, "module_install");
    assert_eq!(install.timeout_ms, Some(600_000));
    assert_eq!(entry(&s, id).await["connect"]["installing"], true);
    // Описание модуля сервер знает из загруженного.
    let own = json!({"name": "assistant", "version": "0.2.0", "sha256": sha(b"client")});
    agent.json(json!({"t": "modules", "modules": [own]})).await;
    finish(&mut agent, install.id, Value::Null).await;

    let connect = task(&mut agent, "assistant").await;
    assert_eq!(connect.action, "connect");
    assert_eq!(connect.run_as, RunAsWire::User);
    assert_eq!(connect.args["url"], s.origin());
    let secret = connect.args["code"].as_str().unwrap().to_owned();
    let now = entry(&s, id).await;
    assert_eq!(
        (&now["connect"]["state"], &now["connect"]["installing"]),
        (&json!("connecting"), &json!(false))
    );
    assert_eq!(now["modes"], json!([]), "до обмена кода режима нет");

    let r = claim(&s, &secret).await;
    assert_eq!((r.status, &r.body["name"]), (200, &json!("codex")));
    let token = r.body["token"].as_str().unwrap().to_owned();
    assert_eq!(
        s.llm(&token, "GET", "/machines", Value::Null).await.status,
        200
    );
    assert_eq!(entry(&s, id).await["connect"]["state"], "connecting");
    finish(&mut agent, connect.id, json!({"message": "готово"})).await;
    let done = wait(&s, id, "connected").await;
    assert_eq!(done["connect"]["result"]["message"], "готово");
    assert_eq!(done["modes"][0]["mode"], "full");
    assert!(done["modes"][0]["expires_at"].is_i64());

    // Код второй раз и чужой код неотличимы.
    let (used, wrong) = (claim(&s, &secret).await, claim(&s, "нет").await);
    assert_eq!(code(&used), (404, "bad_code"));
    assert_eq!(used.raw, wrong.raw);
    nowhere(&s, &[&secret, &token, &token[4..]]).await;

    // Даже полный доступ не подключает других.
    let connect = json!({"machine": machine, "module": "assistant", "action": "connect",
                         "args": {"url": "x", "code": "y"}});
    let r = s.llm(&token, "POST", "/tasks", connect.clone()).await;
    assert_eq!(r.status, 403, "{}", r.body);
    let r = s.api("POST", "/tasks", connect.clone()).await;
    assert_eq!(code(&r), (403, "button_only"));
    let script = json!({"name": "x", "module": "assistant", "action": "connect",
                        "args": {"url": "x", "code": "y"}, "machines": [machine]});
    let r = s.api("POST", "/scripts", script).await;
    assert_eq!(r.status, 403, "{}", r.body);
    let body = order(machine, Some(machine));
    let r = s.llm(&token, "POST", "/assistants", body).await;
    assert_eq!(code(&r), (403, "panel_only"));
    let modules = s.llm(&token, "GET", "/modules", Value::Null).await;
    assert!(
        !modules.body.to_string().contains("connect"),
        "{}",
        modules.body
    );
    agent.assert_alive().await;

    let r = s.api("DELETE", &format!("/tokens/{id}"), Value::Null).await;
    assert_eq!(r.status, 200);
    let r = s.llm(&token, "GET", "/machines", Value::Null).await;
    assert_eq!(r.status, 401);
}

#[tokio::test]
async fn failure_takes_access_back_and_is_repeated() {
    let s = Server::new().await;
    upload(&s).await;
    let (mut agent, key, machine) = s.machine("pc").await;
    has_newer(&mut agent).await;
    // Более новый модуль не заменяется.
    let id = create(&s, order(machine, Some(machine))).await;
    let first = task(&mut agent, "assistant").await;
    let old = first.args["code"].as_str().unwrap().to_owned();
    let repeat = format!("/assistants/{id}/repeat");
    let r = s.api("POST", &repeat, Value::Null).await;
    assert_eq!(code(&r), (409, "already_connected"));
    let r = claim(&s, &old).await;
    let token = r.body["token"].as_str().unwrap().to_owned();
    let asked =
        json!({"machine": machine, "module": "exec", "action": "run", "args": {"cmd": "x"}});
    let r = s.llm(&token, "POST", "/tasks", asked).await;
    assert!(r.status < 300, "{}", r.body);
    let started = format!("/tasks/{}", r.body["id"]);
    fail(&mut agent, first.id, "local_file").await;
    let failed = wait(&s, id, "failed").await;
    let left = s.api("GET", &started, Value::Null).await;
    assert_eq!(
        left.body["state"], "cancelled",
        "запущенное с отозванным токеном"
    );
    assert_eq!(failed["connect"]["error"]["code"], "local_file");
    let r = s.llm(&token, "GET", "/machines", Value::Null).await;
    assert_eq!(r.status, 401, "неудача не оставляет доступа");

    let r = s.api("POST", &repeat, Value::Null).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let second = task(&mut agent, "assistant").await;
    assert_ne!(second.args["code"], old.as_str());
    agent.done(second.id as i64, Status::Ok).await;
    wait(&s, id, "connected").await;
    let r = s.api("POST", &repeat, Value::Null).await;
    assert_eq!(code(&r), (409, "already_connected"));

    // Не в сети: ни записи, ни очереди.
    drop(agent);
    while s.machines().await[0]["online"] == true {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let r = s.api("POST", "/assistants", order(machine, Some(machine)));
    assert_eq!(code(&r.await), (409, "offline"));
    let list = s.api("GET", "/tokens", Value::Null).await.body;
    assert_eq!(list["tokens"].as_array().unwrap().len(), 1);

    // Перезапуск сервера посреди подключения.
    let mut agent = s.connect(&key).await;
    let own = json!({"name": "assistant", "version": "0.3.0", "sha256": sha(b"newer")});
    agent.hello_with(json!({"modules": [own]})).await;
    s.wait_online("pc").await;
    let id = create(&s, order(machine, Some(machine))).await;
    let third = task(&mut agent, "assistant").await;
    let lost = third.args["code"].as_str().unwrap().to_owned();
    let s = s.restart(Limits::default()).await;
    let now = entry(&s, id).await;
    assert_eq!(now["connect"]["state"], "failed");
    assert_eq!(claim(&s, &lost).await.status, 404);
}

/// Описание модуля на машине без подписи и не называет код скрытым, другого описания нет.
#[tokio::test]
async fn code_is_hidden_without_manifest() {
    let s = Server::new().await;
    let (mut agent, _, machine) = s.machine("pc").await;
    let own = json!({"name": "assistant", "version": "0.2.0", "sha256": sha(b"client")});
    agent.json(json!({"t": "modules", "modules": [own]})).await;
    let Some(Control::ModuleDescribe(_)) = agent.recv().await else {
        panic!("манифест не спросили");
    };
    let text = text("0.2.0", b"client").replace(",\"secret\":true", "");
    assert!(!text.contains("secret"));
    let m = json!({"t": "module_manifest", "name": "assistant", "manifest": text});
    agent.json(m).await;
    agent.assert_alive().await;
    create(&s, order(machine, Some(machine))).await;
    let connect = task(&mut agent, "assistant").await;
    nowhere(&s, &[connect.args["code"].as_str().unwrap()]).await;
}

/// База не приняла итог с первого раза: неудача всё равно отбирает доступ.
#[tokio::test]
async fn failure_is_saved_later() {
    let s = Server::new().await;
    upload(&s).await;
    let (mut agent, _, machine) = s.machine("pc").await;
    has_newer(&mut agent).await;
    let id = create(&s, order(machine, Some(machine))).await;
    let connect = task(&mut agent, "assistant").await;
    let r = claim(&s, connect.args["code"].as_str().unwrap()).await;
    let token = r.body["token"].as_str().unwrap().to_owned();
    s.db()
        .execute_batch(
            "CREATE TRIGGER broken BEFORE UPDATE OF error_code ON assistants
             BEGIN SELECT RAISE(ABORT, 'проверка'); END",
        )
        .unwrap();
    fail(&mut agent, connect.id, "local_file").await;
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert_eq!(entry(&s, id).await["connect"]["state"], "connecting");
    s.db().execute_batch("DROP TRIGGER broken").unwrap();
    wait(&s, id, "failed").await;
    let r = s.llm(&token, "GET", "/machines", Value::Null).await;
    assert_eq!(r.status, 401);
}

#[tokio::test]
async fn file_connects_without_agent() {
    let s = Server::new().await;
    let (_agent, _, machine) = s.machine("pc").await;
    let id = create(&s, order(machine, None)).await;
    let path = format!("/assistants/{id}/file");
    let body = json!({ "target": LINUX });
    let r = s.api("POST", &path, body.clone()).await;
    assert_eq!(code(&r), (409, "no_assistant_module"));
    upload(&s).await;
    let get = async || {
        let r = s.api("POST", &path, body.clone()).await;
        assert_eq!(r.status, 200);
        assert_eq!(r.header("cache-control"), Some("no-store"));
        let name = r.header("content-disposition").unwrap();
        assert!(name.ends_with("''astward-remote-connect"), "{name}");
        let (t, cut) = ticket::decode(&r.raw).unwrap().unwrap();
        assert_eq!(&r.raw[..r.raw.len() - cut], b"client");
        assert_eq!(t.u, s.origin());
        t.c
    };
    let first = get().await;
    assert_eq!(entry(&s, id).await["connect"]["state"], "waiting");
    let second = get().await;
    assert_eq!(claim(&s, &first).await.status, 404, "прежний файл отменён");
    let r = claim(&s, &second).await;
    let token = r.body["token"].as_str().unwrap().to_owned();
    assert_eq!(entry(&s, id).await["connect"]["state"], "claimed");
    // Срок вышел, а программа так и не пришла: токен не принимает ни один маршрут.
    let until = |at: &str| {
        let set = format!("UPDATE assistants SET code_until = {at} WHERE token_id = {id}");
        s.db().execute(&set, []).unwrap();
    };
    until("1");
    for path in ["/machines", "/modules", "/tasks", "/tokens", "/events"] {
        let r = s.llm(&token, "GET", path, Value::Null).await;
        assert!([401, 403].contains(&r.status), "{path}: {}", r.status);
    }
    let r = s.llm(&token, "GET", "/machines", Value::Null).await;
    assert_eq!(code(&r), (401, "unauthorized"));
    assert_eq!(
        entry(&s, id).await["connect"]["error"]["code"],
        "no_contact"
    );
    until("unixepoch() + 60");
    let r = s.llm(&token, "GET", "/machines", Value::Null).await;
    assert_eq!(r.status, 200);
    assert_eq!(entry(&s, id).await["connect"]["state"], "connected");
    let r = s.api("POST", &path, body.clone()).await;
    assert_eq!(code(&r), (409, "already_connected"));
    nowhere(&s, &[&first, &second, &token]).await;

    // У обычного токена файла нет, у файла нет «повторить» для машины.
    let (plain, _) = s.new_token(&[machine], &["*"]).await;
    let other = format!("/assistants/{plain}/file");
    assert_eq!(s.api("POST", &other, body).await.status, 404);
    let repeat = format!("/assistants/{id}/repeat");
    assert_eq!(s.api("POST", &repeat, Value::Null).await.status, 404);
    assert_eq!(entry(&s, plain).await["connect"], Value::Null);
}

#[tokio::test]
async fn guessing_is_slowed_and_orders_are_checked() {
    let s = Server::new().await;
    let (_agent, _, machine) = s.machine("pc").await;
    for _ in 0..5 {
        assert_eq!(claim(&s, "нет").await.status, 404);
    }
    let r = claim(&s, "нет").await;
    assert_eq!(r.status, 429, "{}", r.body);
    let other = claim_from(&s, "нет", "8.8.8.8").await;
    assert_eq!(other.status, 404, "другому адресу это не мешает");

    let good = order(machine, None);
    for (key, value) in [
        ("name", json!(" ")),
        ("machines", json!([])),
        ("machines", json!([99])),
        ("mode", json!("off")),
        ("ttl_s", json!(60)),
        ("extra", json!(1)),
    ] {
        let mut body = good.clone();
        body[key] = value;
        let r = s.api("POST", "/assistants", body).await;
        assert_eq!(r.status, 400, "{key}: {}", r.body);
    }
    let bare = http(s.run.panel_addr, "POST", "/api/v1/assistants", &[], "{}").await;
    assert_eq!(bare.status, 401);
}
