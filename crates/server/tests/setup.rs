//! Файл-установщик, приглашения, заявки на подключение и модули для новых машин.
mod common;

use common::*;
use futures_util::StreamExt;
use homectl_noise::{generate_keypair, Keypair};
use homectl_proto::{
    msg::{Pair, Status},
    setup, Control,
};
use homectl_server::{start, Config, Limits, Timing};
use serde_json::{json, Value};
use std::{collections::BTreeSet, time::Duration};

const LINUX: &str = "x86_64-unknown-linux-musl";
const WINDOWS: &str = "x86_64-pc-windows-gnu";

fn code(r: &Response) -> (u16, &str) {
    (r.status, r.body["error"]["code"].as_str().unwrap_or(""))
}

async fn add_agent(s: &Server, version: &str, target: &str, binary: &[u8]) {
    let text = json!({"component": "agent", "name": "agent", "version": version, "api": 1,
        "target": target, "size": binary.len(), "sha256": sha(binary)})
    .to_string();
    let signature = homectl_manifest::sign(&SECRET, text.as_bytes());
    let r = s.upload("/agent-updates", &text, Some(&signature), binary);
    assert_eq!(r.await.status, 201);
}

async fn add_module(s: &Server, name: &str, version: &str, signed: bool) {
    let binary = format!("{name} {version}");
    let text = manifest(name, version, binary.as_bytes());
    let signature = signed.then(|| homectl_manifest::sign(&SECRET, text.as_bytes()));
    let r = s.upload("/modules", &text, signature.as_deref(), binary.as_bytes());
    assert_eq!(r.await.status, 201);
}

async fn download(s: &Server, body: Value) -> Response {
    s.api("POST", "/installers/download", body).await
}

async fn installers(s: &Server) -> Value {
    s.api("GET", "/installers", Value::Null).await.body
}

/// Сервер с агентом 0.2.0 и приглашение: номер и токен из файла.
async fn invite(s: &Server, name: &str) -> (i64, String) {
    let body = json!({"target": LINUX, "kind": "open", "name": name});
    let r = download(s, body).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let (setup, _) = setup::decode(&r.raw).unwrap().unwrap();
    let id = installers(s).await["invites"][0]["id"].as_i64().unwrap();
    (id, setup.t.unwrap())
}

async fn with_agent() -> Server {
    let s = Server::new().await;
    add_agent(&s, "0.2.0", LINUX, b"agent").await;
    s
}

async fn hello(agent: &mut Agent, host: &str, token: Option<&str>) -> Control {
    agent
        .hello_with(json!({"hostname": host, "enroll_token": token}))
        .await
}

async fn ask(agent: &mut Agent, host: &str) -> Control {
    agent
        .hello_with(json!({"hostname": host, "pair": true, "enroll_token": null}))
        .await
}

fn pair(msg: Control) -> Pair {
    match msg {
        Control::Pair(p) => p,
        other => panic!("ждали pair, пришло {other:?}"),
    }
}

async fn waiting(s: &Server, key: &Keypair, host: &str) -> (Agent, Pair) {
    let mut agent = s.connect(key).await;
    let msg = ask(&mut agent, host).await;
    (agent, pair(msg))
}

async fn pairings(s: &Server) -> Vec<Value> {
    let r = s.api("GET", "/pairings", Value::Null).await;
    r.body["pairings"].as_array().unwrap().clone()
}

async fn answer(s: &Server, id: &Value, body: Value) -> Response {
    s.api("POST", &format!("/pairings/{id}"), body).await
}

