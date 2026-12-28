//! Модули, входные файлы, артефакты.
mod common;

use common::*;
use homectl_proto::{msg::Status, Control};
use homectl_server::{Limits, Timing};
use serde_json::{json, Value};
use std::time::Duration;

async fn upload(s: &Server, manifest: &str, signature: Option<&str>, binary: &[u8]) -> Response {
    s.upload("/modules", manifest, signature, binary).await
}

fn data(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i * 31 % 251) as u8).collect()
}

#[tokio::test]
async fn module_from_upload_to_machine() {
    let s = Server::new().await;
    let binary = data(700_000);
    let text = manifest("files", "1.2.0", &binary);
    let signature = homectl_manifest::sign(&SECRET, text.as_bytes());
    let r = upload(&s, &text, Some(&signature), &binary).await;
    assert_eq!(
        (r.status, &r.body["signed"]),
        (201, &json!(true)),
        "{}",
        r.body
    );
    assert_eq!(
        upload(&s, &text, Some(&signature), &binary).await.status,
        201
    );
    // Повтор без подписи не отнимает её.
    assert_eq!(upload(&s, &text, None, &binary).await.status, 201);
    let list = s.api("GET", "/modules", Value::Null).await.body;
    let row = &list["modules"][0];
    assert_eq!(list["modules"].as_array().unwrap().len(), 1);
    assert_eq!(
        (&row["signed"], &row["machine"]),
        (&json!(true), &Value::Null)
    );
    assert_eq!(row["actions"][1]["dangerous"], false);

    let forged = homectl_manifest::sign(&[1; 32], text.as_bytes());
    assert_eq!(upload(&s, &text, Some(&forged), &binary).await.status, 400);
    assert_eq!(upload(&s, &text, None, &binary[1..]).await.status, 400);
    assert_eq!(upload(&s, "{}", None, &binary).await.status, 400);
    let other = manifest("files", "1.2.0", b"other");
    assert_eq!(upload(&s, &other, None, b"other").await.status, 409);
    let left = std::fs::read_dir(s.dir.0.join("packages")).unwrap().count();
    assert!(left <= 2, "временные файлы удалены");

    let (mut agent, _, machine) = s.machine("pc").await;
    let path = format!("/machines/{machine}/modules");
    let r = s
        .api("POST", &path, json!({"name": "files", "version": "9.9.9"}))
        .await;
    assert_eq!(
        (r.status, &r.body["error"]["code"]),
        (404, &json!("no_build"))
    );
    let r = s
        .api("POST", &path, json!({"name": "files", "version": "1.2.0"}))
        .await;
    assert_eq!(r.status, 201, "{}", r.body);
    let Some(Control::Task(task)) = agent.recv().await else {
        panic!("нет задачи");
    };
    assert_eq!(
        (task.module.as_str(), task.action.as_str()),
        ("core", "module_install")
    );
    assert_eq!(task.args["manifest"], text);
    assert_eq!(task.args["signature"], signature);

    let id = homectl_proto::frame::AGENT_ID_BASE + 5;
    agent
        .json(json!({"t": "update_get", "id": id, "sha256": sha(&binary)}))
        .await;
    let (got, end) = agent.stream(id, 3).await;
    assert!(got == binary);
    assert!(matches!(end, Control::UpdateEnd(e) if e.id == id));
    // Неизвестный файл: отказ сразу.
    for bad in ["0".repeat(64), "../../server.key".into()] {
        agent
            .json(json!({"t": "update_get", "id": id + 1, "sha256": bad}))
            .await;
        assert!(matches!(agent.recv().await, Some(Control::UpdateEnd(_))));
    }

    let r = s.api("DELETE", &format!("{path}/files"), Value::Null).await;
    assert_eq!(r.status, 201);
    let Some(Control::Task(task)) = agent.recv().await else {
        panic!("нет задачи");
    };
    assert_eq!(
        (task.action.as_str(), &task.args["name"]),
        ("module_remove", &json!("files"))
    );
}

