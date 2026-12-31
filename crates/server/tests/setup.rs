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
    assert_eq!(
        (&list["min_agent"], &list["pairing"]),
        (&json!("0.2.0"), &json!(true))
    );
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

    assert!(s.machines().await.iter().all(|m| m["invite"] == id));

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
    // Номер отозванного приглашения у машин остаётся.
    let invites: Vec<_> = s
        .machines()
        .await
        .iter()
        .map(|m| m["invite"].clone())
        .collect();
    assert_eq!(invites, [json!(id), json!(id), json!(id + 1), Value::Null]);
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

async fn all_online(s: &Server, want: usize) {
    for _ in 0..500 {
        let list = pairings(s).await;
        if list.iter().filter(|p| p["online"] == true).count() == want {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("на связи не {want}");
}

async fn hosts(s: &Server) -> Vec<String> {
    let list = pairings(s).await;
    list.iter()
        .map(|p| p["hostname"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn closed_windows_give_way() {
    let s = Server::new().await;
    let ask_from = |ip: &'static str, host: &'static str| {
        let s = &s;
        async move {
            let mut a = Agent::connect_from(s, ip, &generate_keypair().unwrap()).await;
            let reply = ask(&mut a, host).await;
            (a, reply)
        }
    };
    // Три закрытых окна не мешают четвёртому, уходит самое старое.
    for host in ["a1", "a2", "a3"] {
        pair(ask_from("10.0.0.1", host).await.1);
    }
    all_online(&s, 0).await;
    let (_a4, reply) = ask_from("10.0.0.1", "a4").await;
    pair(reply);
    assert_eq!(hosts(&s).await, ["a2", "a3", "a4"]);

    // Мест нет вообще: сначала уступает заявка с того же адреса, хотя есть и старее.
    let mut live = Vec::new();
    for (ip, hosts) in [
        ("10.0.0.2", ["b1", "b2", "b3"]),
        ("10.0.0.3", ["c1", "c2", "c3"]),
    ] {
        for host in hosts {
            live.push(ask_from(ip, host).await.0);
        }
    }
    // Предел адреса чужими ушедшими заявками не обходится.
    let (_, reply) = ask_from("10.0.0.2", "b4").await;
    assert_eq!(reject_code(reply), "pair_busy");
    pair(ask_from("10.0.0.4", "d1").await.1);
    all_online(&s, 7).await;
    let (_d2, reply) = ask_from("10.0.0.4", "d2").await;
    pair(reply);
    let now = hosts(&s).await;
    assert!(now.len() == 10 && now[0] == "a2" && !now.contains(&"d1".into()));
    // Своих ушедших нет: уступает самая старая из общих.
    for (host, gone) in [("e1", "a2"), ("e2", "a3")] {
        let (agent, reply) = ask_from("10.0.0.5", host).await;
        pair(reply);
        live.push(agent);
        let now = hosts(&s).await;
        assert!(now.len() == 10 && !now.contains(&gone.into()), "{now:?}");
    }
    // Живые не уступают никому.
    let (_, reply) = ask_from("10.0.0.6", "f1").await;
    assert_eq!(reject_code(reply), "pair_busy");
    for agent in &mut live {
        agent.assert_alive().await;
    }
}

#[tokio::test]
async fn journal_of_requests_is_bounded() {
    let s = Server::new().await;
    for _ in 0..70 {
        let before = pairings(&s).await;
        let (agent, _) = waiting(&s, &generate_keypair().unwrap(), "pc").await;
        drop(agent);
        all_online(&s, 0).await;
        assert!(before.len() <= 3);
    }
    let log = audit(&s).await;
    assert_eq!(log.iter().filter(|(a, _)| a == "pair.request").count(), 60);
}

#[tokio::test]
async fn owner_turns_requests_off() {
    let s = with_agent().await;
    let mut events = s.ws("/events").await.unwrap();
    let switch = |s: &Server, on: bool| {
        let body = json!({"enabled": on});
        let (origin, cookie) = (s.origin(), format!("hc_session={}", s.cookie));
        let addr = s.run.panel_addr;
        async move {
            let headers = [("Origin", origin.as_str()), ("Cookie", cookie.as_str())];
            let path = "/api/v1/installers/pairing";
            let r = http(addr, "PUT", path, &headers, &body.to_string()).await;
            assert_eq!(r.status, 200);
        }
    };
    let (gone, key) = (generate_keypair().unwrap(), generate_keypair().unwrap());
    drop(waiting(&s, &gone, "ушла").await);
    let (mut agent, _) = waiting(&s, &key, "pc").await;
    let id = pairings(&s).await[1]["id"].clone();
    switch(&s, false).await;
    switch(&s, false).await;
    event(&mut events, "installer").await;
    assert_eq!(reject_code(agent.recv().await.unwrap()), "pair_off");
    agent.assert_closed().await;
    assert!(pairings(&s).await.is_empty());
    let r = answer(&s, &id, json!({"decision": "accept"})).await;
    assert_eq!(r.status, 404);
    // Запоминается, а файлы «без кода» и строка подключения работают.
    let s = s.restart(Limits::default()).await;
    assert_eq!(installers(&s).await["pairing"], false);
    for key in [&key, &gone] {
        let mut agent = s.connect(key).await;
        assert_eq!(reject_code(ask(&mut agent, "pc").await), "pair_off");
    }
    let (_, token) = invite(&s, "x").await;
    let mut agent = s.connect(&key).await;
    let msg = hello(&mut agent, "pc", Some(&token)).await;
    assert!(matches!(msg, Control::Welcome(_)));
    s.machine("строкой").await;
    // Своя машина с `pair` входит и при выключенном приёме.
    let mut agent = s.connect(&key).await;
    assert!(matches!(ask(&mut agent, "pc").await, Control::Welcome(_)));

    switch(&s, true).await;
    assert_eq!(installers(&s).await["pairing"], true);
    waiting(&s, &gone, "vm").await;
    let log = audit(&s).await;
    let set: Vec<_> = log
        .iter()
        .filter(|(a, _)| a == "installer.pairing")
        .map(|(_, e)| e["detail"]["enabled"].clone())
        .collect();
    assert_eq!(set, [json!(true), json!(false)]);
    let r = s.api("PUT", "/installers/pairing", json!({})).await;
    assert_eq!(r.status, 400);
}

#[tokio::test]
async fn installer_connection_gets_no_tasks() {
    let s = Server::with(Timing {
        handshake: Duration::from_millis(1500),
        ..fast()
    })
    .await;
    add_agent(&s, "0.2.0", LINUX, b"agent").await;
    add_module(&s, "exec", "1.0.0", true).await;
    let (_, token) = invite(&s, "x").await;
    let by_token = json!({"hostname": "pc", "enroll_token": token, "temporary": true});
    let by_code = json!({"hostname": "vm", "pair": true, "temporary": true});
    for (i, extra) in [by_token, by_code].into_iter().enumerate() {
        let key = generate_keypair().unwrap();
        let mut setup = s.connect(&key).await;
        let mut msg = setup.hello_with(extra.clone()).await;
        if let Control::Pair(_) = msg {
            let id = pairings(&s).await[0]["id"].clone();
            answer(&s, &id, json!({"decision": "accept"})).await;
            msg = setup.recv().await.unwrap();
        }
        assert!(matches!(msg, Control::Welcome(_)));
        let m = s.machines().await[i].clone();
        assert_eq!(
            (&m["online"], &m["hostname"]),
            (&json!(false), &extra["hostname"])
        );
        assert!(m["last_seen"].as_i64().unwrap() > 1_700_000_000);
        let id = m["id"].as_i64().unwrap();
        let queued = json!({"machine": id, "module": "exec", "action": "run", "ttl_s": 600});
        let queued = s.api("POST", "/tasks", queued).await.body["id"].as_i64();
        // Общий обход очереди и модулей за это время прошёл несколько раз.
        tokio::time::sleep(Duration::from_millis(150)).await;
        let (tries, count): (i64, i64) = s
            .db()
            .query_row("SELECT sum(tries), count(*) FROM setup", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!((tries, count), (0, 1));
        // Настоящий агент входит, пока установщик ещё не ушёл, и получает всё с первой попытки.
        let mut agent = s.connect(&key).await;
        agent.hello(None).await;
        agent.expect_task(queued.unwrap()).await;
        let (task, ..) = install_task(&mut agent).await;
        // Установщик поверх работающего агента его не отключает.
        let mut again = s.connect(&key).await;
        assert!(matches!(
            again.hello_with(json!({"temporary": true})).await,
            Control::Welcome(_)
        ));
        agent.assert_alive().await;
        assert_eq!(s.machines().await[i]["online"], true);
        agent.done(task, Status::Ok).await;
        s.wait_state(task, "ok").await;
        assert_eq!(setup.recv().await, None);
    }
    let stored: String = s
        .db()
        .query_row("SELECT group_concat(hello) FROM machines", [], |r| r.get(0))
        .unwrap();
    assert!(!stored.contains("temporary"));

    // С чужим протоколом обновление установщику не предлагают.
    add_agent(&s, "0.9.0", LINUX, b"newer").await;
    let mut old = s.connect(&generate_keypair().unwrap()).await;
    let extra = json!({"proto_min": 9, "proto_max": 9, "enroll_token": token, "temporary": true});
    assert!(matches!(old.hello_with(extra).await, Control::Reject(r) if !r.update));
    old.assert_closed().await;
    assert_eq!(s.machines().await[2]["update"], Value::Null);
}

/// Починка: установщик приходит с ключом машины, у которой уже есть модули и обновление.
#[tokio::test]
async fn installer_keeps_what_agent_told() {
    let s = with_agent().await;
    let (_, key, id) = s.machine("pc").await;
    let mut agent = s.connect(&key).await;
    let modules = json!({"modules": [{"name": "exec", "version": "1.0.0"}]});
    agent.hello_with(modules).await;
    let offered = json!({"version": "0.3.0", "state": "offered", "at": 5, "loading": true});
    let change = "UPDATE machines SET last_seen = 5, last_update = ?";
    s.db().execute(change, [offered.to_string()]).unwrap();
    let mut setup = s.connect(&key).await;
    let extra = json!({"temporary": true, "hostname": "new", "agent_version": "0.2.0"});
    assert!(matches!(setup.hello_with(extra).await, Control::Welcome(_)));
    let m = s.machines().await[0].clone();
    assert_eq!((&m["id"], &m["hostname"]), (&json!(id), &json!("new")));
    assert!(m["last_seen"].as_i64().unwrap() > 5);
    assert_eq!(m["modules"][0]["name"], "exec");
    assert_eq!(m["update"]["state"], "offered");
    // А сам агент обрыв загрузки подтверждает.
    s.connect(&key).await.hello(None).await;
    assert_eq!(s.machines().await[0]["update"]["state"], "refused");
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

async fn put_link(s: &Server, body: Value) -> Response {
    s.api("PUT", "/installers/link", body).await
}

/// Как чужой браузер: без cookie и `Origin`.
async fn get(s: &Server, path: &str) -> Response {
    http(s.run.panel_addr, "GET", path, &[], "").await
}

fn token_in(r: &Response) -> String {
    assert_eq!(r.status, 200, "{}", r.head);
    setup::decode(&r.raw).unwrap().unwrap().0.t.unwrap()
}

/// Новая машина приходит с этим токеном.
async fn join(s: &Server, token: &str) -> Control {
    let mut agent = s.connect(&generate_keypair().unwrap()).await;
    hello(&mut agent, "pc", Some(token)).await
}

#[tokio::test]
async fn open_link() {
    let s = with_agent().await;
    let link = installers(&s).await["link"].clone();
    let own = |path: &str| format!("{}{path}", s.origin());
    assert_eq!(
        link,
        json!({"enabled": false, "invite": null,
               "android_code": own("/get/android/code"),
               "urls": {"windows": own("/get"), "linux": own("/get/linux"),
                        "android": own("/get/android")}})
    );
    for path in ["/get", "/get/linux"] {
        let r = get(&s, path).await;
        assert_eq!(r.status, 404);
        assert_eq!(r.header("content-type"), Some("text/html; charset=utf-8"));
        assert_eq!(r.header("x-robots-tag"), Some("noindex"));
        assert_eq!(r.header("cache-control"), Some("no-store"));
        assert!(String::from_utf8_lossy(&r.raw).contains("Ссылка выключена"));
    }
    assert_eq!(get(&s, "/get/android").await.status, 404);

    for bad in [
        json!({}),
        json!({"enabled": false}),
        json!({"enabled": true, "revoke": true}),
        json!({"enabled": true, "days": 1}),
    ] {
        assert_eq!(code(&put_link(&s, bad).await), (400, "bad_request"));
    }
    // Токену LLM и без входа переключатель закрыт.
    let (_, key) = s.new_token(&[], &["*"]).await;
    let on = json!({"enabled": true});
    let r = s.llm(&key, "PUT", "/installers/link", on.clone()).await;
    assert_eq!(code(&r), (403, "panel_only"));
    let path = "/api/v1/installers/link";
    let origin = s.origin();
    let headers = [("Origin", origin.as_str())];
    let r = http(s.run.panel_addr, "PUT", path, &headers, &on.to_string()).await;
    assert_eq!(r.status, 401);
    assert_eq!(installers(&s).await["link"]["enabled"], false);

    for _ in 0..2 {
        assert_eq!(put_link(&s, on.clone()).await.status, 200);
    }
    let list = installers(&s).await;
    let id = list["link"]["invite"].as_i64().unwrap();
    assert_eq!(list["link"]["enabled"], true);
    assert_eq!(list["invites"].as_array().unwrap().len(), 1);
    assert_eq!(
        (&list["invites"][0]["id"], &list["invites"][0]["name"]),
        (&json!(id), &json!("Ссылка"))
    );

    let before = audit(&s).await.len();
    let r = get(&s, "/get/linux").await;
    let token = token_in(&r);
    assert!(r.raw.starts_with(b"agent"));
    assert_eq!(r.header("x-robots-tag"), Some("noindex"));
    assert_eq!(r.header("cache-control"), Some("no-store"));
    assert_eq!(r.header("content-length").unwrap(), r.raw.len().to_string());
    let name = r.header("content-disposition").unwrap();
    assert!(name.ends_with("''astward-remote-setup"));
    assert_eq!(token_in(&get(&s, "/get/linux").await), token);
    // Сборки для Windows ещё нет, а новая попадает в файл сама.
    let r = get(&s, "/get").await;
    assert_eq!(r.status, 404);
    assert!(String::from_utf8_lossy(&r.raw).contains("Windows"));
    add_agent(&s, "0.2.1", WINDOWS, b"MZ").await;
    let r = get(&s, "/get").await;
    assert!(r.raw.starts_with(b"MZ"));
    assert!(r
        .header("content-disposition")
        .unwrap()
        .ends_with("''astward-remote-setup.exe"));
    assert_eq!(token_in(&r), token);
    // Прибавилась только загрузка сборки: скачивания записей не оставляют.
    assert_eq!(audit(&s).await.len(), before + 1);
    assert_eq!(installers(&s).await["invites"].as_array().unwrap().len(), 1);

    // Приглашение из файла настоящее.
    assert!(matches!(join(&s, &token).await, Control::Welcome(_)));
    assert_eq!(s.machines().await[0]["invite"], id);

    // Выключение без отзыва: скачанные файлы работают, включение возвращает то же приглашение.
    let s = s.restart(Limits::default()).await;
    assert_eq!(token_in(&get(&s, "/get").await), token);
    let off = |revoke: bool| json!({"enabled": false, "revoke": revoke});
    assert_eq!(put_link(&s, off(false)).await.status, 200);
    assert_eq!(get(&s, "/get").await.status, 404);
    assert!(matches!(join(&s, &token).await, Control::Welcome(_)));
    put_link(&s, on.clone()).await;
    assert_eq!(token_in(&get(&s, "/get").await), token);

    // С отзывом: файлы больше никого не подключают, следующее включение даёт новое.
    assert_eq!(put_link(&s, off(true)).await.status, 200);
    assert_eq!(get(&s, "/get").await.status, 404);
    assert_eq!(reject_code(join(&s, &token).await), "bad_token");
    let list = installers(&s).await;
    assert_eq!(list["link"]["invite"], Value::Null);
    assert_eq!(list["invites"][0]["revoked"], true);
    put_link(&s, on.clone()).await;
    let second = token_in(&get(&s, "/get").await);
    assert_ne!(second, token);

    // Отзыв из общего списка выключает ссылку.
    let id = installers(&s).await["link"]["invite"].as_i64().unwrap();
    let path = format!("/installers/{id}");
    assert_eq!(s.api("DELETE", &path, Value::Null).await.status, 200);
    let link = installers(&s).await["link"].clone();
    assert_eq!(
        (&link["enabled"], &link["invite"]),
        (&json!(false), &Value::Null)
    );
    assert_eq!(get(&s, "/get").await.status, 404);
    assert_eq!(reject_code(join(&s, &second).await), "bad_token");

    // Чужой отзыв ссылку не трогает.
    put_link(&s, on).await;
    let (other, _) = invite(&s, "флешка").await;
    s.api("DELETE", &format!("/installers/{other}"), Value::Null)
        .await;
    let third = token_in(&get(&s, "/get").await);

    let log = audit(&s).await;
    let mut switched: Vec<_> = log
        .iter()
        .filter(|(a, _)| a == "installer.link")
        .map(|(_, e)| e["detail"]["enabled"].as_bool().unwrap())
        .collect();
    switched.reverse();
    assert_eq!(switched, [true, false, true, false, true, false, true]);
    let seen = json!([
        log.iter().map(|(_, e)| e).collect::<Vec<_>>(),
        installers(&s).await
    ])
    .to_string();
    for token in [token, second, third] {
        assert!(!seen.contains(&token));
    }
}

#[tokio::test]
async fn android_app_carries_the_setup() {
    use homectl_proto::apk;
    let s = with_agent().await;
    // Без файла на сервере: страница, а не пустой ответ.
    let r = get(&s, "/get/android").await;
    assert_eq!(r.status, 404);
    assert!(String::from_utf8_lossy(&r.raw).contains("Android"));
    assert_eq!(installers(&s).await["android"], false);

    let file = s.dir.0.join("app.apk");
    let s = s.restart_with(|c| c.android_apk = Some(file.clone())).await;
    std::fs::write(&file, b"MZ").unwrap();
    assert_eq!(get(&s, "/get/android").await.status, 500);
    std::fs::write(&file, fake_apk()).unwrap();
    assert_eq!(installers(&s).await["android"], true);
    let setup = |r: &Response| {
        assert_eq!(r.status, 200, "{}", r.head);
        let kind = "application/vnd.android.package-archive";
        assert_eq!(r.header("content-type"), Some(kind));
        assert_eq!(r.header("content-length").unwrap(), r.raw.len().to_string());
        let name = r.header("content-disposition").unwrap();
        assert!(name.ends_with("''astward-remote.apk"));
        apk::read(&r.raw).unwrap().unwrap()
    };
    // Ссылки выключены: приложение то же, но попросит подтверждения.
    assert!(setup(&get(&s, "/get/android").await).t.is_none());
    put_link(&s, json!({"enabled": true})).await;
    let open = setup(&get(&s, "/get/android").await);
    let token = open.t.unwrap();
    assert!(open.e[0].u.starts_with("ws://"));
    assert!(matches!(join(&s, &token).await, Control::Welcome(_)));
    assert!(setup(&get(&s, "/get/android/code").await).t.is_none());

    // Из панели: своё приглашение, как у файлов для компьютеров.
    let order = |body: Value| s.api("POST", "/installers/download", body);
    let target = "aarch64-linux-android";
    let r = order(json!({"kind": "code", "target": target})).await;
    assert!(setup(&r).t.is_none());
    let r = order(json!({"kind": "open", "target": target, "name": "мама"})).await;
    let own = setup(&r).t.unwrap();
    assert_ne!(own, token);
    assert!(matches!(join(&s, &own).await, Control::Welcome(_)));
}

#[tokio::test]
async fn link_has_hourly_limit() {
    let s = with_agent().await;
    put_link(&s, json!({"enabled": true})).await;
    let id = installers(&s).await["link"]["invite"].as_i64().unwrap();
    let token = token_in(&get(&s, "/get/linux").await);
    let answers = futures_util::future::join_all((0..15).map(|i| {
        let (s, token) = (&s, &token);
        async move {
            // С одного адреса столько соединений сразу сервер не держит.
            let ip = format!("10.0.1.{i}");
            let mut agent = Agent::connect_from(s, &ip, &generate_keypair().unwrap()).await;
            hello(&mut agent, "pc", Some(token)).await
        }
    }))
    .await;
    let mut taken = 0;
    for msg in answers {
        match msg {
            Control::Welcome(_) => taken += 1,
            Control::Reject(r) => {
                assert_eq!(r.code, "link_busy");
                assert!((3500..=3600).contains(&r.retry_after_s), "{r:?}");
            }
            other => panic!("{other:?}"),
        }
    }
    assert_eq!((taken, s.machines().await.len()), (10, 10));
    assert_eq!(installers(&s).await["invites"][0]["used"], 10);
    // Перезапуск и выключение счёт не обнуляют, обычных файлов предел не касается.
    let s = s.restart(Limits::default()).await;
    put_link(&s, json!({"enabled": false, "revoke": false})).await;
    assert_eq!(reject_code(join(&s, &token).await), "link_busy");
    let (_, other) = invite(&s, "флешка").await;
    for _ in 0..11 {
        assert!(matches!(join(&s, &other).await, Control::Welcome(_)));
    }
    // Одна из машин подключилась больше часа назад.
    s.db()
        .execute(
            "UPDATE machines SET created_at = created_at - 3700
             WHERE id = (SELECT min(id) FROM machines WHERE invite_id = ?)",
            [id],
        )
        .unwrap();
    assert!(matches!(join(&s, &token).await, Control::Welcome(_)));
    assert_eq!(reject_code(join(&s, &token).await), "link_busy");
}

#[tokio::test]
async fn link_addresses_are_checked_at_start() {
    let dir = TempDir::new();
    homectl_server::init(&dir.0, PASSWORD, weak_kdf()).unwrap();
    let run = |url: &str| {
        start(Config {
            panel: "127.0.0.1:0".parse().unwrap(),
            agents: "127.0.0.1:0".parse().unwrap(),
            public_links: [("linux".to_owned(), url.to_owned())].into(),
            ..Config::new(&dir.0)
        })
    };
    assert!(run("example.com/linux").await.is_err());
    run("https://example.com/linux").await.unwrap().stop().await;
}
