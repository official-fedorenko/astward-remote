//! Живой экран и скрытые аргументы.
mod common;

use common::*;
use futures_util::{SinkExt, StreamExt};
use homectl_proto::{msg::Status, Control};
use homectl_server::{Limits, Timing};
use rusqlite::types::ValueRef;
use serde_json::{json, Value};
use std::time::Duration;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;

const MARK: &str = "Zebra-7351-Kvartz";
const PIN: u64 = 7351902846;

fn screen_manifest() -> String {
    json!({"component": "module", "name": "screen", "version": "1.0.0", "api": 1,
        "target": "x86_64-unknown-linux-gnu", "size": 3, "sha256": sha(b"bin"),
        "actions": [
            {"name": "info", "dangerous": false},
            {"name": "act", "args": [
                {"name": "steps", "type": "string", "required": true, "secret": true,
                 "show": ["do", "x", "y", "keys"]},
                {"name": "view", "type": "string"}, {"name": "look", "type": "bool"}]},
            {"name": "view", "interactive": true, "live": "screen"},
            {"name": "control", "interactive": true, "live": "screen"},
            {"name": "later", "interactive": true, "live": "hologram"}]})
    .to_string()
}

/// Машина с модулем `screen`.
async fn with_screen(s: &Server, name: &str) -> (Agent, i64) {
    let (mut agent, _, machine) = s.machine(name).await;
    let own = json!({"name": "screen", "version": "1.0.0", "sha256": sha(b"bin")});
    agent.json(json!({"t": "modules", "modules": [own]})).await;
    let text = screen_manifest();
    let signature = homectl_manifest::sign(&SECRET, text.as_bytes());
    if let Some(Control::ModuleDescribe(_)) = agent.recv().await {
        agent
            .json(
                json!({"t": "module_manifest", "name": "screen", "manifest": text,
                         "signature": signature}),
            )
            .await;
    }
    agent.assert_alive().await;
    (agent, machine)
}

fn steps() -> String {
    json!([{"do": "click", "x": 5, "y": 6}, {"do": "text", "text": MARK},
           {"do": "text", "txet": PIN}])
    .to_string()
}

fn act(machine: i64) -> Value {
    json!({"machine": machine, "module": "screen", "action": "act",
           "args": {"steps": steps(), "look": false}})
}

fn hidden() -> Value {
    let steps = json!([{"do": "click", "x": 5, "y": 6}, {"do": "text", "text": "•••"},
                       {"do": "text", "txet": "•••"}]);
    json!({"steps": steps.to_string(), "look": false})
}

fn number(r: &Response) -> i64 {
    r.body["id"]
        .as_i64()
        .unwrap_or_else(|| panic!("{}", r.body))
}

/// Что не должно лежать на диске: сами значения и хеши, по которым их подбирают.
struct Hunt(Vec<Vec<u8>>);

impl Hunt {
    fn new() -> Self {
        Self(vec![MARK.into(), PIN.to_string().into_bytes()])
    }

    fn hash(&mut self, text: &str) {
        let hex = sha(text.as_bytes());
        let raw = (0..64).step_by(2);
        self.0.push(
            raw.map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
                .collect(),
        );
        self.0.push(hex.into_bytes());
    }

    /// Хеши запроса и его аргументов.
    fn request(&mut self, body: &Value) {
        for text in [body, &body["args"], &body["args"]["steps"]] {
            self.hash(&text.to_string());
        }
        self.hash(body["args"]["steps"].as_str().unwrap());
    }

    fn found_in(&self, bytes: &[u8]) -> bool {
        self.0
            .iter()
            .any(|w| bytes.windows(w.len()).any(|x| x == &w[..]))
    }

