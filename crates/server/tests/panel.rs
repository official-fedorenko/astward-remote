mod common;

use base64::{engine::general_purpose::STANDARD, Engine};
use common::*;
use homectl_server::{enroll, init, Enrolled};
use serde_json::{json, Value};
use std::time::{Duration, Instant};

#[tokio::test]
async fn login_session_and_logout() {
    let mut s = Server::bare(quick()).await;
    let code = totp(&s.secret, 0);
    let r = s.login(PASSWORD, &code, &[]).await;
    assert_eq!(r.status, 200);
    let cookie = r.header("set-cookie").unwrap();
    for part in ["HttpOnly", "SameSite=Strict", "Path=/", "Max-Age=2592000"] {
        assert!(cookie.contains(part), "{cookie}");
    }
    assert!(!cookie.contains("Secure"), "http на loopback");
    let csp = r.header("content-security-policy").unwrap();
    assert!(csp.contains("script-src 'self';") && csp.contains("style-src 'self' 'unsafe-inline'"));
    s.cookie = r.session();
    assert_eq!(s.api("GET", "/machines", Value::Null).await.status, 200);

    // Тот же код ещё действует по времени, но уже потрачен.
    let replay = s.login(PASSWORD, &code, &[]).await;
    let wrong = s.login("неверный пароль!", &totp(&s.secret, 1), &[]).await;
    assert_eq!((replay.status, wrong.status), (401, 401));
    assert_eq!(replay.body, wrong.body, "ответы неразличимы");
    // Неверный пароль не тратит код.
    let next = s.login(PASSWORD, &totp(&s.secret, 1), &[]).await;
    assert_eq!(next.status, 200);

    assert_eq!(s.api("POST", "/logout", Value::Null).await.status, 200);
    assert_eq!(s.api("GET", "/machines", Value::Null).await.status, 401);
}

#[tokio::test]
async fn origin_is_required_for_changes() {
    let s = Server::new().await;
    let cookie = format!("hc_session={}", s.cookie);
    let cookie = ("Cookie", cookie.as_str());
    let addr = s.run.panel_addr;
    let body = r#"{"name":"pc"}"#;
    let evil = ("Origin", "https://evil.example");
    for headers in [
        vec![cookie],
        vec![cookie, evil],
        vec![cookie, ("Origin", "null")],
    ] {
        let r = http(addr, "POST", "/api/v1/enroll", &headers, body).await;
        assert_eq!(
            (r.status, &r.body["error"]["code"]),
            (403, &json!("bad_origin"))
        );
    }
    let login = json!({"password": PASSWORD, "totp": totp(&s.secret, 1)}).to_string();
    let r = http(addr, "POST", "/api/v1/login", &[evil], &login).await;
    assert_eq!(r.status, 403);
    // Чтение без Origin разрешено: браузер его в GET не шлёт.
    let r = http(addr, "GET", "/api/v1/machines", &[cookie], "").await;
    assert_eq!(r.status, 200);
}

#[tokio::test]
async fn closed_without_session_and_bounded() {
    let s = Server::new().await;
    let addr = s.run.panel_addr;
    let origin = s.origin();
    let origin = ("Origin", origin.as_str());
    for (method, path) in [
        ("GET", "/api/v1/machines"),
        ("POST", "/api/v1/enroll"),
        ("POST", "/api/v1/tasks"),
        ("GET", "/api/v1/tasks/1"),
        ("DELETE", "/api/v1/tasks/1"),
        ("DELETE", "/api/v1/machines/1"),
        ("GET", "/api/v1/audit"),
    ] {
        let r = http(
            addr,
            method,
            path,
            &[origin, ("Cookie", "hc_session=x")],
            "{}",
        )
        .await;
        assert_eq!(r.status, 401, "{method} {path}");
    }
    assert_eq!(http(addr, "GET", "/agent", &[], "").await.status, 404);
    let agents = s.run.agents_addr;
    assert_eq!(
        http(agents, "GET", "/api/v1/machines", &[], "")
            .await
            .status,
        404
    );
    let r = s
        .api(
            "POST",
            "/tasks",
            json!({"machine": 1, "module": "x".repeat(200_000)}),
        )
        .await;
    assert_eq!(r.status, 413);
    let r = s.api("POST", "/enroll", json!({"name": "a\nb"})).await;
    assert_eq!(r.status, 400);
    assert_eq!(s.api("GET", "/tasks/999", Value::Null).await.status, 404);
    assert_eq!(s.api("DELETE", "/tasks/999", Value::Null).await.status, 404);
}