#[tokio::test]
async fn input_with_resume() {
    let s = Server::new().await;
    let (mut agent, machine) = with_files(&s, false).await;
    let bytes = data(600_000);
    let r = new_input(
        &s,
        machine,
        json!({"size": bytes.len(), "sha256": sha(&bytes)}),
    )
    .await;
    assert_eq!(r.body["state"], "awaiting_input", "{}", r.body);
    let id = r.body["id"].as_i64().unwrap();
    let r = put(&s, id, 0, &bytes[..200_000], bytes.len()).await;
    assert_eq!(
        r.body,
        json!({"offset": 200_000, "state": "awaiting_input"})
    );
    let r = put(&s, id, 100_000, &bytes[100_000..], bytes.len()).await;
    assert_eq!((r.status, &r.body["offset"]), (409, &json!(200_000)));
    let r = put(&s, id, 200_000, &bytes[200_000..], bytes.len() + 1).await;
    assert_eq!(r.status, 400);
    let path = format!("/tasks/{id}/input");
    let r = s.api("GET", &path, Value::Null).await;
    assert_eq!(r.body["offset"], 200_000);
    agent.assert_alive().await;
    let r = put(&s, id, 200_000, &bytes[200_000..], bytes.len()).await;
    assert_eq!(r.body, json!({"offset": bytes.len(), "state": "sent"}));

    let Some(Control::Task(task)) = agent.recv().await else {
        panic!("нет задачи");
    };
    assert_eq!(task.args["path"], "/tmp/x");
    assert_eq!(task.args["size"], bytes.len());
    assert_eq!(task.args["sha256"], sha(&bytes));
    assert_eq!(task.timeout_ms, Some(3_600_000));
    let resume = json!({"t": "event", "id": id, "name": "resume",
                        "data": {"offset": 50_000, "sha256_prefix": sha(&bytes[..50_000])}});
    agent.json(resume.clone()).await;
    let (got, end) = agent.stream(id as u64, 0).await;
    assert!(got == bytes[50_000..]);
    assert!(matches!(end, Control::Eof(e) if e.stream == 0));
    // Второй `resume` ничего не даёт.
    agent.json(resume).await;
    agent.assert_alive().await;
    agent.done(id, Status::Ok).await;
    s.wait_state(id, "ok").await;
    assert_eq!(put(&s, id, 0, b"x", bytes.len()).await.status, 409);
}

#[tokio::test]
async fn foreign_beginning_is_reset() {
    let s = Server::new().await;
    let (mut agent, machine) = with_files(&s, false).await;
    for (offset, prefix) in [(3, sha(b"zzz")), (100, sha(b"hello"))] {
        let r = new_input(&s, machine, json!({"size": 5})).await;
        let id = r.body["id"].as_i64().unwrap();
        assert_eq!(put(&s, id, 0, b"hello", 5).await.body["state"], "sent");
        agent.expect_task(id).await;
        agent
            .json(json!({"t": "event", "id": id, "name": "resume",
                         "data": {"offset": offset, "sha256_prefix": prefix}}))
            .await;
        match agent.recv().await {
            Some(Control::Event(e)) => assert_eq!(e.name, "resume_reset"),
            other => panic!("{other:?}"),
        }
        let (got, _) = agent.stream(id as u64, 0).await;
        assert_eq!(got, b"hello");
    }
}