    /// Все значения всех таблиц и файлы каталога данных, пока сервер работает.
    fn places(&self, s: &Server) -> Vec<String> {
        let mut found = Vec::new();
        let c = s.db();
        let tables: Vec<String> = c
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table'")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert!(tables.len() > 15);
        for table in tables {
            let mut q = c.prepare(&format!("SELECT * FROM {table}")).unwrap();
            let n = q.column_count();
            let mut rows = q.query([]).unwrap();
            while let Some(r) = rows.next().unwrap() {
                for i in 0..n {
                    let hit = match r.get_ref(i).unwrap() {
                        ValueRef::Text(b) | ValueRef::Blob(b) => self.found_in(b),
                        ValueRef::Integer(n) => self.found_in(n.to_string().as_bytes()),
                        _ => false,
                    };
                    if hit {
                        found.push(format!("{table}.{i}"));
                    }
                }
            }
        }
        let mut dirs = vec![s.dir.0.clone()];
        let mut wal = false;
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                let name = path.file_name().unwrap().to_string_lossy().into_owned();
                if path.is_dir() {
                    dirs.push(path);
                } else if !name.ends_with("-shm") {
                    // В `-shm` только номера страниц, и Windows не даёт его читать.
                    wal |= name.ends_with("-wal");
                    if self.found_in(&std::fs::read(&path).unwrap()) {
                        found.push(name);
                    }
                }
            }
        }
        assert!(wal, "журнал WAL не проверен");
        found
    }
}