#[tokio::test]
async fn login_limit_is_per_address() {
    let s = Server::bare(quick()).await;
    let from = |ip: &'static str| [("X-Forwarded-For", ip)];
    // Начало списка подделывает клиент: предел считается по последнему адресу.
    for (i, ip) in [
        "1.1.1.1, 9.9.9.9",
        "2.2.2.2, 9.9.9.9",
        "9.9.9.9",
        "9.9.9.9",
        "9.9.9.9",
    ]
    .into_iter()
    .enumerate()
    {
        let r = s.login("неверный пароль", "000000", &from(ip)).await;
        assert_eq!(r.status, 401, "попытка {i}");
    }
    let r = s
        .login(PASSWORD, &totp(&s.secret, 0), &from("9.9.9.9"))
        .await;
    assert_eq!(r.status, 429);

    // Общий порог превышен: владелец с другого адреса входит, но медленнее.
    for net in 1..=4 {
        for _ in 0..4 {
            let ip = format!("10.0.0.{net}");
            let r = s
                .login("неверный пароль", "000000", &[("X-Forwarded-For", &ip)])
                .await;
            assert_eq!(r.status, 401);
        }
    }
    let begin = Instant::now();
    let r = s
        .login(PASSWORD, &totp(&s.secret, 0), &from("8.8.8.8"))
        .await;
    assert_eq!(r.status, 200);
    assert!(begin.elapsed() >= Duration::from_millis(300));
}

#[tokio::test]
async fn local_enroll_next_to_running_server() {
    let s = Server::new().await;
    let dir = &s.dir.0;
    let ttl = Duration::from_secs(3600);
    let Ok(Enrolled::Connect(line)) = enroll(dir, "Ноутбук", ttl, None) else {
        panic!("нет строки подключения");
    };
    let line = decode_connect(&line);
    assert_eq!(line["e"][0]["k"], s.run.server_key);
    let own = "A".repeat(43);
    assert!(matches!(
        enroll(dir, "vm", ttl, Some(&own)),
        Ok(Enrolled::OwnToken { server_key }) if server_key == s.run.server_key
    ));
    for bad in ["короткий", &"A".repeat(44), &"+".repeat(43)] {
        assert!(enroll(dir, "vm", ttl, Some(bad)).is_err());
    }
    for (token, name) in [(line["t"].as_str().unwrap(), "Ноутбук"), (&own, "vm")] {
        let key = homectl_noise::generate_keypair().unwrap();
        let mut agent = s.connect(&key).await;
        assert!(matches!(
            agent.hello(Some(token)).await,
            homectl_proto::Control::Welcome(_)
        ));
        s.wait_online(name).await;
    }
    assert!(
        enroll(dir, "vm", ttl, Some(&own)).is_err(),
        "уже использован"
    );
    let log = s.api("GET", "/audit?limit=500", Value::Null).await.body;
    assert!(!log.to_string().contains(&own));
}

#[tokio::test]
async fn data_dir_and_restart() {
    let dir = TempDir::new();
    assert!(enroll(&dir.0, "pc", Duration::from_secs(1), None).is_err());
    assert!(!dir.0.exists(), "без init ничего не создаётся");
    assert!(init(&dir.0, "короткий", weak_kdf()).is_err());

    // Готовый ключ берётся как есть.
    let key = homectl_noise::generate_keypair().unwrap();
    std::fs::create_dir_all(&dir.0).unwrap();
    let text = format!("{}\n", STANDARD.encode(key.private));
    std::fs::write(dir.0.join("server.key"), &text).unwrap();
    init(&dir.0, PASSWORD, weak_kdf()).unwrap();
    assert!(init(&dir.0, PASSWORD, weak_kdf()).is_err(), "второй init");
    assert_eq!(
        std::fs::read_to_string(dir.0.join("server.key")).unwrap(),
        text
    );
    for _ in 0..2 {
        let run = run_in(&dir.0, quick()).await;
        assert_eq!(run.server_key, STANDARD.encode(key.public));
        run.stop().await;
    }
}
