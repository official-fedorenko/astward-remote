//! Токены LLM, режимы, подтверждения, «Стоп», сценарии.
mod common;

use common::*;
use futures_util::future::{join, join_all};
use homectl_proto::{msg::Status, Control};
use homectl_server::{route_list, Timing};
use serde_json::{json, Value};
use std::{collections::BTreeSet, time::Duration};

fn run(machine: i64, cmd: &str) -> Value {
    json!({"machine": machine, "module": "exec", "action": "run", "args": {"cmd": cmd}})
}

fn code(r: &Response) -> (u16, &str) {
    (r.status, r.body["error"]["code"].as_str().unwrap_or(""))
}

fn state(r: &Response) -> (u16, &str) {
    (r.status, r.body["state"].as_str().unwrap_or(""))
}

fn id(r: &Response) -> i64 {
    r.body["id"].as_i64().expect("нет id")
}

async fn decide(s: &Server, task: i64, decision: &str) -> Response {
    let path = format!("/approvals/{task}");
    s.api("POST", &path, json!({"decision": decision})).await
}

async fn approvals(s: &Server) -> Value {
    s.api("GET", "/approvals", Value::Null).await.body
}

/// Какие задачи агент получил и какие ему велели отменить.
async fn received(agent: &mut Agent) -> (BTreeSet<u64>, BTreeSet<u64>) {
    let (mut tasks, mut cancels) = (BTreeSet::new(), BTreeSet::new());
    agent.json(json!({"t": "ping", "seq": 5})).await;
    let mut again = true;
    loop {
        match agent.recv().await.expect("соединение закрыто") {
            Control::Task(t) => assert!(tasks.insert(t.id), "задача {} пришла дважды", t.id),
            Control::Cancel(c) => {
                cancels.insert(c.id);
            }
            // Первый ответ мог обогнать команды, которые сервер уже поставил в очередь соединения.
            Control::Pong(_) if again => {
                again = false;
                tokio::time::sleep(Duration::from_millis(100)).await;
                agent.json(json!({"t": "ping", "seq": 6})).await;
            }
            Control::Pong(_) => return (tasks, cancels),
            other => panic!("{other:?}"),
        }
    }
}

#[tokio::test]
async fn every_route_is_closed_unless_opened() {
    let s = Server::new().await;
    let (mut agent, _, machine) = s.machine("pc").await;
    let (_, token) = s.new_token(&[machine], &["*"]).await;
    let mut open = Vec::new();
    for (method, path, shared) in route_list() {
        let real = path
            .replace("{id}", "1")
            .replace("{machine}", "1")
            .replace("{token}", "1")
            .replace("{name}", "x")
            .replace("{target}", "x86_64-unknown-linux-gnu");
        let r = s.llm(&token, method.as_str(), &real, Value::Null).await;
        if shared {
            open.push(format!("{method} {path}"));
            assert!(
                ![401, 403].contains(&r.status),
                "{method} {path}: {}",
                r.status
            );
            let r = s.llm("hcl_нет", method.as_str(), &real, Value::Null).await;
            assert_eq!(r.status, 401, "{method} {path}");
        } else {
            assert_eq!(code(&r), (403, "panel_only"), "{method} {path}");
        }
        // Без входа закрыто всё.
        let bare = format!("/api/v1{real}");
        let r = http(s.run.panel_addr, method.as_str(), &bare, &[], "").await;
        assert_eq!(r.status, 401, "{method} {path}");
        let bearer = format!("Bearer {token}");
        let both = [("Authorization", bearer.as_str())];
        let r = s.send(method.as_str(), &real, &both, b"").await;
        assert!(
            [400, 403].contains(&r.status),
            "{method} {path}: cookie и Bearer"
        );
    }
    open.sort();
    assert_eq!(
        open,
        [
            "DELETE /tasks/{id}",
            "GET /machines",
            "GET /modules",
            "GET /tasks",
            "GET /tasks/{id}",
            "GET /tasks/{id}/artifacts/{name}",
            "GET /tasks/{id}/input",
            "POST /tasks",
            "PUT /tasks/{id}/input",
        ]
    );
    let r = s.llm(&token, "GET", "/unknown", Value::Null).await;
    assert_eq!(r.status, 404);
    // Обход ничего не изменил.
    agent.assert_alive().await;
    assert_eq!(s.api("GET", "/machines", Value::Null).await.status, 200);
}

