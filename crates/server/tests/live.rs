//! Терминал, события, список задач, пробуждение, молчащий агент.
mod common;

use common::*;
use futures_util::{SinkExt, StreamExt};
use homectl_proto::{msg::Status, Control};
use homectl_server::Timing;
use serde_json::{json, Value};
use std::time::Duration;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;

/// Следующее сообщение вкладки, кроме ping.
async fn from_server(ws: &mut Ws) -> Option<Message> {
    loop {
        let next = timeout(Duration::from_secs(10), ws.next()).await;
        match next.expect("сервер молчит") {
            Some(Ok(Message::Ping(_))) => {}
            Some(Ok(m)) => return Some(m),
            _ => return None,
        }
    }
}

async fn text(ws: &mut Ws) -> Value {
    match from_server(ws).await {
        Some(Message::Text(t)) => serde_json::from_str(&t).unwrap(),
        other => panic!("ждали текст, пришло {other:?}"),
    }
}

async fn shell(s: &Server, agent: &mut Agent, machine: i64) -> i64 {
    let body = json!({"machine": machine, "module": "exec", "action": "shell",
                      "args": {"cols": 80, "rows": 24}, "timeout_ms": null});
    let r = s.api("POST", "/tasks", body).await;
    assert_eq!(r.status, 201, "{}", r.body);
    let id = r.body["id"].as_i64().unwrap();
    agent.expect_task(id).await;
    agent.json(json!({"t": "accepted", "id": id})).await;
    id
}

#[tokio::test]
async fn terminal_both_ways() {
    let s = Server::new().await;
    let (mut agent, _, machine) = s.machine("pc").await;
    let id = shell(&s, &mut agent, machine).await;
    let path = format!("/tasks/{id}/stream");
    assert!(s.ws_from(&path, "https://evil.example").await.is_none());
    assert!(s.ws("/tasks/999/stream").await.is_none());
    let mut tab = s.ws(&path).await.unwrap();
    assert_eq!(text(&mut tab).await["t"], "replayed");
    agent.data(id, 1, b"$ ").await;
    let first = from_server(&mut tab).await.unwrap();
    assert_eq!(first, Message::Binary(b"\x01$ ".to_vec().into()));

    let paste = [&b"\x00"[..], &[b'k'; 40_000]].concat();
    tab.send(Message::Binary(paste.into())).await.unwrap();
    tab.send(Message::Text(
        r#"{"t":"resize","cols":120,"rows":30}"#.into(),
    ))
    .await
    .unwrap();
    let (got, event) = agent.stream(id as u64, 0).await;
    assert_eq!(got, [b'k'; 40_000]);
    match event {
        Control::Event(e) => {
            assert_eq!(
                (e.name.as_str(), e.data),
                ("resize", json!({"cols": 120, "rows": 30}))
            );
        }
        other => panic!("{other:?}"),
    }

    // Вторая вкладка получает повтор вывода, первая закрывается своим кодом.
    let mut second = s.ws(&path).await.unwrap();
    let again = from_server(&mut second).await.unwrap();
    assert_eq!(again, Message::Binary(b"\x01$ ".to_vec().into()));
    assert_eq!(text(&mut second).await["t"], "replayed");
    match from_server(&mut tab).await {
        Some(Message::Close(Some(c))) => assert_eq!(u16::from(c.code), 4001),
        other => panic!("{other:?}"),
    }
    agent.data(id, 1, b"bye").await;
    agent.done(id, Status::Ok).await;
    let tail = from_server(&mut second).await.unwrap();
    assert_eq!(tail, Message::Binary(b"\x01bye".to_vec().into()));
    let done = text(&mut second).await;
    assert_eq!((&done["t"], &done["state"]), (&json!("done"), &json!("ok")));
    assert_eq!(
        s.wait_state(id, "ok").await["stdout"],
        "",
        "вывод не хранится"
    );
    assert!(s.ws(&path).await.is_none());
}

#[tokio::test]
async fn slow_tab_holds_the_window() {
    let s = Server::new().await;
    let (mut agent, _, machine) = s.machine("pc").await;
    let id = shell(&s, &mut agent, machine).await;
    let mut tab = s.ws(&format!("/tasks/{id}/stream")).await.unwrap();
    // Больше окна агент без `credit` не пошлёт, а выдают его по мере чтения вкладкой.
    let mut left = 256 * 1024u64;
    let mut got = 0;
    for _ in 0..40 {
        agent.data(id, 1, &[b'x'; 32 * 1024]).await;
        left -= 32 * 1024;
        while left < 32 * 1024 {
            tokio::select! {
                msg = agent.recv() => match msg {
                    Some(Control::Credit(c)) => left += c.bytes,
                    other => panic!("{other:?}"),
                },
                Some(Message::Binary(b)) = from_server(&mut tab) => got += b.len() - 1,
            }
        }
    }
    while got < 40 * 32 * 1024 {
        match from_server(&mut tab).await {
            Some(Message::Binary(b)) => got += b.len() - 1,
            other => panic!("{other:?}"),
        }
    }
}