#[tokio::test]
async fn bad_inputs() {
    let s = Server::limited(
        quick(),
        Limits {
            file: 1000,
            total: 1500,
            ..Limits::default()
        },
    )
    .await
    .signed_in()
    .await;
    let (mut agent, machine) = with_files(&s, false).await;
    for (input, status) in [
        (json!({"size": 1001}), 413),
        (json!({"size": 5, "sha256": "ABC"}), 400),
        (json!({"size": -1}), 400),
        (Value::Null, 400),
    ] {
        assert_eq!(new_input(&s, machine, input).await.status, status);
    }
    let read = json!({"machine": machine, "module": "files", "action": "read",
                      "input": {"size": 1}});
    assert_eq!(s.api("POST", "/tasks", read).await.status, 400);

    let r = new_input(&s, machine, json!({"size": 1000, "sha256": sha(b"other")})).await;
    let id = r.body["id"].as_i64().unwrap();
    let full = new_input(&s, machine, json!({"size": 1000})).await;
    assert_eq!(
        (full.status, &full.body["error"]["code"]),
        (507, &json!("quota"))
    );
    let r = put(&s, id, 0, &data(1000), 1000).await;
    assert_eq!(r.body["state"], "error");
    assert_eq!(s.task(id).await["error"]["code"], "bad_sha256");

    // Отказ и отмена сразу освобождают место.
    let r = new_input(&s, machine, json!({"size": 1000})).await;
    let id = r.body["id"].as_i64().unwrap();
    put(&s, id, 0, &data(10), 1000).await;
    let r = s.api("DELETE", &format!("/tasks/{id}"), Value::Null).await;
    assert_eq!((r.status, &r.body["state"]), (200, &json!("cancelled")));
    assert!(!s.dir.0.join("inputs").join(id.to_string()).exists());
    let r = put(&s, id, 10, &data(10), 1000).await;
    assert_eq!(
        (r.status, &r.body["error"]["code"]),
        (409, &json!("not_awaiting_input"))
    );

    // Пустой файл отправляется сразу.
    let r = new_input(&s, machine, json!({"size": 0})).await;
    assert_eq!(r.body["state"], "sent");
    let id = r.body["id"].as_i64().unwrap();
    agent.expect_task(id).await;
    agent
        .json(json!({"t": "event", "id": id, "name": "resume",
                     "data": {"offset": 0, "sha256_prefix": sha(b"")}}))
        .await;
    assert!(matches!(agent.recv().await, Some(Control::Eof(_))));
}

#[tokio::test]
async fn part_survives_lost_client() {
    let s = Server::new().await;
    let (mut agent, machine) = with_files(&s, false).await;
    let r = new_input(&s, machine, json!({"size": 5})).await;
    let id = r.body["id"].as_i64().unwrap();
    s.slow_down("UPDATE OF received ON inputs");
    let range = [("Content-Range", "bytes 0-4/5")];
    s.abandoned("PUT", &format!("/tasks/{id}/input"), &range, b"hello")
        .await;
    agent.expect_task(id).await;
}

async fn artifact(agent: &mut Agent, id: i64, name: &str, size: usize, bytes: &[u8]) {
    agent
        .json(json!({"t": "event", "id": id, "name": "artifact",
                     "data": {"stream": 3, "name": name, "size": size}}))
        .await;
    if !bytes.is_empty() {
        agent.data(id, 3, bytes).await;
    }
    agent.json(json!({"t": "eof", "id": id, "stream": 3})).await;
}