#[tokio::test]
async fn token_sees_only_its_own() {
    let s = Server::new().await;
    let (mut a, _, ma) = s.machine("a").await;
    let (mut b, _, mb) = s.machine("b").await;
    for m in [ma, mb] {
        let groups = json!({"groups": ["дом"]});
        s.api("PATCH", &format!("/machines/{m}"), groups).await;
    }
    let (one, first) = s.new_token(&[ma], &["*"]).await;
    let (_, second) = s.new_token(&[ma, mb], &["exec.run"]).await;
    s.mode(one, ma, json!({"mode": "full"})).await;

    let list = s.llm(&first, "GET", "/machines", Value::Null).await.body;
    let names: Vec<&str> = list["machines"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["a"]);
    let r = s.llm(&first, "POST", "/tasks", run(mb, "x")).await;
    assert_eq!(code(&r), (404, "not_found"));

    let group = json!({"group": "дом", "module": "exec", "action": "run"});
    let r = s.llm(&first, "POST", "/tasks", group).await;
    let mine = r.body["tasks"][0].as_i64().unwrap();
    assert_eq!(r.body["tasks"].as_array().unwrap().len(), 1);
    a.expect_task(mine).await;
    b.assert_alive().await;

    let owners = s.run_task(ma).await;
    a.expect_task(owners).await;
    for (token, task) in [(&first, owners), (&second, mine)] {
        for (method, path) in [
            ("GET", format!("/tasks/{task}")),
            ("DELETE", format!("/tasks/{task}")),
            ("GET", format!("/tasks/{task}/input")),
            ("GET", format!("/tasks/{task}/artifacts/x")),
        ] {
            let r = s.llm(token, method, &path, Value::Null).await;
            assert_eq!(code(&r), (404, "not_found"), "{method} {path}");
        }
        let r = s.llm(token, "GET", "/tasks", Value::Null).await;
        let ids = r.body["tasks"].as_array().unwrap();
        assert!(ids.iter().all(|t| t["id"] != task));
    }
    a.assert_alive().await;
    let r = s
        .llm(&first, "GET", &format!("/tasks/{mine}"), Value::Null)
        .await;
    assert_eq!(state(&r), (200, "sent"));

    // Чего нет в списке действий, то запрещено, а core доступен только wol.
    let list = json!({"machine": ma, "module": "files", "action": "read"});
    let r = s.llm(&second, "POST", "/tasks", list).await;
    assert_eq!(code(&r), (403, "denied"));
    for action in ["uninstall", "reconfigure"] {
        let body = json!({"machine": ma, "module": "core", "action": action});
        let r = s.llm(&first, "POST", "/tasks", body).await;
        assert_eq!(code(&r), (403, "denied"));
    }
    let body = json!({"machine": ma, "module": "exec", "action": "shell"});
    let r = s.llm(&first, "POST", "/tasks", body).await;
    assert_eq!(code(&r), (403, "denied"));
    a.assert_alive().await;
}

#[tokio::test]
async fn requests_are_rate_limited_per_token() {
    let s = Server::new().await;
    let (_, first) = s.new_token(&[], &[]).await;
    let (_, second) = s.new_token(&[], &[]).await;
    let mut limited = 0;
    for _ in 0..10 {
        let burst = (0..50).map(|_| s.llm(&first, "GET", "/tasks", Value::Null));
        let answers = join_all(burst).await;
        limited += answers.iter().filter(|r| r.status == 429).count();
        if limited > 0 {
            break;
        }
    }
    assert!(limited > 0);
    let r = s.llm(&second, "GET", "/tasks", Value::Null).await;
    assert_eq!(r.status, 200);
    assert_eq!(s.api("GET", "/tasks", Value::Null).await.status, 200);
}