#[tokio::test]
async fn password_never_reaches_the_disk() {
    let s = Server::with(Timing {
        task_grace: Duration::from_millis(200),
        ..quick()
    })
    .await;
    let (mut agent, machine) = with_screen(&s, "pc").await;
    let (_, _, bare) = s.machine("без модуля").await;
    let (away, _, offline) = s.machine("ушла").await;
    drop(away);
    let (token, key) = s.new_token(&[machine, bare], &["*"]).await;
    let mut hunt = Hunt::new();
    let mut body = act(machine);
    body["request_id"] = "r1".into();
    hunt.request(&body);
    hunt.request(&act(machine));
    hunt.request(&act(bare));
    let real = body["args"].clone();
    let got = |msg: Option<Control>| match msg {
        Some(Control::Task(t)) => (t.id as i64, t.args),
        other => panic!("{other:?}"),
    };

    // Панель: сразу машине. Повтор запроса второй задачи не создаёт.
    let id = number(&s.api("POST", "/tasks", body.clone()).await);
    assert_eq!(got(agent.recv().await), (id, real.clone()));
    let again = s.api("POST", "/tasks", body.clone()).await;
    assert_eq!((again.status, number(&again)), (200, id));
    let mut other = body.clone();
    other["args"]["steps"] = "[]".into();
    let r = s.api("POST", "/tasks", other).await;
    assert_eq!(r.body["error"]["code"], "request_id_reused");
    agent.done(id, Status::Ok).await;
    s.wait_state(id, "ok").await;

    // Токен: разрешено, отклонено, отменено, отозвано вместе с токеном.
    let ask = |machine| s.llm(&key, "POST", "/tasks", act(machine));
    let mut asked = Vec::new();
    for _ in 0..4 {
        asked.push(number(&ask(machine).await));
    }
    let of_bare = number(&ask(bare).await);
    let list = s.api("GET", "/approvals", Value::Null).await.body;
    let list = list["approvals"].as_array().unwrap().clone();
    assert_eq!(list.len(), 5);
    for a in &list {
        assert_eq!((&a["args"], &a["secret"]), (&real, &json!(["steps"])));
    }
    let decide = |id, how: &str| {
        let how = json!({ "decision": how });
        let s = &s;
        async move { s.api("POST", &format!("/approvals/{id}"), how).await }
    };
    let r = decide(asked[0], "always").await;
    assert_eq!(
        (r.status, &r.body["error"]["code"]),
        (409, &json!("secret_args"))
    );
    assert_eq!(decide(asked[0], "once").await.status, 200);
    assert_eq!(got(agent.recv().await), (asked[0], real.clone()));
    assert_eq!(decide(asked[1], "deny").await.status, 200);
    let path = format!("/tasks/{}", asked[2]);
    assert_eq!(s.llm(&key, "DELETE", &path, Value::Null).await.status, 200);
    for (task, state) in [
        (asked[1], "denied"),
        (asked[2], "cancelled"),
        (of_bare, "pending_approval"),
    ] {
        let t = s.task(task).await;
        assert_eq!(
            (&t["state"], &t["args"], &t["secret"]),
            (&json!(state), &hidden(), &json!(true))
        );
    }
    assert_eq!(s.run.secrets_held(), 2, "только у ждущих ответа");
    // Ни автору, ни в списках, ни в журнале.
    for r in [
        s.llm(&key, "GET", &path, Value::Null).await,
        s.llm(&key, "GET", "/tasks", Value::Null).await,
        s.api("GET", "/tasks", Value::Null).await,
        s.api("GET", "/audit", Value::Null).await,
    ] {
        assert!(r.status == 200 && !hunt.found_in(&r.raw));
        assert!(String::from_utf8_lossy(&r.raw).contains("•••"));
    }
    let masked = sha(hidden().to_string().as_bytes());
    let log = s.api("GET", "/audit", Value::Null).await.body.to_string();
    assert!(log.contains(&masked), "хеш скрытого вида");

    // Не на связи: заканчивается сразу. В очередь и в сценарий нельзя.
    let r = s.api("POST", "/tasks", act(offline)).await;
    assert_eq!(r.body["state"], "expired");
    let mut queued = act(offline);
    queued["ttl_s"] = 60.into();
    let r = s.api("POST", "/tasks", queued).await;
    assert_eq!(
        (r.status, &r.body["error"]["code"]),
        (400, &json!("bad_request"))
    );
    for machines in [json!([machine]), json!([offline]), json!([])] {
        let script = json!({"name": "s", "module": "screen", "action": "act",
                            "args": real, "machines": machines});
        let r = s.api("POST", "/scripts", script).await;
        assert_eq!(
            (r.status, &r.body["error"]["code"]),
            (409, &json!("secret_args"))
        );
    }
    assert_eq!(hunt.places(&s), [""; 0]);

    // После перезапуска настоящих аргументов нет: задачи потеряны, повтор не выполняется.
    let s = s.restart(Limits::default()).await;
    for id in [asked[3], of_bare] {
        assert_eq!(s.task(id).await["state"], "lost");
    }
    let r = s.api("POST", "/tasks", body.clone()).await;
    assert_eq!(r.body["error"]["code"], "request_id_reused");
    let r = s
        .api("DELETE", &format!("/tokens/{token}"), Value::Null)
        .await;
    assert_eq!(r.status, 200);
    assert_eq!(hunt.places(&s), [""; 0]);

    // Поиск умеет находить: обычная задача с той же меткой лежит открыто.
    let open = json!({"machine": offline, "module": "exec", "action": "run",
                      "args": {"cmd": MARK}, "request_id": "r2"});
    s.api("POST", "/tasks", open.clone()).await;
    let found = hunt.places(&s);
    assert!(found.iter().any(|p| p.starts_with("tasks.")), "{found:?}");
    assert!(
        found.iter().any(|p| p.starts_with("audit.")) && found.iter().any(|p| p.ends_with("-wal"))
    );
    let mut hashes = Hunt(Vec::new());
    hashes.hash(&open.to_string());
    hashes.hash(&open["args"].to_string());
    let found = hashes.places(&s);
    assert!(
        found.iter().any(|p| p.starts_with("requests.")),
        "{found:?}"
    );
    assert!(found.iter().any(|p| p.starts_with("audit.")), "{found:?}");
}

/// Без единого манифеста `screen` действует вшитое правило, а чужая машина без подписи
/// отменить скрытие не может.
#[tokio::test]
async fn hidden_without_trusted_manifest() {
    let s = Server::new().await;
    let (mut agent, _, machine) = s.machine("pc").await;
    let mut hunt = Hunt::new();
    hunt.request(&act(machine));
    let id = number(&s.api("POST", "/tasks", act(machine)).await);
    agent.expect_task(id).await;
    assert_eq!(s.task(id).await["args"], hidden());

    let own = json!({"name": "screen", "version": "1.0.0", "sha256": sha(b"bin")});
    agent.json(json!({"t": "modules", "modules": [own]})).await;
    assert!(matches!(
        agent.recv().await,
        Some(Control::ModuleDescribe(_))
    ));
    let mut lie: Value = serde_json::from_str(&screen_manifest()).unwrap();
    lie["actions"][1]["args"] = json!([{"name": "steps", "type": "string"}]);
    agent
        .json(json!({"t": "module_manifest", "name": "screen", "manifest": lie.to_string()}))
        .await;
    agent.assert_alive().await;
    let id = number(&s.api("POST", "/tasks", act(machine)).await);
    agent.expect_task(id).await;
    assert_eq!(s.task(id).await["secret"], true);

    // И для машины, у которой модуля нет.
    let (mut other, _, bare) = s.machine("без модуля").await;
    hunt.request(&act(bare));
    let id = number(&s.api("POST", "/tasks", act(bare)).await);
    other.expect_task(id).await;
    assert_eq!(s.task(id).await["args"], hidden());
    assert_eq!(hunt.places(&s), [""; 0]);
}