async fn offline(s: &Server) {
    while pairings(s).await[0]["online"] == true {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

async fn audit(s: &Server) -> Vec<(String, Value)> {
    let log = s.api("GET", "/audit?limit=500", Value::Null).await.body;
    let entries = log["entries"].as_array().unwrap().iter();
    entries
        .map(|e| (e["action"].as_str().unwrap().into(), e.clone()))
        .collect()
}

#[tokio::test]
async fn files_of_both_kinds() {
    let s = Server::new().await;
    let code_file = |target: &str| json!({"target": target, "kind": "code"});
    assert_eq!(
        code(&download(&s, code_file(LINUX)).await),
        (404, "no_build")
    );
    let big = vec![7u8; 200_000];
    add_agent(&s, "0.1.9", LINUX, b"old").await;
    add_agent(&s, "0.2.0-rc.1", WINDOWS, b"win").await;
    for target in [LINUX, WINDOWS] {
        let r = download(&s, code_file(target)).await;
        assert_eq!(code(&r), (409, "agent_too_old"));
        let open = json!({"target": target, "kind": "open", "name": "дом"});
        assert_eq!(code(&download(&s, open).await), (409, "agent_too_old"));
    }
    add_agent(&s, "0.3.0", LINUX, &big).await;
    add_agent(&s, "0.2.0", LINUX, b"middle").await;
    let list = installers(&s).await;
    assert_eq!(list["min_agent"], "0.2.0");
    assert_eq!(
        list["targets"],
        json!([{"target": WINDOWS, "version": "0.2.0-rc.1", "ready": false},
               {"target": LINUX, "version": "0.3.0", "ready": true}])
    );
    assert!(list["warning"].as_str().unwrap().contains("локальный"));
    assert_eq!(list["invites"], json!([]), "отказ приглашений не создаёт");

    // Цель другой сборки той же системы тоже подходит.
    let r = download(&s, code_file("x86_64-unknown-linux-gnu")).await;
    assert_eq!(r.status, 200);
    assert_eq!(r.header("cache-control"), Some("no-store"));
    let name = r.header("content-disposition").unwrap();
    assert!(name.starts_with("attachment;") && name.ends_with("''astward-remote-setup"));
    assert_eq!(r.header("content-length").unwrap(), r.raw.len().to_string());
    let (found, cut) = setup::decode(&r.raw).unwrap().unwrap();
    assert!(r.raw[..r.raw.len() - cut] == big);
    assert!(found.t.is_none());
    assert_eq!(found.e.len(), 1);
    assert_eq!(found.e[0].k, s.run.server_key);
    assert_eq!(found.e[0].u, format!("ws://{}/agent", s.run.agents_addr));

    add_agent(&s, "0.2.1", WINDOWS, b"MZ").await;
    let r = download(&s, code_file(WINDOWS)).await;
    let name = r.header("content-disposition").unwrap();
    assert!(name.ends_with("''astward-remote-setup.exe"));

    let r = download(&s, json!({"target": LINUX, "kind": "open", "name": "дом"})).await;
    let (found, cut) = setup::decode(&r.raw).unwrap().unwrap();
    assert!(r.raw[..r.raw.len() - cut] == big);
    let token = found.t.unwrap();
    let invites = installers(&s).await["invites"].clone();
    assert_eq!(
        (
            &invites[0]["name"],
            &invites[0]["used"],
            &invites[0]["revoked"]
        ),
        (&json!("дом"), &json!(0), &json!(false))
    );
    assert_eq!(invites[0].as_object().unwrap().len(), 6);
    let log = audit(&s).await;
    assert_eq!(log[0].0, "installer.create");
    assert_eq!(log[0].1["detail"]["name"], "дом");
    // Токен есть только в файле.
    let mut seen = json!([log.iter().map(|(_, e)| e).collect::<Vec<_>>(), invites]).to_string();
    for file in ["homectl.db", "homectl.db-wal"] {
        let bytes = std::fs::read(s.dir.0.join(file)).unwrap_or_default();
        seen += &String::from_utf8_lossy(&bytes);
    }
    assert!(!seen.contains(&token));

    for bad in [
        json!({"target": LINUX, "kind": "open"}),
        json!({"target": LINUX, "kind": "open", "name": " "}),
        json!({"target": LINUX, "kind": "open", "name": "x", "days": 3}),
        json!({"target": LINUX, "kind": "code", "name": "x"}),
        json!({"target": LINUX, "kind": "other"}),
        json!({"kind": "code"}),
    ] {
        assert_eq!(code(&download(&s, bad).await), (400, "bad_request"));
    }
}

#[tokio::test]
async fn damaged_program_is_not_given() {
    let s = with_agent().await;
    let path = s.dir.0.join("packages").join(sha(b"agent"));
    std::fs::write(path, b"agent and more").unwrap();
    let r = download(&s, json!({"target": LINUX, "kind": "open", "name": "x"})).await;
    assert_eq!(r.status, 500);
    assert_eq!(installers(&s).await["invites"], json!([]));
}

#[tokio::test]
async fn address_must_be_known() {
    let s = with_agent().await;
    let Server {
        run,
        dir,
        secret,
        cookie,
    } = s;
    run.stop().await;
    let run_with = |url: Option<&str>| {
        start(Config {
            panel: "127.0.0.1:0".parse().unwrap(),
            agents: "0.0.0.0:0".parse().unwrap(),
            public_node_url: url.map(str::to_owned),
            sign_key: Some(homectl_manifest::public_key(&SECRET)),
            ..Config::new(&dir.0)
        })
    };
    let run = run_with(None).await.unwrap();
    let mut s = Server {
        run,
        dir: TempDir::new(),
        secret,
        cookie,
    };
    let body = json!({"target": LINUX, "kind": "open", "name": "x"});
    assert_eq!(
        code(&download(&s, body.clone()).await),
        (409, "no_node_url")
    );
    let list = installers(&s).await;
    assert!(list["warning"]
        .as_str()
        .unwrap()
        .contains("--public-node-url"));
    assert_eq!(list["invites"], json!([]));

    s.run.stop().await;
    let url = "wss://node.example.com/agent";
    s.run = run_with(Some(url)).await.unwrap();
    assert_eq!(installers(&s).await["warning"], Value::Null);
    let r = download(&s, body).await;
    let (found, _) = setup::decode(&r.raw).unwrap().unwrap();
    assert_eq!(found.e[0].u, url);
}

#[tokio::test]
async fn invite_connects_many_until_revoked() {
    let s = with_agent().await;
    let (id, token) = invite(&s, "флешка").await;
    let keys: Vec<_> = (0..4).map(|_| generate_keypair().unwrap()).collect();
    let (mut a, mut b) = (s.connect(&keys[0]).await, s.connect(&keys[1]).await);
    let (x, y) = tokio::join!(
        hello(&mut a, "PC", Some(&token)),
        hello(&mut b, "PC", Some(&token))
    );
    for msg in [x, y] {
        assert!(matches!(msg, Control::Welcome(_)), "{msg:?}");
    }
    let names: BTreeSet<_> = s
        .machines()
        .await
        .iter()
        .map(|m| m["name"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(names, BTreeSet::from(["PC".to_owned(), "PC 2".to_owned()]));

    // `welcome` потерялся: та же машина приходит с тем же токеном и вторая не появляется.
    let (mut c, mut d) = (s.connect(&keys[0]).await, s.connect(&keys[0]).await);
    let again = tokio::join!(
        hello(&mut c, "PC", Some(&token)),
        hello(&mut d, "PC", Some(&token))
    );
    assert!(matches!(again, (Control::Welcome(_), Control::Welcome(_))));
    let used = |list: Value| list["invites"][0]["used"].clone();
    assert_eq!(used(installers(&s).await), 2);
    assert_eq!(s.machines().await.len(), 2);

    let path = format!("/installers/{id}");
    for _ in 0..2 {
        assert_eq!(s.api("DELETE", &path, Value::Null).await.status, 200);
    }
    let r = s.api("DELETE", "/installers/999", Value::Null).await;
    assert_eq!(r.status, 404);
    assert_eq!(installers(&s).await["invites"][0]["revoked"], true);
    let mut late = s.connect(&keys[2]).await;
    let msg = hello(&mut late, "PC", Some(&token)).await;
    assert_eq!(reject_code(msg), "bad_token");
    // Уже подключённые остаются, даже если всё ещё шлют токен.
    let mut old = s.connect(&keys[1]).await;
    let msg = hello(&mut old, "PC", Some(&token)).await;
    assert!(matches!(msg, Control::Welcome(_)));
    assert_eq!(used(installers(&s).await), 2);

    let log = audit(&s).await;
    let count = |what: &str| log.iter().filter(|(a, _)| a == what).count();
    assert_eq!((count("installer.revoke"), count("machine.enroll")), (1, 2));
    let enroll = log.iter().find(|(a, _)| a == "machine.enroll").unwrap();
    assert_eq!(enroll.1["detail"]["invite"], id);
    // Отзыв переживает перезапуск, рядом работает новое приглашение и строка подключения.
    let s = s.restart(Limits::default()).await;
    let mut late = s.connect(&keys[2]).await;
    let msg = hello(&mut late, "PC", Some(&token)).await;
    assert_eq!(reject_code(msg), "bad_token");
    let (_, token) = invite(&s, "новая").await;
    let mut agent = s.connect(&keys[2]).await;
    let msg = hello(&mut agent, "PC", Some(&token)).await;
    assert!(matches!(msg, Control::Welcome(_)));
    s.machine("строкой").await;
}

#[tokio::test]
async fn revoked_key_stays_revoked() {
    let s = with_agent().await;
    let (_, token) = invite(&s, "x").await;
    let (agent, key, m) = s.machine("pc").await;
    s.api("DELETE", &format!("/machines/{m}"), Value::Null)
        .await;
    drop(agent);
    let mut agent = s.connect(&key).await;
    let msg = hello(&mut agent, "pc", Some(&token)).await;
    assert_eq!(reject_code(msg), "revoked");
    let mut agent = s.connect(&key).await;
    assert_eq!(reject_code(ask(&mut agent, "pc").await), "revoked");
    assert!(pairings(&s).await.is_empty());
    assert_eq!(installers(&s).await["invites"][0]["used"], 0);
}

#[tokio::test]
async fn owner_accepts_by_code() {
    let s = Server::new().await;
    let key = generate_keypair().unwrap();
    let mut agent = s.connect(&key).await;
    let msg = agent
        .hello_with(json!({
            "hostname": format!("PC\u{202e}\n{}", "x".repeat(5000)), "pair": true,
            "privileged": true, "meta": {"user": "an\u{7}na"},
        }))
        .await;
    let p = pair(msg);
    assert!(p.code.len() == 4 && p.code.bytes().all(|b| b.is_ascii_digit()));
    assert!((895..=900).contains(&p.expires_in_s));
    // До решения машины нет нигде, а связь жива.
    agent.assert_alive().await;
    assert!(s.machines().await.is_empty());
    let list = pairings(&s).await;
    let one = &list[0];
    let host = one["hostname"].as_str().unwrap();
    assert!(host.starts_with("PCxx") && host.len() == 255);
    for (field, value) in [
        ("code", json!(p.code)),
        ("os", json!("linux")),
        ("arch", json!("x86_64")),
        ("ip", json!("127.0.0.1")),
        ("user", json!("anna")),
        ("privileged", json!(true)),
        ("online", json!(true)),
    ] {
        assert_eq!(one[field], value, "{field}");
    }
    let (from, to) = (&one["created_at"], &one["expires_at"]);
    assert_eq!(to.as_i64().unwrap() - from.as_i64().unwrap(), 900);
    assert_eq!(one.as_object().unwrap().len(), 11);

    agent.json(json!({"t": "future"})).await;
    assert!(matches!(agent.recv().await, Some(Control::Error(e)) if e.code == "unknown_type"));
    let r = answer(
        &s,
        &one["id"],
        json!({"decision": "accept", "name": "a\nb"}),
    )
    .await;
    assert_eq!(r.status, 400);

    // Двойной щелчок и вторая вкладка: одна машина и один ответ.
    let body = json!({"decision": "accept", "name": "Ноутбук"});
    let all =
        futures_util::future::join_all((0..6).map(|_| answer(&s, &one["id"], body.clone()))).await;
    assert!(all.iter().all(|r| r.status == 200 && r.body == all[0].body));
    assert!(matches!(agent.recv().await, Some(Control::Welcome(_))));
    let m = s.wait_online("Ноутбук").await;
    assert_eq!(all[0].body, json!({"machine": m}));
    let r = answer(&s, &one["id"], json!({"decision": "deny"})).await;
    assert_eq!(code(&r), (409, "already_decided"));
    assert!(pairings(&s).await.is_empty());
    assert_eq!(s.machines().await.len(), 1);
    let task = s.run_task(m).await;
    agent.expect_task(task).await;

    let log = audit(&s).await;
    let count = |what: &str| log.iter().filter(|(a, _)| a == what).count();
    assert_eq!((count("pair.request"), count("pair.accept")), (1, 1));
    let stored: String = s
        .db()
        .query_row("SELECT hello FROM machines", [], |r| r.get(0))
        .unwrap();
    assert!(!stored.contains("\"pair\""));

    // Известная машина с `pair` обходится без заявки.
    let mut again = s.connect(&key).await;
    assert!(matches!(ask(&mut again, "PC").await, Control::Welcome(_)));
    assert!(pairings(&s).await.is_empty());
}

#[tokio::test]
async fn request_survives_break() {
    let s = Server::new().await;
    let key = generate_keypair().unwrap();
    let (agent, first) = waiting(&s, &key, "pc").await;
    drop(agent);
    offline(&s).await;
    let id = pairings(&s).await[0]["id"].clone();
    // Вернулась с тем же ключом: та же заявка. Описание остаётся тем, что видел владелец.
    let (mut old, second) = waiting(&s, &key, "другое имя").await;
    assert_eq!(first.code, second.code);
    let list = pairings(&s).await;
    assert_eq!(
        (list.len(), &list[0]["id"], &list[0]["hostname"]),
        (1, &id, &json!("pc"))
    );
    // Второе соединение заменяет первое.
    let (agent, _) = waiting(&s, &key, "pc").await;
    old.assert_closed().await;
    drop(agent);
    offline(&s).await;
    // Ответ, пока машины нет, она узнаёт при возвращении.
    let r = answer(&s, &id, json!({"decision": "accept"})).await;
    assert_eq!(r.status, 200);
    let mut agent = s.connect(&key).await;
    assert!(matches!(ask(&mut agent, "pc").await, Control::Welcome(_)));
    s.wait_online("pc").await;

    let key = generate_keypair().unwrap();
    let (agent, _) = waiting(&s, &key, "vm").await;
    drop(agent);
    offline(&s).await;
    let id = pairings(&s).await[0]["id"].clone();
    for _ in 0..2 {
        let r = answer(&s, &id, json!({"decision": "deny"})).await;
        assert_eq!(r.status, 200);
    }
    let r = answer(&s, &id, json!({"decision": "accept"})).await;
    assert_eq!(code(&r), (409, "already_decided"));
    let mut agent = s.connect(&key).await;
    assert_eq!(reject_code(ask(&mut agent, "vm").await), "pair_denied");
    // Человек просит ещё раз: заявка новая.
    waiting(&s, &key, "vm").await;
    assert_ne!(pairings(&s).await[0]["id"], id);
    let log = audit(&s).await;
    let count = |what: &str| log.iter().filter(|(a, _)| a == what).count();
    assert_eq!((count("pair.request"), count("pair.deny")), (3, 1));
}

#[tokio::test]
async fn denied_and_forbidden() {
    let s = Server::new().await;
    let key = generate_keypair().unwrap();
    let (mut agent, _) = waiting(&s, &key, "pc").await;
    let id = pairings(&s).await[0]["id"].clone();
    answer(&s, &id, json!({"decision": "deny"})).await;
    let msg = agent.recv().await.unwrap();
    assert_eq!(reject_code(msg), "pair_denied");
    agent.assert_closed().await;
    assert!(s.machines().await.is_empty());

    // Всё, кроме ping, закрывает соединение.
    for bad in [
        json!({"t": "modules", "modules": []}),
        json!({"t": "update_get", "id": 1u64 << 52, "sha256": sha(b"x")}),
        json!({"t": "hello", "proto_min": 1, "proto_max": 1, "agent_version": "0.2.0",
               "hostname": "pc", "os": "linux", "arch": "x86_64"}),
    ] {
        let (mut agent, _) = waiting(&s, &key, "pc").await;
        agent.json(bad).await;
        agent.assert_closed().await;
    }
    let (mut agent, _) = waiting(&s, &key, "pc").await;
    agent.data(1, 1, b"x").await;
    agent.assert_closed().await;

    // Чужой Origin и чужие номера.
    let id = pairings(&s).await[0]["id"].clone();
    let cookie = format!("hc_session={}", s.cookie);
    for (path, body) in [
        (format!("/pairings/{id}"), json!({"decision": "accept"})),
        (
            "/installers/download".into(),
            json!({"target": LINUX, "kind": "code"}),
        ),
    ] {
        let headers = [("Origin", "https://evil.example"), ("Cookie", &cookie)];
        let path = format!("/api/v1{path}");
        let addr = s.run.panel_addr;
        let r = http(addr, "POST", &path, &headers, &body.to_string()).await;
        assert_eq!(code(&r), (403, "bad_origin"));
    }
    let r = answer(&s, &json!(1), json!({"decision": "accept"})).await;
    assert_eq!(r.status, 404);
    assert!(s.machines().await.is_empty());
    // После перезапуска прежний номер ни к чему не относится.
    let s = s.restart(Limits::default()).await;
    waiting(&s, &key, "pc").await;
    let r = answer(&s, &id, json!({"decision": "accept"})).await;
    assert_eq!(r.status, 404);
}

#[tokio::test]
async fn other_way_in_removes_request() {
    let s = Server::new().await;
    let key = generate_keypair().unwrap();
    let (mut old, _) = waiting(&s, &key, "pc").await;
    let id = pairings(&s).await[0]["id"].clone();
    let token = s.token("строкой").await;
    let mut agent = s.connect(&key).await;
    assert!(matches!(
        agent.hello(Some(&token)).await,
        Control::Welcome(_)
    ));
    old.assert_closed().await;
    assert!(pairings(&s).await.is_empty());
    let r = answer(&s, &id, json!({"decision": "accept"})).await;
    assert_eq!(r.status, 404);
}

#[tokio::test]
async fn requests_are_limited() {
    let s = Server::new().await;
    let mut held = Vec::new();
    let mut codes = BTreeSet::new();
    let keys: Vec<_> = (0..12).map(|_| generate_keypair().unwrap()).collect();
    for (i, key) in keys.iter().take(10).enumerate() {
        let ip = format!("10.0.0.{}", i / 3);
        let mut agent = Agent::connect_from(&s, &ip, key).await;
        assert!(codes.insert(pair(ask(&mut agent, "pc").await).code));
        held.push(agent);
        if i == 2 {
            let mut fourth = Agent::connect_from(&s, &ip, &keys[11]).await;
            let Control::Reject(r) = ask(&mut fourth, "pc").await else {
                panic!("четвёртая заявка с адреса принята");
            };
            assert_eq!((r.code.as_str(), r.retry_after_s), ("pair_busy", 60));
        }
    }
    let mut extra = Agent::connect_from(&s, "10.0.9.9", &keys[10]).await;
    assert_eq!(reject_code(ask(&mut extra, "pc").await), "pair_busy");
    // Своё место вернувшаяся машина не теряет, а после отказа оно свободно.
    let mut again = Agent::connect_from(&s, "10.0.9.9", &keys[0]).await;
    pair(ask(&mut again, "pc").await);
    let id = pairings(&s).await[5]["id"].clone();
    answer(&s, &id, json!({"decision": "deny"})).await;
    let mut extra = Agent::connect_from(&s, "10.0.9.9", &keys[10]).await;
    pair(ask(&mut extra, "pc").await);
    assert_eq!(pairings(&s).await.len(), 10);
}

#[tokio::test]
async fn request_expires() {
    let s = Server::with(Timing {
        pair: Duration::from_millis(600),
        handshake: Duration::from_millis(400),
        ..quick()
    })
    .await;
    let key = generate_keypair().unwrap();
    let (mut agent, _) = waiting(&s, &key, "pc").await;
    let id = pairings(&s).await[0]["id"].clone();
    // Срок рукопожатия на ожидание владельца не действует.
    tokio::time::sleep(Duration::from_millis(450)).await;
    agent.assert_alive().await;
    let msg = agent.recv().await.unwrap();
    assert_eq!(reject_code(msg), "pair_expired");
    agent.assert_closed().await;
    assert!(pairings(&s).await.is_empty());
    let r = answer(&s, &id, json!({"decision": "accept"})).await;
    assert_eq!(r.status, 404);
    waiting(&s, &key, "pc").await;
}

#[tokio::test]
async fn silent_newcomer_is_dropped() {
    let s = Server::with(Timing {
        dead_after: Duration::from_millis(300),
        ..quick()
    })
    .await;
    let key = generate_keypair().unwrap();
    let (mut agent, _) = waiting(&s, &key, "pc").await;
    agent.assert_closed().await;
    offline(&s).await;
}

async fn event(events: &mut Ws, kind: &str) {
    let want = json!({"t": kind}).to_string();
    let wait =
        async { while events.next().await.unwrap().unwrap().to_text().ok() != Some(&want) {} };
    tokio::time::timeout(Duration::from_secs(5), wait)
        .await
        .unwrap_or_else(|_| panic!("нет события {kind}"));
}

#[tokio::test]
async fn events_of_installer() {
    let s = with_agent().await;
    let mut events = s.ws("/events").await.unwrap();
    let (id, token) = invite(&s, "x").await;
    event(&mut events, "installer").await;
    let mut agent = s.connect(&generate_keypair().unwrap()).await;
    hello(&mut agent, "pc", Some(&token)).await;
    event(&mut events, "installer").await;
    s.api("DELETE", &format!("/installers/{id}"), Value::Null)
        .await;
    event(&mut events, "installer").await;
    let (agent, _) = waiting(&s, &generate_keypair().unwrap(), "vm").await;
    event(&mut events, "pairing").await;
    drop(agent);
    event(&mut events, "pairing").await;
    let id = pairings(&s).await[0]["id"].clone();
    answer(&s, &id, json!({"decision": "deny"})).await;
    event(&mut events, "pairing").await;
}

/// Задача на установку: номер, имя и версия модуля.
async fn install_task(agent: &mut Agent) -> (i64, String, String) {
    let Some(Control::Task(t)) = agent.recv().await else {
        panic!("нет задачи");
    };
    assert_eq!(
        (t.module.as_str(), t.action.as_str()),
        ("core", "module_install")
    );
    assert!(t.args["signature"].is_string());
    let m: Value = serde_json::from_str(t.args["manifest"].as_str().unwrap()).unwrap();
    let text = |k: &str| m[k].as_str().unwrap().to_owned();
    (t.id as i64, text("name"), text("version"))
}

fn left(s: &Server) -> i64 {
    s.db()
        .query_row("SELECT count(*) FROM setup", [], |r| r.get(0))
        .unwrap()
}

fn fast() -> Timing {
    Timing {
        task_grace: Duration::from_millis(300),
        ..quick()
    }
}

#[tokio::test]
async fn modules_are_installed() {
    let s = Server::with(fast()).await;
    add_agent(&s, "0.2.0", LINUX, b"agent").await;
    for name in ["exec", "files", "inventory", "power"] {
        add_module(&s, name, "1.10.0", true).await;
    }
    add_module(&s, "files", "1.9.0", true).await;
    add_module(&s, "files", "2.0.0", false).await;
    add_module(&s, "draft", "1.0.0", false).await;
    // Подпись есть, но сделана прежним ключом: так её помечает запуск с новым ключом.
    add_module(&s, "stale", "1.0.0", true).await;
    s.db()
        .execute("UPDATE modules SET signed = 0 WHERE name = 'stale'", [])
        .unwrap();
    let (_, token) = invite(&s, "x").await;
    let mut agent = s.connect(&generate_keypair().unwrap()).await;
    hello(&mut agent, "pc", Some(&token)).await;
    let mut names = BTreeSet::new();
    let mut ids = Vec::new();
    for _ in 0..3 {
        let (id, name, version) = install_task(&mut agent).await;
        assert_eq!(version, "1.10.0");
        names.insert(name);
        ids.push(id);
    }
    // Четвёртая ждёт места, и ошибка одной ей не мешает.
    agent.assert_alive().await;
    agent.done(ids[0], Status::Error).await;
    let (id, name, _) = install_task(&mut agent).await;
    names.insert(name);
    assert_eq!(names.len(), 4);
    ids.push(id);
    for id in &ids[1..] {
        agent.done(*id, Status::Ok).await;
        s.wait_state(*id, "ok").await;
    }
    assert_eq!(s.task(ids[0]).await["state"], "error");
    assert_eq!(left(&s), 0);
    tokio::time::sleep(Duration::from_millis(100)).await;
    agent.assert_alive().await;
    let log = audit(&s).await;
    let made: Vec<_> = log.iter().filter(|(a, _)| a == "task.create").collect();
    assert!(made.len() == 4 && made.iter().all(|(_, e)| e["actor"] == "server"));

    // Строка подключения и чужая система ничего не ставят сами.
    let (mut plain, ..) = s.machine("строкой").await;
    plain.assert_alive().await;
    let mut arm = s.connect(&generate_keypair().unwrap()).await;
    let extra = json!({"arch": "aarch64", "enroll_token": token});
    assert!(matches!(arm.hello_with(extra).await, Control::Welcome(_)));
    arm.assert_alive().await;
    assert_eq!(left(&s), 0);
}

#[tokio::test]
async fn modules_survive_restart() {
    let s = Server::with(fast()).await;
    for name in ["exec", "files"] {
        add_module(&s, name, "1.0.0", true).await;
    }
    let key = generate_keypair().unwrap();
    let (agent, _) = waiting(&s, &key, "pc").await;
    drop(agent);
    offline(&s).await;
    let id = pairings(&s).await[0]["id"].clone();
    answer(&s, &id, json!({"decision": "accept"})).await;
    // Перезапуск между подключением и установкой, затем посреди неё.
    let s = s.restart(Limits::default()).await;
    let mut agent = s.connect(&key).await;
    ask(&mut agent, "pc").await;
    let (first, name, _) = install_task(&mut agent).await;
    let (second, other, _) = install_task(&mut agent).await;
    agent.done(first, Status::Ok).await;
    s.wait_state(first, "ok").await;
    let s = s.restart(Limits::default()).await;
    assert_eq!(s.task(second).await["state"], "lost");
    let mut agent = s.connect(&key).await;
    ask(&mut agent, "pc").await;
    let (third, again, _) = install_task(&mut agent).await;
    assert!(again == other && other != name && third != second);
    agent.assert_alive().await;

    // Итог потерялся, но модуль встал: заново его не ставят.
    drop(agent);
    s.wait_state(third, "lost").await;
    let mut agent = s.connect(&key).await;
    let own = json!({"name": other, "version": "1.0.0",
                     "sha256": sha(format!("{other} 1.0.0").as_bytes())});
    agent.hello_with(json!({"modules": [own]})).await;
    agent.assert_alive().await;
    assert_eq!(left(&s), 0);
}

#[tokio::test]
async fn lost_install_is_not_endless() {
    let s = Server::new().await;
    add_module(&s, "exec", "1.0.0", true).await;
    let key = generate_keypair().unwrap();
    let (mut agent, _) = waiting(&s, &key, "pc").await;
    let id = pairings(&s).await[0]["id"].clone();
    answer(&s, &id, json!({"decision": "accept"})).await;
    agent.recv().await;
    for _ in 0..3 {
        let (task, ..) = install_task(&mut agent).await;
        drop(agent);
        s.wait_state(task, "lost").await;
        agent = s.connect(&key).await;
        agent.hello(None).await;
    }
    agent.assert_alive().await;
    assert_eq!(left(&s), 0);

    // Отозванной машине ставить нечего.
    let key = generate_keypair().unwrap();
    let (agent, _) = waiting(&s, &key, "vm").await;
    drop(agent);
    offline(&s).await;
    let id = pairings(&s).await[0]["id"].clone();
    let r = answer(&s, &id, json!({"decision": "accept"})).await;
    assert_eq!(left(&s), 1);
    let path = format!("/machines/{}", r.body["machine"]);
    s.api("DELETE", &path, Value::Null).await;
    assert_eq!(left(&s), 0);
}