#[tokio::test]
async fn approvals_once_always_and_for_a_while() {
    let s = Server::new().await;
    let (mut agent, _, m) = s.machine("pc").await;
    let (token, key) = s.new_token(&[m], &["*"]).await;
    let ask = |cmd: &'static str| s.llm(&key, "POST", "/tasks", run(m, cmd));

    let r = ask("a").await;
    assert_eq!(state(&r), (202, "pending_approval"));
    let first = id(&r);
    let all = approvals(&s).await;
    let one = &all["approvals"][0];
    assert_eq!(
        (&one["id"], &one["token"], &one["machine"], &one["input"]),
        (&json!(first), &json!(token), &json!(m), &Value::Null)
    );
    assert_eq!(one["args"], json!({"cmd": "a"}));
    agent.assert_alive().await;
    assert_eq!(decide(&s, first, "maybe").await.status, 400);
    assert_eq!(decide(&s, 999, "once").await.status, 404);

    // Два нажатия сразу: принято ровно одно, задача ушла один раз.
    let (x, y) = join(decide(&s, first, "once"), decide(&s, first, "once")).await;
    let mut both = [x.status, y.status];
    both.sort();
    assert_eq!(both, [200, 409]);
    agent.expect_task(first).await;
    agent.assert_alive().await;

    // «Один раз» ничего не запоминает.
    let second = id(&ask("a").await);
    assert_eq!(decide(&s, second, "deny").await.status, 200);
    let t = s.task(second).await;
    assert_eq!(
        (&t["state"], &t["error"]["code"]),
        (&json!("denied"), &json!("denied"))
    );
    let late = decide(&s, second, "always").await;
    assert_eq!(late.status, 409);
    assert_eq!(
        approvals(&s).await["rules"],
        json!([]),
        "опоздавшее «всегда»"
    );

    // «Всегда» не зависит от порядка ключей, но зависит от всего остального.
    let args = |text: &str| -> Value {
        let mut body = run(m, "");
        body["args"] = serde_json::from_str(text).unwrap();
        body
    };
    let r = s
        .llm(&key, "POST", "/tasks", args(r#"{"cmd":"b","n":1}"#))
        .await;
    decide(&s, id(&r), "always").await;
    agent.expect_task(id(&r)).await;
    let r = s
        .llm(&key, "POST", "/tasks", args(r#"{"n":1,"cmd":"b"}"#))
        .await;
    assert_eq!(state(&r), (201, "sent"));
    agent.expect_task(id(&r)).await;
    let r = s
        .llm(&key, "POST", "/tasks", args(r#"{"n":2,"cmd":"b"}"#))
        .await;
    assert_eq!(state(&r), (202, "pending_approval"));
    let mut system = args(r#"{"cmd":"b","n":1}"#);
    system["run_as"] = "system".into();
    let r = s.llm(&key, "POST", "/tasks", system).await;
    assert_eq!(state(&r), (202, "pending_approval"));
    let rules = approvals(&s).await["rules"].clone();
    assert_eq!(rules.as_array().unwrap().len(), 1);
    let rule = format!("/approvals/rules/{}", rules[0]["id"]);
    assert_eq!(s.api("DELETE", &rule, Value::Null).await.status, 200);
    assert_eq!(s.api("DELETE", &rule, Value::Null).await.status, 404);
    let r = s
        .llm(&key, "POST", "/tasks", args(r#"{"cmd":"b","n":1}"#))
        .await;
    assert_eq!(state(&r), (202, "pending_approval"));

    // «15 минут» отпускает и остальные ждущие запросы этой пары.
    let waiting = approvals(&s).await["approvals"].as_array().unwrap().len();
    assert_eq!(waiting, 3);
    decide(&s, id(&r), "15m").await;
    assert_eq!(received(&mut agent).await.0.len(), 3);
    assert_eq!(approvals(&s).await["approvals"], json!([]));
    assert_eq!(state(&ask("c").await), (201, "sent"));
    let grant = format!("/approvals/grants/{token}/{m}");
    assert_eq!(s.api("DELETE", &grant, Value::Null).await.status, 200);
    assert_eq!(state(&ask("d").await), (202, "pending_approval"));
}

#[tokio::test]
async fn silence_is_a_refusal() {
    let s = Server::with(Timing {
        task_grace: Duration::from_millis(300),
        ..quick()
    })
    .await;
    let (mut agent, _, m) = s.machine("pc").await;
    let (_, key) = s.new_token(&[m], &["*"]).await;
    let task = id(&s.llm(&key, "POST", "/tasks", run(m, "x")).await);
    let left: i64 = s
        .db()
        .query_row(
            "SELECT approval_until - created_at FROM tasks WHERE id = ?",
            [task],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(left, 600);
    s.db()
        .execute("UPDATE tasks SET approval_until = 1", [])
        .unwrap();
    let t = s.wait_state(task, "expired").await;
    assert_eq!(t["error"]["code"], "not_approved");
    assert_eq!(decide(&s, task, "once").await.status, 409);
    agent.assert_alive().await;
}

#[tokio::test]
async fn modes_from_panel() {
    let s = Server::new().await;
    let (mut agent, m) = with_files(&s, true).await;
    let (t, key) = s.new_token(&[m], &["*"]).await;
    let read = json!({"machine": m, "module": "files", "action": "read"});
    let path = format!("/tokens/{t}/modes/{m}");
    for bad in [
        json!({"mode": "ask", "ttl_s": 5}),
        json!({"mode": "full", "ttl_s": 0}),
        json!({"mode": "all"}),
    ] {
        assert_eq!(s.api("PUT", &path, bad).await.status, 400);
    }
    let foreign = format!("/tokens/{t}/modes/99");
    let r = s.api("PUT", &foreign, json!({"mode": "ask"})).await;
    assert_eq!(r.status, 404);

    for (mode, safe, dangerous) in [
        ("off", 403, 403),
        ("readonly", 201, 403),
        ("ask", 201, 202),
        ("scripts", 201, 202),
        ("full", 201, 201),
    ] {
        s.mode(t, m, json!({"mode": mode})).await;
        let r = s.llm(&key, "POST", "/tasks", read.clone()).await;
        assert_eq!(r.status, safe, "{mode}");
        let r = s.llm(&key, "POST", "/tasks", run(m, "x")).await;
        assert_eq!(r.status, dangerous, "{mode}");
    }
    let shown = s.api("GET", "/tokens", Value::Null).await.body;
    let mode = &shown["tokens"][0]["modes"][0];
    assert_eq!(
        (&mode["machine"], &mode["mode"]),
        (&json!(m), &json!("full"))
    );
    let now: i64 = s
        .db()
        .query_row("SELECT CAST(strftime('%s') AS INTEGER)", [], |r| r.get(0))
        .unwrap();
    let left = mode["expires_at"].as_i64().unwrap() - now;
    assert!((3500..=3600).contains(&left), "по умолчанию час");
    s.mode(t, m, json!({"mode": "full", "ttl_s": null})).await;
    let shown = s.api("GET", "/tokens", Value::Null).await.body;
    assert_eq!(shown["tokens"][0]["modes"][0]["expires_at"], Value::Null);
    received(&mut agent).await;
}

#[tokio::test]
async fn file_is_approved_by_content() {
    let s = Server::new().await;
    let (mut agent, m) = with_files(&s, true).await;
    let (t, key) = s.new_token(&[m], &["files.write"]).await;
    let new = || {
        let body = json!({"machine": m, "module": "files", "action": "write",
                          "args": {"path": "/x"}, "input": {"size": 5}});
        s.llm(&key, "POST", "/tasks", body)
    };
    let put = |task: i64, bytes: &'static [u8]| {
        let auth = format!("Bearer {key}");
        let path = format!("/api/v1/tasks/{task}/input");
        let addr = s.run.panel_addr;
        async move {
            let headers = [
                ("Authorization", auth.as_str()),
                ("Content-Range", "bytes 0-4/5"),
            ];
            http_bytes(addr, "PUT", &path, &headers, bytes).await
        }
    };
    let r = new().await;
    assert_eq!(state(&r), (201, "awaiting_input"));
    let first = id(&r);
    assert_eq!(approvals(&s).await["approvals"], json!([]), "файла ещё нет");
    assert_eq!(
        state(&put(first, b"hello").await),
        (200, "pending_approval")
    );
    let all = approvals(&s).await;
    assert_eq!(
        all["approvals"][0]["input"],
        json!({"size": 5, "sha256": sha(b"hello")})
    );
    decide(&s, first, "always").await;
    agent.expect_task(first).await;

    let same = id(&new().await);
    assert_eq!(state(&put(same, b"hello").await), (200, "sent"));
    agent.expect_task(same).await;
    let other = id(&new().await);
    assert_eq!(
        state(&put(other, b"HELLO").await),
        (200, "pending_approval")
    );

    // Права пропали, пока файл загружался.
    let late = id(&new().await);
    s.mode(t, m, json!({"mode": "off"})).await;
    assert_eq!(s.task(late).await["state"], "denied");
    assert_eq!(s.task(other).await["state"], "denied");
    assert_eq!(put(late, b"hello").await.status, 409);
    agent.assert_alive().await;
}

/// После «Стоп» или удаления токена у агента нет ни одной задачи LLM без отмены, а в очереди
/// и на подтверждении не осталось того, что могло бы уйти.
async fn nothing_escaped(s: &Server, agent: &mut Agent) {
    let (tasks, cancels) = received(agent).await;
    assert_eq!(tasks, cancels);
    let queued: i64 = s
        .db()
        .query_row(
            "SELECT count(*) FROM tasks WHERE state IN ('queued','awaiting_input')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(queued, 0);
}

#[tokio::test]
async fn stop_races_with_creation() {
    for deletion in [false, true] {
        let s = Server::new().await;
        let (mut agent, _, m) = s.machine("pc").await;
        let (t, key) = s.new_token(&[m], &["*"]).await;
        s.mode(t, m, json!({"mode": "full"})).await;
        let create = |i: u64| {
            let (s, key) = (&s, &key);
            async move {
                tokio::time::sleep(Duration::from_millis(i / 4)).await;
                s.llm(key, "POST", "/tasks", run(m, "x")).await
            }
        };
        let stop = async {
            tokio::time::sleep(Duration::from_millis(5)).await;
            if deletion {
                let path = format!("/tokens/{t}");
                s.api("DELETE", &path, Value::Null).await
            } else {
                s.api("POST", "/llm/stop", Value::Null).await
            }
        };
        let (made, stopped) = join(join_all((0..50).map(create)), stop).await;
        assert_eq!(stopped.status, 200);
        nothing_escaped(&s, &mut agent).await;
        for r in &made {
            let late: &[u16] = if deletion { &[401, 403, 404] } else { &[202] };
            assert!(r.status == 201 || late.contains(&r.status), "{}", r.status);
        }
    }
}

#[tokio::test]
async fn stop_races_with_approval_and_delivery() {
    let s = Server::new().await;
    let (mut agent, key_pair, m) = s.machine("pc").await;
    let (t, key) = s.new_token(&[m], &["*"]).await;
    let mut waiting = Vec::new();
    for _ in 0..30 {
        waiting.push(id(&s.llm(&key, "POST", "/tasks", run(m, "x")).await));
    }
    let stop = s.api("POST", "/llm/stop", Value::Null);
    let approve = join_all(waiting.iter().map(|w| decide(&s, *w, "once")));
    let (answers, _) = join(approve, stop).await;
    assert!(answers.iter().all(|r| [200, 409].contains(&r.status)));
    nothing_escaped(&s, &mut agent).await;
    assert_eq!(approvals(&s).await["approvals"], json!([]));

    // Очередь уходит на машину в тот же миг, когда нажат «Стоп».
    drop(agent);
    while s.machines().await[0]["online"] == true {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    s.mode(t, m, json!({"mode": "full"})).await;
    let mut body = run(m, "x");
    body["ttl_s"] = 60.into();
    for _ in 0..30 {
        let r = s.llm(&key, "POST", "/tasks", body.clone()).await;
        assert_eq!(state(&r), (201, "queued"));
    }
    let arrive = async {
        let mut agent = s.connect(&key_pair).await;
        assert!(matches!(agent.hello(None).await, Control::Welcome(_)));
        agent
    };
    let (mut agent, _) = join(arrive, s.api("POST", "/llm/stop", Value::Null)).await;
    s.wait_online("pc").await;
    nothing_escaped(&s, &mut agent).await;
}

#[tokio::test]
async fn stop_takes_back_full_and_grants_only() {
    let s = Server::new().await;
    let (mut a, _, ma) = s.machine("a").await;
    let (_b, _, mb) = s.machine("b").await;
    let (_c, _, mc) = s.machine("c").await;
    let (t, key) = s.new_token(&[ma, mb, mc], &["*"]).await;
    s.mode(t, ma, json!({"mode": "full", "ttl_s": null})).await;
    s.mode(t, mb, json!({"mode": "off"})).await;
    let r = s.llm(&key, "POST", "/tasks", run(mc, "x")).await;
    decide(&s, id(&r), "15m").await;
    let owners = s.run_task(ma).await;
    a.expect_task(owners).await;
    s.api("POST", "/llm/stop", Value::Null).await;
    a.assert_alive().await;
    assert_eq!(
        s.task(owners).await["state"],
        "sent",
        "задача владельца цела"
    );
    for (m, status) in [(ma, 202), (mb, 403), (mc, 202)] {
        let r = s.llm(&key, "POST", "/tasks", run(m, "x")).await;
        assert_eq!(r.status, status);
    }
    assert_eq!(approvals(&s).await["grants"], json!([]));
}

#[tokio::test]
async fn deleted_token_takes_its_tasks_along() {
    let s = Server::new().await;
    let (mut agent, _, m) = s.machine("pc").await;
    let (t, key) = s.new_token(&[m], &["*"]).await;
    let waiting = id(&s.llm(&key, "POST", "/tasks", run(m, "x")).await);
    let r = s.api("DELETE", &format!("/tokens/{t}"), Value::Null).await;
    assert_eq!(r.status, 200);
    assert_eq!(s.task(waiting).await["state"], "cancelled");
    assert_eq!(decide(&s, waiting, "once").await.status, 409);
    let r = s.llm(&key, "GET", "/machines", Value::Null).await;
    assert_eq!(r.status, 401);
    agent.assert_alive().await;
}

#[tokio::test]
async fn rights_are_checked_again_on_delivery() {
    let s = Server::new().await;
    let (agent, key_pair, m) = s.machine("pc").await;
    drop(agent);
    while s.machines().await[0]["online"] == true {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let mut body = run(m, "x");
    body["ttl_s"] = 600.into();
    let mut tokens = Vec::new();
    for _ in 0..3 {
        let (t, key) = s.new_token(&[m], &["*"]).await;
        s.mode(t, m, json!({"mode": "full"})).await;
        let r = s.llm(&key, "POST", "/tasks", body.clone()).await;
        assert_eq!(state(&r), (201, "queued"));
        tokens.push((t, key, id(&r)));
    }
    let [(faded, _, faded_task), (_, _, good), (gone, _, gone_task)] = &tokens[..] else {
        unreachable!()
    };
    // Срок `full` у первого вышел, третьего нет, второй в силе.
    let db = s.db();
    db.execute(
        "UPDATE modes SET expires_at = 1 WHERE token_id = ?",
        [faded],
    )
    .unwrap();
    db.execute("DELETE FROM tokens WHERE id = ?", [gone])
        .unwrap();
    // Подтверждённая «один раз» отправится и в режиме `ask`, но не в `off`.
    let mut once = Vec::new();
    for mode in ["ask", "off"] {
        let (t, key) = s.new_token(&[m], &["*"]).await;
        let task = id(&s.llm(&key, "POST", "/tasks", body.clone()).await);
        assert_eq!(decide(&s, task, "once").await.status, 200);
        assert_eq!(s.task(task).await["state"], "queued");
        db.execute(
            "INSERT INTO modes (token_id, machine_id, mode) VALUES (?, ?, ?)",
            rusqlite::params![t, m, mode],
        )
        .unwrap();
        once.push(task);
    }

    let mut agent = s.connect(&key_pair).await;
    agent.hello(None).await;
    s.wait_online("pc").await;
    let (got, _) = received(&mut agent).await;
    assert_eq!(got, BTreeSet::from([*good as u64, once[0] as u64]));
    assert_eq!(s.task(*faded_task).await["state"], "pending_approval");
    assert_eq!(s.task(*gone_task).await["state"], "denied");
    assert_eq!(s.task(once[1]).await["state"], "denied");
    decide(&s, *faded_task, "once").await;
    agent.expect_task(*faded_task).await;
}

#[tokio::test]
async fn scripts() {
    let s = Server::new().await;
    let (mut agent, _, m) = s.machine("pc").await;
    let (_other, _, foreign) = s.machine("other").await;
    let script = |cmd: &str| {
        json!({"name": "Резервная копия", "module": "exec", "action": "run",
               "args": {"cmd": cmd}, "run_as": "system", "machines": [m]})
    };
    let mut shell = script("x");
    shell["action"] = "shell".into();
    assert_eq!(s.api("POST", "/scripts", shell).await.status, 400);
    let r = s.api("POST", "/scripts", script("backup")).await;
    assert_eq!(r.status, 201, "{}", r.body);
    let sid = id(&r);
    let list = s.api("GET", "/scripts", Value::Null).await.body;
    assert_eq!(list["scripts"][0]["args"], json!({"cmd": "backup"}));

    let start = |machine: i64| json!({"machine": machine, "script_id": sid});
    let r = s.api("POST", "/tasks", start(m)).await;
    assert_eq!(state(&r), (201, "sent"));
    match agent.recv().await {
        Some(Control::Task(t)) => {
            assert_eq!(t.args, json!({"cmd": "backup"}));
            assert_eq!(t.run_as, homectl_proto::msg::RunAsWire::System);
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(s.api("POST", "/tasks", start(foreign)).await.status, 400);

    let (t, key) = s.new_token(&[m], &["*"]).await;
    let r = s.llm(&key, "POST", "/tasks", start(m)).await;
    assert_eq!(state(&r), (202, "pending_approval"), "режим ask");
    s.mode(t, m, json!({"mode": "scripts"})).await;
    let sent = received(&mut agent).await.0;
    assert_eq!(
        sent,
        BTreeSet::from([id(&r) as u64]),
        "новый режим его разрешил"
    );
    let r = s.llm(&key, "POST", "/tasks", start(m)).await;
    assert_eq!(state(&r), (201, "sent"));
    agent.expect_task(id(&r)).await;
    // То же самое, но не сценарием.
    let mut same = run(m, "backup");
    same["run_as"] = "system".into();
    let r = s.llm(&key, "POST", "/tasks", same).await;
    assert_eq!(state(&r), (202, "pending_approval"));
    let mut with_args = start(m);
    with_args["args"] = json!({"cmd": "rm"});
    assert_eq!(s.llm(&key, "POST", "/tasks", with_args).await.status, 400);

    let path = format!("/scripts/{sid}");
    assert_eq!(s.api("PUT", &path, script("новое")).await.status, 200);
    assert_eq!(s.api("DELETE", &path, Value::Null).await.status, 200);
    assert_eq!(s.api("DELETE", &path, Value::Null).await.status, 404);
    assert_eq!(s.api("PUT", &path, script("x")).await.status, 404);
    assert_eq!(s.llm(&key, "POST", "/tasks", start(m)).await.status, 404);
}

#[tokio::test]
async fn everything_is_in_the_audit() {
    let s = Server::new().await;
    let (mut agent, _, m) = s.machine("pc").await;
    let (t, key) = s.new_token(&[m], &["*"]).await;
    let task = id(&s.llm(&key, "POST", "/tasks", run(m, "секретно")).await);
    decide(&s, task, "once").await;
    agent.expect_task(task).await;
    agent.done(task, Status::Ok).await;
    s.wait_state(task, "ok").await;
    s.mode(t, m, json!({"mode": "readonly"})).await;
    s.llm(&key, "POST", "/tasks", run(m, "x")).await;
    s.api("POST", "/llm/stop", Value::Null).await;
    s.api("DELETE", &format!("/tokens/{t}"), Value::Null).await;

    let audit = s.api("GET", "/audit", Value::Null).await;
    let entries = audit.body["entries"].as_array().unwrap();
    let of = |action: &str| {
        entries
            .iter()
            .find(|e| e["action"] == action)
            .unwrap_or_else(|| panic!("нет {action}"))
    };
    let created = of("task.create");
    assert_eq!(created["actor"], format!("token:{t} claude"));
    assert_eq!(
        (&created["machine"], &created["task"]),
        (&json!(m), &json!(task))
    );
    assert!(created["ip"].is_string() && created["detail"]["args"].is_string());
    assert_eq!(of("llm.decision")["detail"]["decision"], "once");
    assert_eq!(of("llm.decision")["actor"], "panel");
    assert_eq!(of("task.finish")["detail"]["state"], "ok");
    assert_eq!(of("llm.mode")["detail"]["mode"], "readonly");
    assert_eq!(of("task.refused")["actor"], format!("token:{t} claude"));
    for action in ["token.create", "task.send", "llm.stop", "token.delete"] {
        of(action);
    }
    // Самого токена нет ни в журнале, ни в базе.
    let raw = String::from_utf8_lossy(&audit.raw).into_owned();
    assert!(!raw.contains(&key[4..]));
    for file in ["homectl.db", "homectl.db-wal"] {
        let bytes = std::fs::read(s.dir.0.join(file)).unwrap_or_default();
        let secret = &key.as_bytes()[4..];
        assert!(!bytes.windows(secret.len()).any(|w| w == secret));
    }
}

#[tokio::test]
async fn daily_limit() {
    let s = Server::new().await;
    let (mut agent, _, m) = s.machine("pc").await;
    let (t, key) = s.new_token(&[m], &["exec.run"]).await;
    let (_, other) = s.new_token(&[m], &["exec.run"]).await;
    s.mode(t, m, json!({"mode": "full"})).await;
    let mut body = run(m, "x");
    body["request_id"] = "раз".into();
    let r = s.llm(&key, "POST", "/tasks", body.clone()).await;
    agent.expect_task(id(&r)).await;
    // Отказ тоже пишется в журнал, поэтому тоже считается.
    let mut denied = run(m, "x");
    denied["action"] = "kill".into();
    let r = s.llm(&key, "POST", "/tasks", denied.clone()).await;
    assert_eq!(code(&r), (403, "denied"));
    let db = s.db();
    let used = || -> (i64, i64) {
        let sql = "SELECT tasks, bytes FROM usage WHERE token_id = ?";
        db.query_row(sql, [t], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
    };
    let (tasks, bytes) = used();
    assert_eq!(tasks, 2);
    agent
        .data(
            id(&s.llm(&key, "POST", "/tasks", body.clone()).await),
            1,
            b"0123456789",
        )
        .await;
    let first = s.llm(&key, "GET", "/tasks", Value::Null).await.body["tasks"][0]["id"]
        .as_i64()
        .unwrap();
    agent.done(first, Status::Ok).await;
    s.wait_state(first, "ok").await;
    assert_eq!(used(), (2, bytes + 10), "вывод тоже считается");

    let audited = || -> i64 {
        let sql = "SELECT count(*) FROM audit";
        db.query_row(sql, [], |r| r.get(0)).unwrap()
    };
    for (tasks, bytes) in [(3000, 0), (0, 512 << 20)] {
        db.execute("UPDATE usage SET tasks = ?, bytes = ?", [tasks, bytes])
            .unwrap();
        let before = audited();
        for body in [run(m, "x"), denied.clone()] {
            let r = s.llm(&key, "POST", "/tasks", body).await;
            assert_eq!(code(&r), (429, "daily_limit"));
        }
        assert_eq!(audited(), before);
    }
    let r = s.llm(&key, "POST", "/tasks", body).await;
    assert_eq!((r.status, id(&r)), (200, first), "повтор ничего не создаёт");
    let r = s.llm(&other, "POST", "/tasks", run(m, "x")).await;
    assert_eq!(r.status, 202, "у каждого токена свой предел");
    agent.expect_task(s.run_task(m).await).await;

    // Последняя задача суток ещё проходит.
    db.execute("UPDATE usage SET tasks = 2999, bytes = 0", [])
        .unwrap();
    let r = s.llm(&key, "POST", "/tasks", run(m, "x")).await;
    assert_eq!(r.status, 201);
    db.execute("UPDATE usage SET day = day - 1, tasks = 3000", [])
        .unwrap();
    let r = s.llm(&key, "POST", "/tasks", run(m, "x")).await;
    assert_eq!(r.status, 201, "новые сутки");
}

#[tokio::test]
async fn history_of_token_is_bounded() {
    let s = Server::new().await;
    let (mut agent, _, m) = s.machine("pc").await;
    let (t, key) = s.new_token(&[m], &["*"]).await;
    s.mode(t, m, json!({"mode": "full"})).await;
    let owners = s.run_task(m).await;
    agent.expect_task(owners).await;
    agent.done(owners, Status::Ok).await;
    s.wait_state(owners, "ok").await;
    // Ещё идёт; долгая; четыре коротких.
    let mut ids = Vec::new();
    for _ in 0..6 {
        let task = id(&s.llm(&key, "POST", "/tasks", run(m, "x")).await);
        agent.expect_task(task).await;
        ids.push(task);
    }
    let db = s.db();
    let left = || -> Vec<i64> {
        db.prepare("SELECT id FROM tasks ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    db.execute("UPDATE tasks SET bytes = 100 << 20", [])
        .unwrap();
    db.execute("UPDATE tasks SET bytes = 900 << 20 WHERE id = ?", [owners])
        .unwrap();
    // Закончены раньше последней, но в другом порядке: старше всех ids[4].
    for (i, ago) in [(2, 7200), (3, 7100), (4, 7300), (5, 600)] {
        agent.done(ids[i], Status::Ok).await;
        s.wait_state(ids[i], "ok").await;
        db.execute(
            "UPDATE tasks SET finished_at = finished_at - ? WHERE id = ?",
            [ago, ids[i]],
        )
        .unwrap();
    }
    let all: Vec<i64> = [owners].iter().chain(&ids).copied().collect();
    let without = |gone: &[usize]| -> Vec<i64> {
        let gone: Vec<i64> = gone.iter().map(|i| ids[*i]).collect();
        all.iter().copied().filter(|i| !gone.contains(i)).collect()
    };
    assert_eq!(left(), without(&[2, 4]), "предел перешли раньше");

    // У долгой номер меньше, но закончилась она последней.
    agent.done(ids[1], Status::Ok).await;
    s.wait_state(ids[1], "ok").await;
    assert_eq!(left(), without(&[2, 3, 4]));

    // Свежее не удаляется, даже если не помещается; через час его уберёт общая уборка.
    db.execute("UPDATE tasks SET bytes = 200 << 20 WHERE id = ?", [ids[1]])
        .unwrap();
    let last = id(&s.llm(&key, "POST", "/tasks", run(m, "x")).await);
    agent.expect_task(last).await;
    agent.done(last, Status::Ok).await;
    s.wait_state(last, "ok").await;
    assert_eq!(left().len(), without(&[2, 3, 4]).len() + 1);
    db.execute("UPDATE tasks SET finished_at = finished_at - 3000", [])
        .unwrap();
    // Без незаконченных: их потеря при запуске тоже обрезала бы историю.
    db.execute(
        "UPDATE tasks SET state = 'ok', finished_at = CAST(strftime('%s') AS INTEGER)
         WHERE finished_at IS NULL",
        [],
    )
    .unwrap();
    let s = s.restart(Default::default()).await;
    for _ in 0..200 {
        if left().len() == 4 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // ids[5] закончена час назад.
    assert_eq!(left(), [owners, ids[0], ids[1], last]);
    let kept: i64 = s
        .db()
        .query_row(
            "SELECT count(*) FROM audit WHERE task_id = ?",
            [ids[2]],
            |r| r.get(0),
        )
        .unwrap();
    assert!(kept >= 3, "журнал остаётся");
}

#[tokio::test]
async fn tokens_take_half_of_file_space() {
    let limits = homectl_server::Limits {
        file: 1000,
        total: 2000,
        ..Default::default()
    };
    let s = Server::limited(quick(), limits).await.signed_in().await;
    let (mut agent, m) = with_files(&s, true).await;
    let (_, first) = s.new_token(&[m], &["*"]).await;
    let (t, second) = s.new_token(&[m], &["*"]).await;
    let write = |size: u64| {
        json!({"machine": m, "module": "files", "action": "write",
               "args": {"path": "/x"}, "input": {"size": size}})
    };
    let r = s.llm(&first, "POST", "/tasks", write(600)).await;
    assert_eq!(state(&r), (201, "awaiting_input"));
    let r = s.llm(&second, "POST", "/tasks", write(401)).await;
    assert_eq!(code(&r), (507, "quota"), "половина на всех");
    let r = s.llm(&second, "POST", "/tasks", write(400)).await;
    assert_eq!(state(&r), (201, "awaiting_input"));
    // Второй половины токены не касаются, а владелец может занять всё свободное.
    let r = s.api("POST", "/tasks", write(1000)).await;
    assert_eq!(state(&r), (201, "awaiting_input"));

    s.mode(t, m, json!({"mode": "full"})).await;
    let declare = |id: i64, name: &str, size: u64| {
        json!({"t": "event", "id": id, "name": "artifact",
               "data": {"name": name, "size": size, "stream": 3}})
    };
    let llm = id(&s.llm(&second, "POST", "/tasks", run(m, "x")).await);
    agent.expect_task(llm).await;
    let owners = s.run_task(m).await;
    agent.expect_task(owners).await;
    let taken = || -> i64 {
        let sql = "SELECT coalesce(sum(size), 0) FROM artifacts";
        s.db().query_row(sql, [], |r| r.get(0)).unwrap()
    };
    agent.json(declare(llm, "a", 1000)).await;
    agent.assert_alive().await;
    assert_eq!(taken(), 1000);
    let more = id(&s.llm(&second, "POST", "/tasks", run(m, "x")).await);
    agent.expect_task(more).await;
    agent.json(declare(more, "b", 1)).await;
    agent.assert_alive().await;
    assert_eq!(taken(), 1000);
    agent.json(declare(owners, "c", 1000)).await;
    agent.assert_alive().await;
    assert_eq!(taken(), 2000);
}

#[tokio::test]
async fn audit_of_token_is_short() {
    let s = Server::new().await;
    let (mut agent, _, m) = s.machine("pc").await;
    let (t, key) = s.new_token(&[m], &["*"]).await;
    s.mode(t, m, json!({"mode": "full"})).await;
    let long = "я".repeat(20_000);
    let task = id(&s.llm(&key, "POST", "/tasks", run(m, &long)).await);
    agent.expect_task(task).await;
    for _ in 0..5 {
        let path = format!("/tasks/{task}");
        let r = s.llm(&key, "DELETE", &path, Value::Null).await;
        assert_eq!(r.status, 202);
    }
    let owners = id(&s.api("POST", "/tasks", run(m, &long)).await);
    let audit = s.api("GET", "/audit", Value::Null).await.body;
    let of = |action: &str, task: i64| -> Vec<Value> {
        let all = audit["entries"].as_array().unwrap().iter();
        all.filter(|e| e["action"] == action && e["task"] == task)
            .map(|e| e["detail"].clone())
            .collect()
    };
    assert_eq!(of("task.cancel", task).len(), 1);
    let whole = format!("{{\"cmd\":\"{long}\"}}");
    for (task, most) in [(task, 512), (owners, 4096)] {
        let detail = &of("task.create", task)[0];
        let args = detail["args"].as_str().unwrap();
        assert!(args.len() <= most && args.len() > most - 8);
        assert!(whole.starts_with(args));
        assert_eq!(detail["args_sha256"], sha(whole.as_bytes()));
    }
}

#[tokio::test]
async fn full_gives_way_to_previous_mode() {
    let s = Server::new().await;
    let (_agent, _, m) = s.machine("pc").await;
    let (t, key) = s.new_token(&[m], &["*"]).await;
    let db = s.db();
    let expire = || {
        let n = db
            .execute("UPDATE modes SET expires_at = 1 WHERE mode = 'full'", [])
            .unwrap();
        assert_eq!(n, 1);
    };
    let shown = || async {
        s.api("GET", "/tokens", Value::Null).await.body["tokens"][0]["modes"][0].clone()
    };
    for (mode, status) in [("off", 403), ("readonly", 403), ("ask", 202)] {
        for stop in [false, true] {
            s.mode(t, m, json!({"mode": mode})).await;
            // Продление и бессрочный `full` прежний режим не забывают.
            s.mode(t, m, json!({"mode": "full", "ttl_s": null})).await;
            s.mode(t, m, json!({"mode": "full"})).await;
            assert_eq!(shown().await["after"], mode);
            let r = s.llm(&key, "POST", "/tasks", run(m, "x")).await;
            assert_eq!(r.status, 201);
            if stop {
                s.api("POST", "/llm/stop", Value::Null).await;
            } else {
                expire();
            }
            let now = json!({"machine": m, "mode": mode, "expires_at": null, "after": null});
            assert_eq!(shown().await, now);
            let r = s.llm(&key, "POST", "/tasks", run(m, "x")).await;
            assert_eq!(r.status, status, "{mode}, stop {stop}");
        }
    }
}

#[tokio::test]
async fn approval_shows_the_wait() {
    let s = Server::new().await;
    let (agent, _, m) = s.machine("pc").await;
    let (_, key) = s.new_token(&[m], &["*"]).await;
    let mut body = run(m, "x");
    body["ttl_s"] = 7200.into();
    s.llm(&key, "POST", "/tasks", body).await;
    let one = approvals(&s).await["approvals"][0].clone();
    assert_eq!(
        (&one["online"], &one["ttl_s"]),
        (&json!(true), &json!(7200))
    );
    drop(agent);
    while s.machines().await[0]["online"] == true {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let one = approvals(&s).await["approvals"][0].clone();
    assert_eq!(one["online"], false);
}