#[tokio::test]
async fn artifacts() {
    let s = Server::new().await;
    let (mut agent, _, machine) = s.machine("pc").await;
    let id = s.run_task(machine).await;
    agent.expect_task(id).await;
    artifact(&mut agent, id, "отчёт.html", 5, b"<b>hi<i>").await;
    artifact(&mut agent, id, "empty", 0, b"").await;
    agent.data(id, 3, br#"{"n":2}"#).await;
    agent.done(id, Status::Ok).await;
    let t = s.wait_state(id, "ok").await;
    assert_eq!(t["result"], json!({"n": 2}));
    assert_eq!(
        t["artifacts"],
        json!([{"name": "отчёт.html", "size": 5}, {"name": "empty", "size": 0}])
    );
    let name = "%D0%BE%D1%82%D1%87%D1%91%D1%82.html";
    let r = s
        .send("GET", &format!("/tasks/{id}/artifacts/{name}"), &[], b"")
        .await;
    assert_eq!((r.status, r.raw.as_slice()), (200, &b"<b>hi"[..]));
    let disposition = r.header("content-disposition").unwrap();
    assert!(disposition.starts_with("attachment;") && disposition.ends_with(name));
    assert_eq!(r.header("content-type"), Some("application/octet-stream"));
    assert_eq!(r.header("x-content-type-options"), Some("nosniff"));
    for bad in ["nope", "..%2F..%2Fserver.key"] {
        let path = format!("/tasks/{id}/artifacts/{bad}");
        assert_eq!(s.send("GET", &path, &[], b"").await.status, 404);
    }
}

#[tokio::test]
async fn broken_artifacts_fail_the_task() {
    let s = Server::limited(
        quick(),
        Limits {
            file: 100,
            ..Limits::default()
        },
    )
    .await
    .signed_in()
    .await;
    let (mut agent, _, machine) = s.machine("pc").await;
    type File = (&'static str, usize, &'static [u8]);
    let cases: [(&[File], &str); 4] = [
        (&[("../x", 1, b"a")], "bad_artifact"),
        (&[("a", 1, b"a"), ("a", 1, b"b")], "bad_artifact"),
        (&[("short", 5, b"a")], "bad_artifact"),
        (&[("big", 101, b"a")], "artifact_quota"),
    ];
    for (files, code) in cases {
        let id = s.run_task(machine).await;
        agent.expect_task(id).await;
        for (name, size, bytes) in files {
            artifact(&mut agent, id, name, *size, bytes).await;
        }
        agent.done(id, Status::Ok).await;
        let t = s.wait_state(id, "error").await;
        assert_eq!(t["error"]["code"], code);
    }
    // Обрыв посреди файла: недописанное не остаётся.
    let id = s.run_task(machine).await;
    agent.expect_task(id).await;
    agent
        .json(json!({"t": "event", "id": id, "name": "artifact",
                     "data": {"stream": 3, "name": "half", "size": 50}}))
        .await;
    agent.data(id, 3, b"half").await;
    agent.assert_alive().await;
    drop(agent);
    let t = s.wait_state(id, "lost").await;
    assert_eq!(t["artifacts"], json!([]));
}

#[tokio::test]
async fn old_files_are_swept_on_start() {
    let limits = Limits {
        keep_s: 60,
        ..Limits::default()
    };
    let s = Server::limited(quick(), limits).await.signed_in().await;
    let (mut agent, machine) = with_files(&s, false).await;
    let r = new_input(&s, machine, json!({"size": 5})).await;
    let waiting = r.body["id"].as_i64().unwrap();
    put(&s, waiting, 0, b"he", 5).await;
    let id = s.run_task(machine).await;
    agent.expect_task(id).await;
    artifact(&mut agent, id, "a", 1, b"a").await;
    agent.done(id, Status::Ok).await;
    s.wait_state(id, "ok").await;
    s.db()
        .execute_batch("UPDATE inputs SET touched_at = 1; UPDATE artifacts SET created_at = 1")
        .unwrap();
    let s = s.restart(limits).await;
    s.wait_state(waiting, "expired").await;
    for _ in 0..200 {
        let left: usize = ["inputs", "artifacts"]
            .iter()
            .map(|d| std::fs::read_dir(s.dir.0.join(d)).unwrap().count())
            .sum();
        if left == 0 {
            assert_eq!(s.task(id).await["artifacts"], json!([]));
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("файлы остались");
}

#[tokio::test]
async fn failed_save_does_not_leave_task_running() {
    let s = Server::with(Timing {
        task_grace: Duration::from_millis(500),
        ..quick()
    })
    .await;
    let (mut agent, _, machine) = s.machine("pc").await;
    let id = s.run_task(machine).await;
    agent.expect_task(id).await;
    let db = s.db();
    db.execute_batch(
        "CREATE TRIGGER no_output BEFORE INSERT ON task_output
         BEGIN SELECT RAISE(ABORT, 'full'); END",
    )
    .unwrap();
    agent.data(id, 1, b"x").await;
    agent.done(id, Status::Ok).await;
    let t = s.wait_state(id, "ok").await;
    assert_eq!(t["error"]["code"], "output_lost");

    // База не принимает и само состояние: итог дождётся её.
    let id = s.run_task(machine).await;
    agent.expect_task(id).await;
    db.execute_batch(
        "CREATE TRIGGER no_state BEFORE UPDATE ON tasks
         BEGIN SELECT RAISE(ABORT, 'full'); END",
    )
    .unwrap();
    agent.done(id, Status::Ok).await;
    agent.assert_alive().await;
    assert_eq!(s.task(id).await["state"], "sent");
    db.execute_batch("DROP TRIGGER no_state").unwrap();
    s.wait_state(id, "ok").await;
}

#[tokio::test]
async fn unmarked_sent_does_not_stop_group() {
    let s = Server::new().await;
    let (mut a, _, ma) = s.machine("a").await;
    let (mut b, _, mb) = s.machine("b").await;
    for m in [ma, mb] {
        let groups = json!({"groups": ["дом"]});
        s.api("PATCH", &format!("/machines/{m}"), groups).await;
    }
    s.db()
        .execute_batch(
            "CREATE TRIGGER no_sent BEFORE UPDATE ON tasks WHEN new.state = 'sent'
             BEGIN SELECT RAISE(ABORT, 'full'); END",
        )
        .unwrap();
    let body = json!({"group": "дом", "module": "exec", "action": "run"});
    let r = s.api("POST", "/tasks", body).await;
    assert_eq!(r.status, 201);
    a.expect_task(r.body["tasks"][0].as_i64().unwrap()).await;
    b.expect_task(r.body["tasks"][1].as_i64().unwrap()).await;
}

#[tokio::test]
async fn same_binary_with_new_manifest_version() {
    let s = Server::new().await;
    for version in ["1.0.0", "1.1.0"] {
        let text = manifest("files", version, b"bin");
        assert_eq!(upload(&s, &text, None, b"bin").await.status, 201);
    }
    let (mut agent, _, machine) = s.machine("pc").await;
    let path = format!("/machines/{machine}/modules");
    let install = |version| json!({"name": "files", "version": version});
    let r = s.api("POST", &path, install("1.0.0")).await;
    assert_eq!(r.body["error"]["code"], "no_build");
    let r = s.api("POST", &path, install("1.1.0")).await;
    assert_eq!(r.status, 201, "{}", r.body);
    let Some(Control::Task(task)) = agent.recv().await else {
        panic!("нет задачи");
    };
    assert!(task.args["manifest"].as_str().unwrap().contains("1.1.0"));
}

#[tokio::test]
async fn refused_packages_do_not_stay() {
    let s = Server::new().await;
    let good = manifest("files", "1.0.0", b"bin");
    assert_eq!(upload(&s, &good, None, b"bin").await.status, 201);
    for binary in [b"b1", b"b2", b"b3"] {
        let text = manifest("files", "1.0.0", binary);
        assert_eq!(upload(&s, &text, None, binary).await.status, 409);
    }
    let packages = s.dir.0.join("packages");
    let left = || -> Vec<String> {
        std::fs::read_dir(&packages)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect()
    };
    assert_eq!(left(), [sha(b"bin")]);
    // Одновременные загрузки и уборка: принятое остаётся.
    let texts: Vec<(String, Vec<u8>)> = (0..12)
        .map(|i| {
            let binary = vec![i; 1000];
            let version = if i % 2 == 0 {
                format!("2.0.{i}")
            } else {
                "1.0.0".into()
            };
            (manifest("files", &version, &binary), binary)
        })
        .collect();
    let all = texts.iter().map(|(t, b)| upload(&s, t, None, b));
    let ok = futures_util::future::join_all(all).await;
    assert_eq!(ok.iter().filter(|r| r.status == 201).count(), 6);
    assert_eq!(left().len(), 7);
}

#[tokio::test]
async fn failure_after_upload_does_not_hang_the_task() {
    let s = Server::with(Timing {
        task_grace: Duration::from_millis(500),
        ..quick()
    })
    .await;
    let (_agent, machine) = with_files(&s, false).await;
    let r = new_input(&s, machine, json!({"size": 5})).await;
    let id = r.body["id"].as_i64().unwrap();
    let db = s.db();
    db.execute_batch(
        "CREATE TRIGGER no_state BEFORE UPDATE ON tasks
         BEGIN SELECT RAISE(ABORT, 'full'); END",
    )
    .unwrap();
    assert_eq!(put(&s, id, 0, b"hello", 5).await.status, 500);
    db.execute_batch("DROP TRIGGER no_state").unwrap();
    s.wait_state(id, "error").await;
    let left: i64 = db
        .query_row("SELECT count(*) FROM inputs", [], |r| r.get(0))
        .unwrap();
    assert_eq!(left, 0, "квота освобождена");
}