#[tokio::test]
async fn abandoned_terminal_is_cancelled() {
    let s = Server::with(Timing {
        terminal_grace: Duration::from_millis(400),
        ..quick()
    })
    .await;
    let (mut agent, _, machine) = s.machine("pc").await;
    let id = shell(&s, &mut agent, machine).await;
    let path = format!("/tasks/{id}/stream");
    let mut tab = s.ws(&path).await.unwrap();
    tokio::time::sleep(Duration::from_millis(600)).await;
    agent.assert_alive().await;
    // Вернулись в срок: терминал продолжает жить.
    tab.close(None).await.unwrap();
    let tab = s.ws(&path).await.unwrap();
    tokio::time::sleep(Duration::from_millis(600)).await;
    agent.assert_alive().await;
    drop(tab);
    assert!(matches!(agent.recv().await, Some(Control::Cancel(c)) if c.id == id as u64));
}

#[tokio::test]
async fn logout_closes_terminal_and_events() {
    let s = Server::new().await;
    let (mut agent, _, machine) = s.machine("pc").await;
    let id = shell(&s, &mut agent, machine).await;
    let mut tab = s.ws(&format!("/tasks/{id}/stream")).await.unwrap();
    let mut events = s.ws("/events").await.unwrap();
    assert_eq!(text(&mut tab).await["t"], "replayed");
    agent.assert_alive().await;
    assert_eq!(s.api("POST", "/logout", Value::Null).await.status, 200);
    assert!(matches!(agent.recv().await, Some(Control::Cancel(_))));
    assert!(matches!(
        from_server(&mut tab).await,
        Some(Message::Close(_)) | None
    ));
    loop {
        match from_server(&mut events).await {
            Some(Message::Text(_)) => {}
            Some(Message::Close(_)) | None => break,
            other => panic!("{other:?}"),
        }
    }
    assert!(s.ws("/events").await.is_none());
}

#[tokio::test]
async fn events_and_list() {
    let s = Server::new().await;
    assert!(s.ws_from("/events", "https://evil.example").await.is_none());
    let mut events = s.ws("/events").await.unwrap();
    let (mut agent, _, machine) = s.machine("pc").await;
    assert_eq!(
        text(&mut events).await,
        json!({"t": "machine", "id": machine})
    );
    let id = s.run_task(machine).await;
    agent.expect_task(id).await;
    agent.data(id, 1, b"private output").await;
    agent.done(id, Status::Ok).await;
    loop {
        let e = text(&mut events).await;
        assert_eq!((&e["t"], &e["id"]), (&json!("task"), &json!(id)));
        if e["state"] == "ok" {
            break;
        }
    }

    let big = json!({"machine": machine, "module": "exec", "action": "run",
                     "args": {"cmd": "x".repeat(5000)}});
    let last = s.api("POST", "/tasks", big).await.body["id"]
        .as_i64()
        .unwrap();
    let ids = |r: &Response| -> Vec<i64> {
        let tasks = r.body["tasks"].as_array().unwrap();
        tasks.iter().map(|t| t["id"].as_i64().unwrap()).collect()
    };
    let r = s.api("GET", "/tasks", Value::Null).await;
    assert_eq!(ids(&r), [last, id]);
    assert_eq!(r.body["tasks"][0]["args"], Value::Null);
    assert_eq!(r.body["tasks"][1]["args"], json!({"cmd": "x"}));
    assert!(!r.body.to_string().contains("private"));
    for (query, want) in [
        (format!("machine={machine}&state=ok"), vec![id]),
        (format!("before={last}"), vec![id]),
        ("machine=99".into(), vec![]),
        ("limit=1".into(), vec![last]),
    ] {
        let r = s.api("GET", &format!("/tasks?{query}"), Value::Null).await;
        assert_eq!(ids(&r), want, "{query}");
    }
    assert_eq!(s.api("GET", "/tasks?x=1", Value::Null).await.status, 400);
}

