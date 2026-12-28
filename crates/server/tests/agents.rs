mod common;

use common::*;
use futures_util::SinkExt;
use homectl_noise::{generate_keypair, Initiator};
use homectl_proto::{msg::Status, Control, INITIAL_WINDOW};
use homectl_server::Timing;
use serde_json::{json, Value};
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio_tungstenite::{tungstenite::Message, MaybeTlsStream};

#[tokio::test]
async fn task_from_request_to_result() {
    let s = Server::new().await;
    let (mut agent, _, machine) = s.machine("pc").await;
    let r = s
        .api(
            "POST",
            "/tasks",
            json!({"machine": machine, "module": "exec", "action": "run",
                   "args": {"cmd": "ls"}, "timeout_ms": 5000}),
        )
        .await;
    assert_eq!(r.status, 201);
    let id = r.body["id"].as_i64().unwrap();
    let Some(Control::Task(task)) = agent.recv().await else {
        panic!("нет задачи");
    };
    assert_eq!(task.id, id as u64);
    assert_eq!(
        (task.args["cmd"].as_str(), task.timeout_ms),
        (Some("ls"), Some(5000))
    );

    agent.json(json!({"t": "accepted", "id": id})).await;
    s.wait_state(id, "running").await;
    agent.data(id, 1, "привет".as_bytes()).await;
    agent.data(id, 2, b"bad \xff").await;
    agent.data(id, 3, br#"{"pid":"#).await;
    agent.data(id, 3, b"7}").await;
    for stream in 1..=3 {
        agent
            .json(json!({"t": "eof", "id": id, "stream": stream}))
            .await;
    }
    agent.done(id, Status::Ok).await;
    let t = s.wait_state(id, "ok").await;
    assert_eq!(t["stdout"], "привет");
    assert_eq!(t["stderr"], "bad \u{fffd}");
    assert_eq!(t["result"], json!({"pid": 7}));
    assert_eq!(t["truncated"], json!({"stdout": false, "stderr": false}));
    assert_eq!((&t["exit_code"], &t["error"]), (&json!(0), &Value::Null));
    assert_eq!(
        (&t["machine"], &t["artifacts"]),
        (&json!(machine), &json!([]))
    );

    let log = s.api("GET", "/audit", Value::Null).await.body;
    let actions: Vec<_> = log["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["action"].as_str().unwrap())
        .collect();
    assert_eq!(
        actions,
        [
            "task.finish",
            "task.create",
            "machine.enroll",
            "enroll.create",
            "login",
            "init"
        ]
    );
}

#[tokio::test]
async fn token_works_once() {
    let s = Server::new().await;
    let token = s.token("pc").await;
    let (a, b) = (generate_keypair().unwrap(), generate_keypair().unwrap());
    // Одновременно: выиграть должен ровно один.
    let (mut one, mut two) = (s.connect(&a).await, s.connect(&b).await);
    let (x, y) = tokio::join!(one.hello(Some(&token)), two.hello(Some(&token)));
    let welcomes = [&x, &y]
        .iter()
        .filter(|m| matches!(m, Control::Welcome(_)))
        .count();
    assert_eq!(welcomes, 1);
    let (loser, winner) = match x {
        Control::Welcome(_) => (y, a),
        _ => (x, b),
    };
    assert_eq!(reject_code(loser), "bad_token");
    // Победитель возвращается и с тем же токеном, и без него.
    for token in [Some(token.as_str()), None] {
        let msg = s.connect(&winner).await.hello(token).await;
        assert!(matches!(msg, Control::Welcome(_)));
    }
    let stranger = generate_keypair().unwrap();
    let mut agent = s.connect(&stranger).await;
    assert_eq!(reject_code(agent.hello(None).await), "unknown_device");
    agent.assert_closed().await;
    assert_eq!(s.machines().await.len(), 1);
}

#[tokio::test]
async fn rename_groups_offline_and_revoke() {
    let s = Server::new().await;
    let (mut agent, key, id) = s.machine("pc").await;
    let (_b, _, other) = s.machine("vm").await;
    let path = format!("/machines/{id}");
    for m in [id, other] {
        let r = s
            .api(
                "PATCH",
                &format!("/machines/{m}"),
                json!({"groups": ["дом"]}),
            )
            .await;
        assert_eq!(r.status, 200);
    }
    s.api("PATCH", &path, json!({"name": "Новое"})).await;
    let list = s.machines().await;
    assert_eq!(
        (&list[0]["name"], &list[0]["groups"]),
        (&json!("Новое"), &json!(["дом"]))
    );
    assert_eq!(list[0]["meta"]["user"], "anna");
    let group = json!({"group": "дом", "module": "exec", "action": "run"});
    let r = s.api("POST", "/tasks", group.clone()).await;
    assert_eq!(r.body["tasks"].as_array().unwrap().len(), 2);
    let task = r.body["tasks"][0].as_i64().unwrap();
    agent.expect_task(task).await;

    assert_eq!(s.api("DELETE", &path, Value::Null).await.status, 200);
    agent.assert_closed().await;
    s.wait_state(task, "lost").await;
    let msg = s.connect(&key).await.hello(None).await;
    assert_eq!(reject_code(msg), "revoked");
    assert_eq!(s.api("DELETE", &path, Value::Null).await.status, 404);
    let one = json!({"machine": id, "module": "exec", "action": "run"});
    assert_eq!(s.api("POST", "/tasks", one).await.status, 404);
    let r = s.api("POST", "/tasks", group).await;
    assert_eq!(r.body["tasks"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn offline_machine_expires_task() {
    let s = Server::new().await;
    let (agent, _, id) = s.machine("pc").await;
    drop(agent);
    while s.machines().await[0]["online"] == true {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let r = s
        .api(
            "POST",
            "/tasks",
            json!({"machine": id, "module": "exec", "action": "run"}),
        )
        .await;
    assert_eq!((r.status, &r.body["state"]), (201, &json!("expired")));
    let t = s.task(r.body["id"].as_i64().unwrap()).await;
    assert_eq!(t["state"], "expired");
}

#[tokio::test]
async fn break_in_the_middle_of_task() {
    let s = Server::new().await;
    let (mut agent, key, machine) = s.machine("pc").await;
    let id = s.run_task(machine).await;
    agent.expect_task(id).await;
    agent.json(json!({"t": "accepted", "id": id})).await;
    agent.data(id, 1, b"half").await;
    agent.assert_alive().await;
    drop(agent);
    assert_eq!(s.wait_state(id, "lost").await["stdout"], "half");

    // Опоздавший итог после переподключения ничего не меняет.
    let mut agent = s.connect(&key).await;
    agent.hello(None).await;
    agent.done(id, Status::Ok).await;
    agent.data(id, 1, b"late").await;
    agent.assert_alive().await;
    let t = s.task(id).await;
    assert_eq!(
        (&t["state"], &t["stdout"]),
        (&json!("lost"), &json!("half"))
    );
}

#[tokio::test]
async fn cancel_goes_to_agent() {
    let s = Server::new().await;
    let (mut agent, _, machine) = s.machine("pc").await;
    let id = s.run_task(machine).await;
    agent.expect_task(id).await;
    let path = format!("/tasks/{id}");
    assert_eq!(s.api("DELETE", &path, Value::Null).await.status, 202);
    match agent.recv().await {
        Some(Control::Cancel(c)) => assert_eq!(c.id, id as u64),
        other => panic!("{other:?}"),
    }
    agent.done(id, Status::Cancelled).await;
    s.wait_state(id, "cancelled").await;
    let r = s.api("DELETE", &path, Value::Null).await;
    assert_eq!((r.status, &r.body["state"]), (200, &json!("cancelled")));
}

#[tokio::test]
async fn replaced_only_after_hello() {
    let s = Server::new().await;
    let (mut old, key, machine) = s.machine("pc").await;
    let id = s.run_task(machine).await;
    old.expect_task(id).await;
    // Рукопожатие Noise без `hello` можно повторить с чужой записи.
    let half = s.connect(&key).await;
    old.assert_alive().await;
    drop(half);
    let mut new = s.connect(&key).await;
    assert!(matches!(new.hello(None).await, Control::Welcome(_)));
    old.assert_closed().await;
    s.wait_state(id, "lost").await;
    let id = s.run_task(machine).await;
    new.expect_task(id).await;
}

#[tokio::test]
async fn foreign_and_unknown_tasks_are_ignored() {
    let s = Server::new().await;
    let (mut a, _, ma) = s.machine("a").await;
    let (mut b, _, _) = s.machine("b").await;
    let id = s.run_task(ma).await;
    a.expect_task(id).await;
    for _ in 0..16 {
        b.data(id, 1, &[b'x'; 32 * 1024]).await;
        b.data(id + 100, 1, b"x").await;
    }
    b.json(json!({"t": "accepted", "id": id})).await;
    b.done(id, Status::Ok).await;
    // Ни `credit`, ни разрыва: следующим приходит pong.
    b.assert_alive().await;
    let t = s.task(id).await;
    assert_eq!((&t["state"], &t["stdout"]), (&json!("sent"), &json!("")));
}

#[tokio::test]
async fn output_is_credited_and_truncated() {
    let s = Server::new().await;
    let (mut agent, _, machine) = s.machine("pc").await;
    let id = s.run_task(machine).await;
    agent.expect_task(id).await;
    let mut left = INITIAL_WINDOW;
    for _ in 0..48 {
        agent.data(id, 1, &[b'x'; 32 * 1024]).await;
        left -= 32 * 1024;
        while left <= INITIAL_WINDOW / 2 {
            match agent.recv().await {
                Some(Control::Credit(c)) if c.stream == 1 => left += c.bytes,
                other => panic!("ждали credit, пришло {other:?}"),
            }
        }
    }
    agent.done(id, Status::Ok).await;
    let t = s.wait_state(id, "ok").await;
    assert_eq!(t["stdout"].as_str().unwrap().len(), 1024 * 1024);
    assert_eq!(t["truncated"], json!({"stdout": true, "stderr": false}));
}

#[tokio::test]
async fn socket_closes_without_waiting_for_agent() {
    let s = Server::new().await;
    let (mut agent, ..) = s.machine("pc").await;
    agent.plain(b"\x09").await;
    // Агент не отвечает на закрывающий кадр: читаем голый TCP до конца.
    let MaybeTlsStream::Plain(tcp) = agent.ws.get_mut() else {
        panic!("ждали обычный TCP");
    };
    let mut rest = Vec::new();
    let read = tokio::time::timeout(Duration::from_secs(5), tcp.read_to_end(&mut rest)).await;
    assert!(read.is_ok(), "сокет остался открытым");
}

#[tokio::test]
async fn unknown_type_keeps_connection() {
    let s = Server::new().await;
    let (mut agent, ..) = s.machine("pc").await;
    agent.json(json!({"t": "я".repeat(100), "x": 1})).await;
    match agent.recv().await {
        Some(Control::Error(e)) => {
            assert_eq!(e.code, "unknown_type");
            assert_eq!(e.reference, "я".repeat(32));
        }
        other => panic!("{other:?}"),
    }
    agent
        .json(json!({"t": "modules", "modules": [{"name": "files", "version": "1"}]}))
        .await;
    agent.assert_alive().await;
    assert_eq!(s.machines().await[0]["modules"][0]["name"], "files");
}

#[tokio::test]
async fn bad_messages_break_connection() {
    let s = Server::new().await;
    let (mut agent, key, _) = s.machine("pc").await;
    let empty_data = [2, 1, 0, 0, 0, 0, 0, 0, 0, 1];
    for bad in [&b"\x09"[..], b"\x01{", b"\x01{\"t\":\"ping\"}", &empty_data] {
        agent.plain(bad).await;
        agent.assert_closed().await;
        agent = s.connect(&key).await;
        agent.hello(None).await;
    }
    for bad in [
        Message::Binary(vec![0; 100].into()),
        Message::Binary(vec![0; 65536].into()),
        Message::Text("{}".into()),
    ] {
        let _ = agent.ws.send(bad).await;
        agent.assert_closed().await;
        agent = s.connect(&key).await;
        agent.hello(None).await;
    }
    agent.assert_alive().await;
}

#[tokio::test]
async fn handshake_is_bounded() {
    let s = Server::with(Timing {
        handshake: Duration::from_millis(300),
        ..quick()
    })
    .await;
    let addr = s.run.agents_addr;
    for first in [vec![], vec![7; 96], vec![7; 5000], vec![7; 70_000]] {
        let mut ws = raw_ws(addr).await;
        let _ = ws.send(Message::Binary(first.into())).await;
        assert_eq!(next_wire(&mut ws).await, None);
    }
    let mut silent = raw_ws(addr).await;
    assert_eq!(next_wire(&mut silent).await, None);
    // Noise есть, `hello` нет: срок общий.
    let key = generate_keypair().unwrap();
    let mut agent = s.connect(&key).await;
    agent.assert_closed().await;
    // Первым после Noise может быть только `hello`.
    let mut agent = s.connect(&key).await;
    agent.json(json!({"t": "ping", "seq": 1})).await;
    agent.assert_closed().await;
    // Ключ другого сервера.
    let fake = generate_keypair().unwrap();
    let (_, first) = Initiator::start(&key.private, &fake.public).unwrap();
    let mut ws = raw_ws(addr).await;
    ws.send(Message::Binary(first.into())).await.unwrap();
    assert_eq!(next_wire(&mut ws).await, None);
}

#[tokio::test]
async fn silent_newcomers_do_not_block_agents() {
    let s = Server::new().await;
    let (_agent, key, _) = s.machine("pc").await;
    let mut held = Vec::new();
    for _ in 0..12 {
        held.push(raw_ws(s.run.agents_addr).await);
    }
    assert_eq!(
        next_wire(&mut held[0]).await,
        None,
        "самое старое вытеснено"
    );
    let mut agent = s.connect(&key).await;
    assert!(matches!(agent.hello(None).await, Control::Welcome(_)));
}

#[tokio::test]
async fn silence_is_death_and_ping_is_life() {
    let s = Server::with(Timing {
        dead_after: Duration::from_millis(600),
        ..quick()
    })
    .await;
    let (mut agent, _, machine) = s.machine("pc").await;
    let id = s.run_task(machine).await;
    agent.expect_task(id).await;
    for _ in 0..8 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        agent.assert_alive().await;
    }
    agent.assert_closed().await;
    s.wait_state(id, "lost").await;
}

#[tokio::test]
async fn unsupported_protocol_is_visible() {
    let s = Server::new().await;
    let token = s.token("pc").await;
    let key = generate_keypair().unwrap();
    let msg = s.connect(&key).await.hello_proto(Some(&token), 9).await;
    let Control::Reject(r) = msg else {
        panic!("{msg:?}")
    };
    assert_eq!(
        (r.code.as_str(), r.server_min, r.server_max),
        ("proto_unsupported", 1, 1)
    );
    let list = s.machines().await;
    assert_eq!(
        (&list[0]["needs_update"], &list[0]["online"]),
        (&json!(true), &json!(false))
    );
    let msg = s.connect(&key).await.hello(None).await;
    assert!(matches!(msg, Control::Welcome(_)));
    assert_eq!(s.machines().await[0]["needs_update"], false);
}

#[tokio::test]
async fn stop_marks_tasks_lost() {
    let s = Server::new().await;
    let (mut agent, _, machine) = s.machine("pc").await;
    let id = s.run_task(machine).await;
    agent.expect_task(id).await;
    let Server {
        run,
        dir,
        secret,
        cookie,
    } = s;
    run.stop().await;
    agent.assert_closed().await;
    let s = Server {
        run: run_in(&dir.0, quick()).await,
        dir,
        secret,
        cookie,
    };
    assert_eq!(s.task(id).await["state"], "lost");
}
