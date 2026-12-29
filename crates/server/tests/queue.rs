//! Очередь для машин не на связи, повтор запроса, обновление агента.
mod common;

use common::*;
use futures_util::future::join_all;
use homectl_noise::Keypair;
use homectl_proto::{frame::AGENT_ID_BASE, msg::Status, Control};
use homectl_server::{Limits, Timing};
use serde_json::{json, Value};
use std::time::Duration;

fn queued(machine: i64) -> Value {
    json!({"machine": machine, "module": "exec", "action": "run", "ttl_s": 600})
}

fn id(r: &Response) -> i64 {
    r.body["id"].as_i64().expect("нет id")
}

/// Машина есть, но не на связи.
async fn offline(s: &Server, name: &str) -> (Keypair, i64) {
    let (agent, key, machine) = s.machine(name).await;
    drop(agent);
    for _ in 0..500 {
        if s.machines().await.iter().all(|m| m["online"] == false) {
            return (key, machine);
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("{name} всё ещё на связи");
}

#[tokio::test]
async fn queue_survives_restart_and_is_sent_once() {
    let s = Server::new().await;
    let (key, m) = offline(&s, "pc").await;
    let r = s.api("POST", "/tasks", queued(m)).await;
    assert_eq!((r.status, &r.body["state"]), (201, &json!("queued")));
    let first = id(&r);
    let second = id(&s.api("POST", "/tasks", queued(m)).await);
    let cancelled = id(&s.api("POST", "/tasks", queued(m)).await);
    let path = format!("/tasks/{cancelled}");
    let r = s.api("DELETE", &path, Value::Null).await;
    assert_eq!((r.status, &r.body["state"]), (200, &json!("cancelled")));

    let s = s.restart(Limits::default()).await;
    let mut agent = s.connect(&key).await;
    agent.hello(None).await;
    agent.expect_task(first).await;
    agent.expect_task(second).await;
    agent.done(first, Status::Ok).await;
    s.wait_state(first, "ok").await;
    // Отправленная до перезапуска второй раз не уходит: её судьба неизвестна.
    let s = s.restart(Limits::default()).await;
    assert_eq!(s.task(second).await["state"], "lost");
    let mut agent = s.connect(&key).await;
    agent.hello(None).await;
    agent.assert_alive().await;
}

#[tokio::test]
async fn queue_limits() {
    let s = Server::with(Timing {
        task_grace: Duration::from_millis(300),
        ..quick()
    })
    .await;
    let (_, m) = offline(&s, "pc").await;
    for (field, value) in [
        ("ttl_s", json!(7 * 24 * 3600 + 1)),
        ("ttl_s", json!(-1)),
        ("action", json!("shell")),
    ] {
        let mut body = queued(m);
        body[field] = value;
        assert_eq!(s.api("POST", "/tasks", body).await.status, 400);
    }
    let task = id(&s.api("POST", "/tasks", queued(m)).await);
    let db = s.db();
    let ttl: i64 = db
        .query_row("SELECT expires_at - created_at FROM tasks", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(ttl, 600);
    db.execute("UPDATE tasks SET expires_at = 1", []).unwrap();
    let t = s.wait_state(task, "expired").await;
    assert_eq!(t["error"]["code"], "offline");

    // Отозванной машине ждать нечего.
    let task = id(&s.api("POST", "/tasks", queued(m)).await);
    s.api("DELETE", &format!("/machines/{m}"), Value::Null)
        .await;
    assert_eq!(s.task(task).await["state"], "cancelled");
}

#[tokio::test]
async fn busy_machine_gets_the_rest_later() {
    let s = Server::with(Timing {
        task_grace: Duration::from_millis(300),
        ..quick()
    })
    .await;
    let (mut agent, _, m) = s.machine("pc").await;
    let mut ids = Vec::new();
    for _ in 0..65 {
        ids.push(id(&s.api("POST", "/tasks", queued(m)).await));
    }
    assert_eq!(s.task(ids[64]).await["state"], "queued");
    for id in &ids[..64] {
        agent.expect_task(*id).await;
    }
    agent.done(ids[0], Status::Ok).await;
    agent.expect_task(ids[64]).await;
}

#[tokio::test]
async fn same_request_id_makes_one_task() {
    let s = Server::new().await;
    let (mut agent, _, m) = s.machine("pc").await;
    let (t, key) = s.new_token(&[m], &["*"]).await;
    s.mode(t, m, json!({"mode": "full"})).await;
    let mut body = queued(m);
    body["request_id"] = "раз".into();
    let all = join_all((0..10).map(|_| s.api("POST", "/tasks", body.clone()))).await;
    let first = id(&all[0]);
    assert!(all.iter().all(|r| id(r) == first));
    let created = all.iter().filter(|r| r.status == 201).count();
    let found = all.iter().filter(|r| r.status == 200).count();
    assert_eq!((created, found), (1, 9));
    agent.expect_task(first).await;
    agent.assert_alive().await;

    let mut other = body.clone();
    other["args"] = json!({"cmd": "x"});
    let r = s.api("POST", "/tasks", other).await;
    assert_eq!(
        (r.status, &r.body["error"]["code"]),
        (409, &json!("request_id_reused"))
    );
    // У токена свои номера запросов.
    let r = s.llm(&key, "POST", "/tasks", body.clone()).await;
    assert_eq!(r.status, 201);
    assert_ne!(id(&r), first);
    agent.expect_task(id(&r)).await;

    let group = json!({"group": "нет", "module": "exec", "action": "run", "request_id": "x"});
    assert_eq!(s.api("POST", "/tasks", group.clone()).await.status, 404);
    let groups = json!({"groups": ["нет"]});
    s.api("PATCH", &format!("/machines/{m}"), groups).await;
    let made = s.api("POST", "/tasks", group.clone()).await;
    assert_eq!(made.status, 201, "отказ не запоминается");
    let again = s.api("POST", "/tasks", group).await;
    assert_eq!((again.status, &again.body), (200, &made.body));
    agent
        .expect_task(made.body["tasks"][0].as_i64().unwrap())
        .await;

    s.db()
        .execute("UPDATE requests SET created_at = created_at - 86400", [])
        .unwrap();
    let r = s.api("POST", "/tasks", body.clone()).await;
    assert_eq!(r.status, 201, "через сутки это новый запрос");
    for bad in ["", &"я".repeat(65)] {
        body["request_id"] = bad.into();
        assert_eq!(s.api("POST", "/tasks", body.clone()).await.status, 400);
    }
}

fn agent_manifest(version: &str, target: &str, binary: &[u8]) -> (String, String) {
    let text = json!({"component": "agent", "name": "agent", "version": version, "api": 1,
        "target": target, "size": binary.len(), "sha256": sha(binary)})
    .to_string();
    let signature = homectl_manifest::sign(&SECRET, text.as_bytes());
    (text, signature)
}

const LINUX: &str = "x86_64-unknown-linux-musl";

async fn add_update(s: &Server, version: &str, target: &str, binary: &[u8]) -> Response {
    let (text, signature) = agent_manifest(version, target, binary);
    s.upload("/agent-updates", &text, Some(&signature), binary)
        .await
}

async fn fetch(agent: &mut Agent, sha256: &str) -> Vec<u8> {
    let get = AGENT_ID_BASE + 1;
    agent
        .json(json!({"t": "update_get", "id": get, "sha256": sha256}))
        .await;
    let (got, end) = agent.stream(get, 3).await;
    assert!(matches!(end, Control::UpdateEnd(e) if e.id == get));
    got
}

#[tokio::test]
async fn agent_updates() {
    let s = Server::new().await;
    let (text, signature) = agent_manifest("0.2.0", LINUX, b"agent-0.2.0");
    let upload = |text: String, signature: Option<String>| {
        let s = &s;
        async move {
            let r = s.upload(
                "/agent-updates",
                &text,
                signature.as_deref(),
                b"agent-0.2.0",
            );
            r.await.status
        }
    };
    assert_eq!(upload(text.clone(), None).await, 400, "без подписи нельзя");
    let forged = homectl_manifest::sign(&[1; 32], text.as_bytes());
    assert_eq!(upload(text.clone(), Some(forged)).await, 400);
    let module = manifest("files", "1.0.0", b"agent-0.2.0");
    let signed = homectl_manifest::sign(&SECRET, module.as_bytes());
    assert_eq!(upload(module, Some(signed)).await, 400, "это не агент");
    assert_eq!(upload(text, Some(signature)).await, 201);

    let (mut agent, _, m) = s.machine("pc").await;
    let path = format!("/machines/{m}/update");
    // Старая версия загружена позже, но предлагается новая.
    assert_eq!(add_update(&s, "0.1.5", LINUX, b"old").await.status, 201);
    assert_eq!(add_update(&s, "0.2.0", LINUX, b"other").await.status, 409);
    let windows = "x86_64-pc-windows-gnu";
    assert_eq!(add_update(&s, "9.0.0", windows, b"win").await.status, 201);
    let r = s.api("POST", &path, Value::Null).await;
    assert_eq!((r.status, &r.body["version"]), (202, &json!("0.2.0")));
    let Some(Control::UpdateOffer(offer)) = agent.recv().await else {
        panic!("нет предложения");
    };
    let m2 = homectl_manifest::Manifest::open_with(
        &homectl_manifest::public_key(&SECRET),
        offer.manifest.as_bytes(),
        &offer.signature.unwrap(),
        homectl_manifest::Component::Agent,
        "agent",
    )
    .unwrap();
    assert_eq!(fetch(&mut agent, &m2.sha256).await, b"agent-0.2.0");

    let list = s.api("GET", "/agent-updates", Value::Null).await.body;
    assert_eq!(list["updates"].as_array().unwrap().len(), 3);
    let r = s
        .api(
            "GET",
            &format!("/agent-updates/{LINUX}/download"),
            Value::Null,
        )
        .await;
    assert_eq!((r.status, &r.raw[..]), (200, &b"agent-0.2.0"[..]));
    let r = s
        .api(
            "GET",
            "/agent-updates/aarch64-unknown-linux-gnu/download",
            Value::Null,
        )
        .await;
    assert_eq!(r.status, 404);

    // Такая же и более новая версия обновления не получают.
    for version in ["0.2.0", "0.3.0"] {
        let (mut agent, key, m) = s.machine(version).await;
        drop(agent);
        agent = s.connect(&key).await;
        agent.hello_with(json!({"agent_version": version})).await;
        agent.assert_alive().await;
        let r = s
            .api("POST", &format!("/machines/{m}/update"), Value::Null)
            .await;
        assert_eq!(
            (r.status, &r.body["error"]["code"]),
            (409, &json!("up_to_date"))
        );
    }
    drop(agent);
    while s.machines().await[0]["online"] == true {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let r = s.api("POST", &path, Value::Null).await;
    assert_eq!(r.body["error"]["code"], "offline");
}

#[tokio::test]
async fn incompatible_agent_can_only_update() {
    let s = Server::new().await;
    let (key, m) = offline(&s, "pc").await;
    let task = id(&s.api("POST", "/tasks", queued(m)).await);
    let old = json!({"proto_min": 9, "proto_max": 9});
    // Предложить нечего: соединение закрывается.
    let mut agent = s.connect(&key).await;
    assert!(matches!(agent.hello_with(old.clone()).await, Control::Reject(r) if !r.update));
    agent.assert_closed().await;

    add_update(&s, "0.2.0", LINUX, b"new agent").await;
    let mut agent = s.connect(&key).await;
    assert!(matches!(agent.hello_with(old.clone()).await, Control::Reject(r) if r.update));
    let Some(Control::UpdateOffer(_)) = agent.recv().await else {
        panic!("нет предложения");
    };
    let list = s.machines().await;
    assert_eq!(
        (&list[0]["online"], &list[0]["needs_update"]),
        (&json!(false), &json!(true))
    );
    assert_eq!(last_update(&s).await["state"], "offered");
    // Такому агенту предложение приходит при каждом подключении: прошлый итог оно не стирает.
    agent
        .json(json!({"t": "error", "code": "update_refused", "ref": "download"}))
        .await;
    agent.assert_alive().await;
    let mut agent = s.connect(&key).await;
    agent.hello_with(old).await;
    assert!(matches!(agent.recv().await, Some(Control::UpdateOffer(_))));
    assert_eq!(last_update(&s).await["reason"], "download");
    // Задач такому агенту нет, и его сообщения о них ничего не меняют.
    let r = s
        .api(
            "POST",
            "/tasks",
            json!({"machine": m, "module": "exec", "action": "run"}),
        )
        .await;
    assert_eq!(r.body["state"], "expired");
    agent.done(task, Status::Ok).await;
    agent.assert_alive().await;
    assert_eq!(s.task(task).await["state"], "queued");
    assert_eq!(fetch(&mut agent, &sha(b"new agent")).await, b"new agent");

    s.api("DELETE", &format!("/machines/{m}"), Value::Null)
        .await;
    agent.assert_closed().await;
}

#[tokio::test]
async fn queue_goes_out_right_on_connect() {
    // Общий обход при таком сроке в тест не попадает.
    let s = Server::with(Timing {
        task_grace: Duration::from_secs(36_000),
        ..quick()
    })
    .await;
    let (key, m) = offline(&s, "pc").await;
    let task = id(&s.api("POST", "/tasks", queued(m)).await);
    let mut agent = s.connect(&key).await;
    agent.hello(None).await;
    agent.expect_task(task).await;
}

#[tokio::test]
async fn sent_before_crash_is_lost_not_repeated() {
    let s = Server::new().await;
    let (key, m) = offline(&s, "pc").await;
    let task = id(&s.api("POST", "/tasks", queued(m)).await);
    s.db()
        .execute("UPDATE tasks SET state = 'sent'", [])
        .unwrap();
    let s = s.restart(Limits::default()).await;
    assert_eq!(s.task(task).await["state"], "lost");
    let mut agent = s.connect(&key).await;
    agent.hello(None).await;
    agent.assert_alive().await;
}

#[tokio::test]
async fn sent_is_committed_before_sending() {
    let s = Server::with(Timing {
        task_grace: Duration::from_millis(300),
        ..quick()
    })
    .await;
    let (key, m) = offline(&s, "pc").await;
    let task = id(&s.api("POST", "/tasks", queued(m)).await);
    // Запись отметки удаётся, а вся транзакция нет: как при сбое питания или полном диске.
    let db = s.db();
    db.execute_batch(
        "CREATE TABLE parent (id INTEGER PRIMARY KEY);
         CREATE TABLE child (p REFERENCES parent(id) DEFERRABLE INITIALLY DEFERRED);
         CREATE TRIGGER late AFTER UPDATE OF state ON tasks WHEN new.state = 'sent'
         BEGIN INSERT INTO child VALUES (1); END",
    )
    .unwrap();
    let mut agent = s.connect(&key).await;
    agent.hello(None).await;
    s.wait_online("pc").await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    agent.assert_alive().await;
    assert_eq!(s.task(task).await["state"], "queued");
    db.execute_batch("DROP TRIGGER late").unwrap();
    agent.expect_task(task).await;
    agent.assert_alive().await;
}

#[tokio::test]
async fn tokens_leave_room_for_owner() {
    let s = Server::with(Timing {
        task_grace: Duration::from_millis(300),
        ..quick()
    })
    .await;
    let (machine_key, m) = offline(&s, "pc").await;
    let mut ids = Vec::new();
    // Предел общий для всех токенов.
    for _ in 0..2 {
        let (t, key) = s.new_token(&[m], &["*"]).await;
        s.mode(t, m, json!({"mode": "full"})).await;
        for _ in 0..20 {
            ids.push(id(&s.llm(&key, "POST", "/tasks", queued(m)).await));
        }
    }
    let mut agent = s.connect(&machine_key).await;
    agent.hello(None).await;
    for id in &ids[..32] {
        agent.expect_task(*id).await;
    }
    agent.assert_alive().await;
    assert_eq!(s.task(ids[32]).await["state"], "queued");
    let (t, key) = s.new_token(&[m], &["*"]).await;
    s.mode(t, m, json!({"mode": "full"})).await;
    let now = json!({"machine": m, "module": "exec", "action": "run"});
    let r = s.llm(&key, "POST", "/tasks", now.clone()).await;
    let refused = s.task(id(&r)).await;
    assert_eq!(refused["error"]["code"], "too_many_tasks");

    let mut shell = now;
    shell["action"] = "shell".into();
    let r = s.api("POST", "/tasks", shell).await;
    assert_eq!(r.body["state"], "sent");
    agent.expect_task(id(&r)).await;
    agent.done(ids[0], Status::Ok).await;
    agent.expect_task(ids[32]).await;
}

async fn last_update(s: &Server) -> Value {
    let mut update = s.machines().await[0]["update"].clone();
    if let Some(fields) = update.as_object_mut() {
        assert!(fields.remove("at").unwrap().as_i64().unwrap() > 1_700_000_000);
    }
    update
}

/// Ждёт события `machine`: оно приходит при каждой смене `update`.
async fn machine_event(events: &mut Ws) {
    use futures_util::StreamExt;
    let wait = async {
        loop {
            let message = events.next().await.unwrap().unwrap();
            if message.to_text().is_ok_and(|t| t.contains("\"machine\"")) {
                return;
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(5), wait)
        .await
        .expect("нет события machine");
}

#[tokio::test]
async fn result_of_update_is_shown() {
    let s = Server::new().await;
    add_update(&s, "0.2.0", LINUX, b"new agent").await;
    let (mut agent, key, m) = s.machine("pc").await;
    assert_eq!(last_update(&s).await, Value::Null);
    let error = |code: &str, about: &str| json!({"t": "error", "code": code, "ref": about});
    let state =
        |state: &str, reason: Value| json!({"version": "0.2.0", "state": state, "reason": reason});
    // Без предложения сообщения агента ничего не значат.
    agent.json(error("update_refused", "busy")).await;
    agent.json(error("update_failed", "0.2.0")).await;
    agent.assert_alive().await;
    assert_eq!(last_update(&s).await, Value::Null);

    let path = format!("/machines/{m}/update");
    let mut events = s.ws("/events").await.unwrap();
    let long = "x".repeat(5000);
    for (about, reason) in [("too_soon", "too_soon"), ("<b>", "other"), (&long, "other")] {
        s.api("POST", &path, Value::Null).await;
        machine_event(&mut events).await;
        assert_eq!(last_update(&s).await, state("offered", Value::Null));
        assert!(matches!(agent.recv().await, Some(Control::UpdateOffer(_))));
        agent.json(error("update_refused", "waiting")).await;
        agent.assert_alive().await;
        assert_eq!(last_update(&s).await, state("offered", Value::Null));
        agent.json(error("update_refused", about)).await;
        machine_event(&mut events).await;
        assert_eq!(last_update(&s).await, state("refused", reason.into()));
    }

    agent.json(error("update_refused", "busy")).await;
    agent.assert_alive().await;
    assert_eq!(last_update(&s).await["reason"], "other", "ответ уже был");

    // Новая программа подключилась, но испытание не прошла, и вернулась прежняя.
    s.api("POST", &path, Value::Null).await;
    drop(agent);
    let new = json!({"agent_version": "0.2.0"});
    let mut agent = s.connect(&key).await;
    agent.hello_with(new.clone()).await;
    assert_eq!(last_update(&s).await, state("done", Value::Null));
    let mut agent = s.connect(&key).await;
    agent.hello(None).await;
    agent.json(error("update_failed", "0.1.9")).await;
    agent.assert_alive().await;
    assert_eq!(last_update(&s).await, state("failed", Value::Null));
    agent.json(error("update_failed", "0.2.0")).await;
    agent.assert_alive().await;
    assert_eq!(last_update(&s).await, state("failed", Value::Null));

    // Чередуя итоги, машина не раздует вечный журнал, но состояние остаётся верным.
    for _ in 0..10 {
        let mut agent = s.connect(&key).await;
        agent.hello_with(new.clone()).await;
        assert_eq!(last_update(&s).await["state"], "done");
        agent.json(error("update_failed", "0.1.9")).await;
        agent.assert_alive().await;
        assert_eq!(last_update(&s).await["state"], "done", "чужая версия");
        agent.json(error("update_failed", "0.2.0")).await;
        agent.assert_alive().await;
        assert_eq!(last_update(&s).await["state"], "failed");
    }
    let audit = s.api("GET", "/audit?limit=100", Value::Null).await.body;
    let results: Vec<&Value> = audit["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["action"] == "machine.update_result")
        .collect();
    // Три отказа и восемь итогов последнего предложения.
    assert_eq!(results.len(), 3 + 8);
    assert_eq!(results[10]["detail"], state("refused", "too_soon".into()));
    assert_eq!(results[10]["machine"], m);

    // Новое предложение начинает счёт заново.
    let mut agent = s.connect(&key).await;
    agent.hello(None).await;
    s.wait_online("pc").await;
    s.api("POST", &path, Value::Null).await;
    assert_eq!(last_update(&s).await, state("offered", Value::Null));
    drop(agent);
    let mut agent = s.connect(&key).await;
    agent.hello_with(new).await;
    assert_eq!(last_update(&s).await["state"], "done");
}

#[tokio::test]
async fn lost_answers_about_update() {
    let s = Server::new().await;
    let binary = vec![7; 1024 * 1024];
    add_update(&s, "0.2.0", LINUX, &binary).await;
    let (mut agent, key, m) = s.machine("pc").await;
    let path = format!("/machines/{m}/update");
    let of = |version: &str| json!({"agent_version": version});
    let get = json!({"t": "update_get", "id": AGENT_ID_BASE + 1, "sha256": sha(&binary)});
    let state = |u: &Value| (u["state"].clone(), u["reason"].clone());
    let offered = (json!("offered"), Value::Null);
    let refused = (json!("refused"), json!("download"));

    // Загрузка не начиналась: ждём дальше.
    s.api("POST", &path, Value::Null).await;
    assert!(matches!(agent.recv().await, Some(Control::UpdateOffer(_))));
    let mut other = s.connect(&key).await;
    other.hello(None).await;
    assert_eq!(state(&last_update(&s).await), offered);
    agent.assert_closed().await;

    // Связь оборвалась посреди загрузки: дальше окна без `credit` сервер не шлёт.
    let mut agent = other;
    agent.json(get).await;
    assert!(matches!(agent.next().await, Some(In::Data(..))));
    drop(agent);
    let mut agent = s.connect(&key).await;
    agent.hello(None).await;
    assert_eq!(state(&last_update(&s).await), refused);

    // Новая попытка дошла до конца, и агент ждёт конца задач: переподключение ничего не значит.
    let mut events = s.ws("/events").await.unwrap();
    assert_eq!(fetch(&mut agent, &sha(&binary)).await, binary);
    machine_event(&mut events).await;
    for _ in 0..2 {
        agent = s.connect(&key).await;
        agent.hello(None).await;
        assert_eq!(state(&last_update(&s).await), offered);
    }

    // Испытание прервалось молча, и вернулась прежняя версия.
    let mut agent = s.connect(&key).await;
    agent.hello_with(of("0.2.0")).await;
    assert_eq!(last_update(&s).await["state"], "done");
    let mut agent = s.connect(&key).await;
    agent.hello(None).await;
    assert_eq!(last_update(&s).await["state"], "failed");
    // Версия новее предложенной неудачей не считается.
    for version in ["0.2.0", "0.3.0"] {
        let mut agent = s.connect(&key).await;
        agent.hello_with(of(version)).await;
        assert_eq!(last_update(&s).await["state"], "done", "{version}");
    }
}