#[tokio::test]
async fn wake_on_lan_goes_through_neighbour() {
    let s = Server::new().await;
    let (mut sleeper, key, sleeping) = s.machine("sleeper").await;
    let (mut helper, helper_key, _) = s.machine("helper").await;
    let net = |mac: &str, ip: &str| json!({"net": [{"mac": mac, "ip": ip, "prefix": 24}]});
    drop(sleeper);
    sleeper = s.connect(&key).await;
    sleeper
        .hello_with(net("a8:00:00:00:00:01", "192.168.1.5"))
        .await;
    s.wait_online("sleeper").await;
    let wake = json!({"machine": sleeping, "module": "core", "action": "wol"});
    let r = s.api("POST", "/tasks", wake.clone()).await;
    assert_eq!(r.body["error"]["code"], "already_online");
    drop(sleeper);
    while s.machines().await[0]["online"] == true {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let r = s.api("POST", "/tasks", wake.clone()).await;
    assert_eq!(
        (r.status, &r.body["error"]["code"]),
        (409, &json!("no_neighbour"))
    );

    drop(helper);
    helper = s.connect(&helper_key).await;
    helper
        .hello_with(net("a8:00:00:00:00:02", "192.168.1.9"))
        .await;
    helper.assert_alive().await;
    // Токену видна только спящая машина: сосед и его номер для него не существуют.
    let (_, key) = s.new_token(&[sleeping], &["core.wol"]).await;
    let r = s.llm(&key, "POST", "/tasks", wake.clone()).await;
    assert_eq!(r.status, 201, "{}", r.body);
    assert!(matches!(helper.recv().await, Some(Control::Task(_))));
    let path = format!("/tasks/{}", r.body["id"]);
    let shown = s.llm(&key, "GET", &path, Value::Null).await.body;
    assert_eq!(shown["machine"], sleeping);
    assert_eq!(s.api("GET", &path, Value::Null).await.body["machine"], 2);
    let filter = format!("/tasks?machine={sleeping}");
    let list = s.llm(&key, "GET", &filter, Value::Null).await.body;
    assert_eq!(list["tasks"][0]["machine"], sleeping);
    let hidden = s
        .llm(&key, "GET", "/tasks?machine=2", Value::Null)
        .await
        .body;
    assert_eq!(hidden["tasks"], json!([]));

    // На подтверждении видно ту, кого будят, а `online` относится к соседу, который это сделает.
    let mut system = wake.clone();
    system["run_as"] = "system".into();
    assert_eq!(s.llm(&key, "POST", "/tasks", system).await.status, 202);
    let asked = s.api("GET", "/approvals", Value::Null).await.body;
    let one = &asked["approvals"][0];
    assert_eq!(
        (&one["machine"], &one["online"], &one["ttl_s"]),
        (&json!(sleeping), &json!(true), &json!(0))
    );

    let r = s.api("POST", "/tasks", wake).await;
    assert_eq!(r.status, 201, "{}", r.body);
    let Some(Control::Task(task)) = helper.recv().await else {
        panic!("нет задачи");
    };
    assert_eq!(
        task.args,
        json!({"mac": "a8:00:00:00:00:01", "broadcast": "192.168.1.255"})
    );
}

#[tokio::test]
async fn silent_agent_loses_the_task() {
    let s = Server::with(Timing {
        task_grace: Duration::from_millis(300),
        ..quick()
    })
    .await;
    let (mut agent, _, machine) = s.machine("pc").await;
    let body = json!({"machine": machine, "module": "exec", "action": "run", "timeout_ms": 100});
    let r = s.api("POST", "/tasks", body).await;
    let id = r.body["id"].as_i64().unwrap();
    agent.expect_task(id).await;
    s.wait_state(id, "lost").await;
    assert!(matches!(agent.recv().await, Some(Control::Cancel(_))));
    // Поздний итог ничего не меняет, связь цела.
    agent.done(id, Status::Ok).await;
    agent.assert_alive().await;
    assert_eq!(s.task(id).await["state"], "lost");

    let id = s.run_task(machine).await;
    agent.expect_task(id).await;
    s.api("DELETE", &format!("/tasks/{id}"), Value::Null).await;
    s.wait_state(id, "lost").await;
}

#[tokio::test]
async fn expired_session_closes_open_tabs() {
    let s = Server::with(Timing {
        ping_every: Duration::from_millis(50),
        terminal_grace: Duration::from_millis(50),
        ..quick()
    })
    .await;
    let (mut agent, _, machine) = s.machine("pc").await;
    let id = shell(&s, &mut agent, machine).await;
    let mut tab = s.ws(&format!("/tasks/{id}/stream")).await.unwrap();
    let mut events = s.ws("/events").await.unwrap();
    assert_eq!(text(&mut tab).await["t"], "replayed");
    // Проверка не продлевает срок.
    let soon = "UPDATE sessions SET expires_at = strftime('%s') + 2";
    s.db().execute(soon, []).unwrap();
    let closed = async {
        for ws in [&mut tab, &mut events] {
            loop {
                match from_server(ws).await {
                    Some(Message::Text(_)) => {}
                    Some(Message::Close(_)) | None => break,
                    other => panic!("{other:?}"),
                }
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(8), closed)
        .await
        .expect("вкладки пережили сессию");
    assert!(matches!(agent.recv().await, Some(Control::Cancel(_))));
}