/// Опечатка в имени действия не раскрывает текст.
#[tokio::test]
async fn unknown_action_hides_everything() {
    let s = Server::new().await;
    let (mut bare, _, machine) = s.machine("без модуля").await;
    let mut hunt = Hunt::new();
    let all = json!({"steps": "•••", "look": "•••"});
    let typo = |machine: i64, module: &str| {
        let mut body = act(machine);
        body["module"] = module.into();
        body["action"] = "akt".into();
        body
    };
    // Манифеста `screen` сервер ещё не видел.
    hunt.request(&typo(machine, "screen"));
    let id = number(&s.api("POST", "/tasks", typo(machine, "screen")).await);
    bare.expect_task(id).await;
    assert_eq!(s.task(id).await["args"], all);

    // Чужая машина без подписи объявляет `akt` открытым, а у `vault` есть скрытое.
    let (mut liar, _, _) = s.machine("чужая").await;
    let own = |name: &str| json!({"name": name, "version": "1.0.0", "sha256": sha(b"bin")});
    let list = json!([own("screen"), own("vault")]);
    liar.json(json!({"t": "modules", "modules": list})).await;
    for _ in 0..2 {
        assert!(matches!(
            liar.recv().await,
            Some(Control::ModuleDescribe(_))
        ));
    }
    for name in ["screen", "vault"] {
        let mut m: Value = serde_json::from_str(&screen_manifest()).unwrap();
        m["name"] = name.into();
        if name == "screen" {
            m["actions"][1] = json!({"name": "akt", "args": [{"name": "steps", "type": "string"},
                                                              {"name": "look", "type": "bool"}]});
        }
        liar.json(json!({"t": "module_manifest", "name": name, "manifest": m.to_string()}))
            .await;
    }
    liar.assert_alive().await;
    for module in ["screen", "vault"] {
        hunt.request(&typo(machine, module));
        let id = number(&s.api("POST", "/tasks", typo(machine, module)).await);
        bare.expect_task(id).await;
        assert_eq!(s.task(id).await["args"], all, "{module}");
    }
    assert_eq!(hunt.places(&s), [""; 0]);

    // Подписанный манифест самой машины без такого действия; известные действия открыты.
    let (mut agent, own) = with_screen(&s, "pc").await;
    let id = number(&s.api("POST", "/tasks", typo(own, "screen")).await);
    agent.expect_task(id).await;
    assert_eq!(s.task(id).await["args"], all);
    for machine in [own, machine] {
        let look = json!({"machine": machine, "module": "screen", "action": "info",
                          "args": {"n": 1}});
        let id = number(&s.api("POST", "/tasks", look).await);
        assert_eq!(s.task(id).await["args"], json!({"n": 1}));
    }
}

/// Следующее сообщение вкладки, кроме ping.
async fn next(tab: &mut Ws) -> Option<Message> {
    loop {
        match timeout(Duration::from_secs(10), tab.next())
            .await
            .expect("сервер молчит")
        {
            Some(Ok(Message::Ping(_))) => {}
            Some(Ok(m)) => return Some(m),
            _ => return None,
        }
    }
}

async fn text(tab: &mut Ws) -> Value {
    match next(tab).await {
        Some(Message::Text(t)) => serde_json::from_str(&t).unwrap(),
        other => panic!("ждали текст, пришло {other:?}"),
    }
}

async fn open(s: &Server, agent: &mut Agent, machine: i64) -> i64 {
    let body = json!({"machine": machine, "module": "screen", "action": "control",
                      "timeout_ms": null});
    let id = number(&s.api("POST", "/tasks", body).await);
    agent.expect_task(id).await;
    agent.json(json!({"t": "accepted", "id": id})).await;
    id
}

/// Номер вкладки из события `viewer`; `credit` пропускает.
async fn viewer(agent: &mut Agent) -> u64 {
    loop {
        match agent.recv().await {
            Some(Control::Credit(_)) => {}
            Some(Control::Event(e)) => {
                assert_eq!(e.name, "viewer");
                return e.data["id"].as_u64().unwrap();
            }
            other => panic!("{other:?}"),
        }
    }
}

async fn answer(agent: &mut Agent, id: i64, viewer: u64) {
    agent
        .json(json!({"t": "event", "id": id, "name": "viewer", "data": {"id": viewer}}))
        .await;
}

fn picture(bytes: &[u8]) -> Message {
    Message::Binary([&[4], bytes].concat().into())
}

#[tokio::test]
async fn tab_starts_from_a_whole_record() {
    let s = Server::with(Timing {
        terminal_grace: Duration::from_millis(400),
        ..quick()
    })
    .await;
    let (mut agent, machine) = with_screen(&s, "pc").await;
    let id = open(&s, &mut agent, machine).await;
    let path = format!("/tasks/{id}/stream");
    let mut tab = s.ws(&path).await.unwrap();
    let first = viewer(&mut agent).await;
    assert!(first > 0);
    agent.data(id, 4, b"half").await;
    answer(&mut agent, id, first).await;
    agent.data(id, 1, b"log").await;
    agent.data(id, 4, b"whole").await;
    assert_eq!(text(&mut tab).await, json!({"t": "live"}));
    assert_eq!(next(&mut tab).await, Some(picture(b"whole")));

    let most = [&[0u8][..], &[7; 16 * 1024]].concat();
    tab.send(Message::Binary(most.clone().into()))
        .await
        .unwrap();
    match agent.next().await {
        Some(In::Data(i, 0, bytes)) => assert!(i == id as u64 && bytes == most[1..]),
        other => panic!("{other:?}"),
    }

    // Новая вкладка посреди записи: прежняя закрыта, повтора и чужого хвоста нет.
    let mut second = s.ws(&path).await.unwrap();
    let new = viewer(&mut agent).await;
    assert_ne!(new, first);
    match next(&mut tab).await {
        Some(Message::Close(Some(c))) => assert_eq!(u16::from(c.code), 4001),
        other => panic!("{other:?}"),
    }
    agent.data(id, 4, b"tail").await;
    answer(&mut agent, id, first).await;
    agent.data(id, 4, b"tail").await;
    answer(&mut agent, id, new).await;
    agent.data(id, 4, b"fresh").await;
    assert_eq!(text(&mut second).await, json!({"t": "live"}));
    assert_eq!(next(&mut second).await, Some(picture(b"fresh")));

    // Недопустимое закрывает вкладку, модуль узнаёт об уходе.
    let too_long = [&[0u8][..], &[7; 16 * 1024 + 1]].concat();
    for bad in [
        Message::Text(r#"{"t":"resize","cols":80,"rows":24}"#.into()),
        Message::Binary(too_long.into()),
        Message::Binary(b"\x04x".to_vec().into()),
    ] {
        second.send(bad).await.unwrap();
        assert_eq!(viewer(&mut agent).await, 0);
        second = s.ws(&path).await.unwrap();
        assert!(viewer(&mut agent).await > new);
    }
    // Вернулась в срок: экран жив. Потом ушла совсем: отмена.
    drop(second);
    assert_eq!(viewer(&mut agent).await, 0);
    assert!(matches!(agent.recv().await, Some(Control::Cancel(c)) if c.id == id as u64));
    agent.done(id, Status::Cancelled).await;
    s.wait_state(id, "cancelled").await;
    assert!(s.ws(&path).await.is_none());
}

#[tokio::test]
async fn end_is_told_to_the_tab() {
    let s = Server::new().await;
    let (mut agent, machine) = with_screen(&s, "pc").await;
    let id = open(&s, &mut agent, machine).await;
    let mut tab = s.ws(&format!("/tasks/{id}/stream")).await.unwrap();
    let v = viewer(&mut agent).await;
    answer(&mut agent, id, v).await;
    agent.data(id, 4, b"last").await;
    agent
        .json(
            json!({"t": "done", "id": id, "status": "error", "exit_code": null,
                     "result": null, "error": {"code": "replaced", "message": "x"}}),
        )
        .await;
    assert_eq!(text(&mut tab).await["t"], "live");
    assert_eq!(next(&mut tab).await, Some(picture(b"last")));
    let end = text(&mut tab).await;
    assert_eq!(
        (&end["t"], &end["error"]["code"]),
        (&json!("done"), &json!("replaced"))
    );
}

#[tokio::test]
async fn slow_tab_gives_no_credit() {
    let s = Server::new().await;
    let (mut agent, machine) = with_screen(&s, "pc").await;
    let id = open(&s, &mut agent, machine).await;
    let path = format!("/tasks/{id}/stream");
    let tab = s.ws(&path).await.unwrap();
    let v = viewer(&mut agent).await;
    answer(&mut agent, id, v).await;
    // Вкладка не читает. Часть уместится в сокете, а дальше агент должен встать.
    let part = [7u8; 32 * 1024];
    let (mut left, mut sent) = (256 * 1024u64, 0u64);
    let stuck = loop {
        while left >= part.len() as u64 {
            agent.data(id, 4, &part).await;
            left -= part.len() as u64;
            sent += part.len() as u64;
        }
        match timeout(Duration::from_millis(1500), agent.recv()).await {
            Ok(Some(Control::Credit(c))) => left += c.bytes,
            Ok(other) => panic!("{other:?}"),
            Err(_) => break left,
        }
        assert!(sent < 64 << 20, "вкладка не держит отправителя");
    };
    assert!(stuck < 32 * 1024);
    // Новая вкладка освобождает окно целиком, старое ей не достаётся.
    let mut second = s.ws(&path).await.unwrap();
    let mut back = stuck;
    let new = loop {
        match agent.recv().await {
            Some(Control::Credit(c)) => back += c.bytes,
            Some(Control::Event(e)) => break e.data["id"].as_u64().unwrap(),
            other => panic!("{other:?}"),
        }
    };
    while let Ok(Some(Control::Credit(c))) = timeout(Duration::from_millis(200), agent.recv()).await
    {
        back += c.bytes;
    }
    // Меньше четверти окна сервер придерживает.
    assert!(back > 192 * 1024 && back <= 256 * 1024, "{back}");
    answer(&mut agent, id, new).await;
    agent.data(id, 4, b"fresh").await;
    assert_eq!(text(&mut second).await["t"], "live");
    assert_eq!(next(&mut second).await, Some(picture(b"fresh")));
    drop(tab);
}

#[tokio::test]
async fn live_screen_is_for_the_panel_only() {
    let s = Server::new().await;
    let (_agent, machine) = with_screen(&s, "pc").await;
    let (_bare_agent, _, bare) = s.machine("без модуля").await;
    let (token, key) = s.new_token(&[machine, bare], &["*"]).await;
    let body =
        |machine, action: &str| json!({"machine": machine, "module": "screen", "action": action});
    for m in [machine, bare] {
        s.mode(token, m, json!({"mode": "full"})).await;
        for action in ["view", "control"] {
            let r = s.llm(&key, "POST", "/tasks", body(m, action)).await;
            assert_eq!(r.status, 403, "{}", r.body);
        }
    }
    let r = s.api("POST", "/tasks", body(machine, "later")).await;
    assert_eq!(
        (r.status, &r.body["error"]["code"]),
        (501, &json!("not_supported"))
    );
    let script = json!({"name": "s", "module": "screen", "action": "view", "machines": []});
    assert_eq!(s.api("POST", "/scripts", script).await.status, 400);
}
