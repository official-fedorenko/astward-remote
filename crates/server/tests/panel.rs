mod common;

use base64::{engine::general_purpose::STANDARD, Engine};
use common::*;
use futures_util::StreamExt;
use homectl_server::{enroll, init, reset_admin, Enrolled, KdfParams, Timing};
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
    let Ok(Enrolled::Connect {
        line,
        loopback: true,
    }) = enroll(dir, "Ноутбук", ttl, None)
    else {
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

#[tokio::test]
async fn revoke_survives_lost_client() {
    let s = Server::new().await;
    let (mut agent, _, id) = s.machine("pc").await;
    s.slow_down("UPDATE OF revoked_at ON machines");
    s.abandoned("DELETE", &format!("/machines/{id}"), &[], b"")
        .await;
    agent.assert_closed().await;
}

#[tokio::test]
async fn repeated_revoke_still_disconnects() {
    let s = Server::new().await;
    let (mut agent, _, id) = s.machine("pc").await;
    s.db()
        .execute("UPDATE machines SET revoked_at = 1", [])
        .unwrap();
    let r = s
        .api("DELETE", &format!("/machines/{id}"), Value::Null)
        .await;
    assert_eq!(r.status, 404);
    agent.assert_closed().await;
}

#[tokio::test]
async fn flood_does_not_lock_owner_out() {
    let dir = TempDir::new();
    let slow = homectl_server::KdfParams::new(8 * 1024, 2, 1, None).unwrap();
    let secret = init(&dir.0, PASSWORD, slow).unwrap().totp_secret;
    let s = Server {
        run: run_in(
            &dir.0,
            homectl_server::Timing {
                login_delay: Duration::ZERO,
                ..quick()
            },
        )
        .await,
        dir,
        secret,
        cookie: String::new(),
    };
    let home = [("X-Forwarded-For", "8.8.8.8")];
    let r = s.login(PASSWORD, &totp(&s.secret, 0), &home).await;
    assert_eq!(r.status, 200);
    let flood = futures_util::future::join_all((0..60).map(|i| {
        let s = &s;
        async move {
            let mut refused = 0;
            for n in 0.. {
                let ip = format!("10.{}.{}.{i}", n / 250, n % 250);
                let from = [("X-Forwarded-For", ip.as_str())];
                let r = s.login("неверный пароль", "000000", &from).await;
                assert!(matches!(r.status, 401 | 429));
                refused += u32::from(r.status == 429);
                assert!(
                    refused < 2000,
                    "очередь не ограничена или владелец не вошёл"
                );
            }
        }
    }));
    let owner = async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        // Поток не прекращается, а для незнакомых адресов мест в очереди нет.
        let stranger = [("X-Forwarded-For", "9.9.9.9")];
        let mut refused = 0;
        for _ in 0..5 {
            let r = s.login("неверный пароль", "000000", &stranger).await;
            refused += u32::from(r.status == 429);
        }
        assert!(refused > 0);
        s.login(PASSWORD, &totp(&s.secret, 1), &home).await.status
    };
    tokio::select! {
        _ = flood => unreachable!(),
        status = owner => assert_eq!(status, 200),
    }
}

#[tokio::test]
async fn enroll_warns_about_loopback() {
    let s = Server::new().await;
    let r = s.api("POST", "/enroll", json!({"name": "pc"})).await;
    assert!(r.body["warning"].is_string());
}

#[tokio::test]
async fn closed_stderr_does_not_kill_server() {
    use std::process::{Command, Stdio};
    let dir = TempDir::new();
    init(&dir.0, PASSWORD, weak_kdf()).unwrap();
    let free = |_| {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap()
    };
    let (panel, agents) = (free(0), free(1));
    // Не CARGO_BIN_EXE: при сборке в WSL для Windows там путь Linux.
    let name = format!("homectl-server{}", std::env::consts::EXE_SUFFIX);
    let test = std::env::current_exe().unwrap();
    let mut places = test.ancestors().map(|dir| dir.join(&name));
    let bin = places.find(|p| p.is_file()).unwrap();
    let mut child = Command::new(bin)
        .arg("--data")
        .arg(&dir.0)
        .args([
            "--panel",
            &panel.to_string(),
            "--agents",
            &agents.to_string(),
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    drop(child.stderr.take());
    let mut up = false;
    for _ in 0..200 {
        if tokio::net::TcpStream::connect(panel).await.is_ok() {
            up = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let exited = child.try_wait().unwrap();
    let _ = child.kill();
    let _ = child.wait();
    assert!(up && exited.is_none(), "{exited:?}");
}

#[tokio::test]
async fn panel_files() {
    let s = Server::bare(quick()).await;
    let addr = s.run.panel_addr;
    for (path, kind) in [
        ("/", "text/html; charset=utf-8"),
        ("/assets/app.js", "text/javascript; charset=utf-8"),
        ("/assets/theme.js", "text/javascript; charset=utf-8"),
        ("/assets/vendor/xterm.css", "text/css; charset=utf-8"),
        ("/assets/icon.svg", "image/svg+xml"),
        ("/assets/manifest.webmanifest", "application/manifest+json"),
        ("/manifest.webmanifest", "application/manifest+json"),
    ] {
        let r = http(addr, "GET", path, &[], "").await;
        assert_eq!((r.status, r.header("content-type")), (200, Some(kind)));
        assert!(!r.raw.is_empty());
        assert_eq!(r.header("cache-control"), Some("no-cache"));
        assert!(r.header("content-security-policy").is_some());
        let tag = r.header("etag").unwrap();
        let again = http(addr, "GET", path, &[("If-None-Match", tag)], "").await;
        assert_eq!((again.status, again.raw.len()), (304, 0));
    }
    for path in ["/assets/../server.key", "/assets/README.md", "/index.html"] {
        assert_eq!(http(addr, "GET", path, &[], "").await.status, 404, "{path}");
    }
    let r = http(addr, "GET", "/api/v1/machines", &[], "").await;
    assert_eq!(r.header("cache-control"), Some("no-store"));
}

#[tokio::test]
async fn slow_headers_are_cut() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let s = Server::bare(homectl_server::Timing {
        headers: Duration::from_millis(400),
        handshake: Duration::from_millis(400),
        ..quick()
    })
    .await;
    for addr in [s.run.panel_addr, s.run.agents_addr] {
        // Ничего, половина запроса и простой после ответа.
        for first in ["", "GET / HT", "GET / HTTP/1.1\r\nHost: x\r\n\r\n"] {
            let mut tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
            tcp.write_all(first.as_bytes()).await.unwrap();
            let mut all = Vec::new();
            let read = tokio::time::timeout(Duration::from_secs(5), tcp.read_to_end(&mut all));
            assert!(read.await.is_ok(), "соединение держится: {first:?}");
        }
    }
}

#[tokio::test]
async fn admin_reset() {
    let s = Server::with(Timing {
        ping_every: Duration::from_millis(50),
        ..quick()
    })
    .await;
    let (mut agent, _, machine) = s.machine("pc").await;
    let (_, key) = s.new_token(&[machine], &["*"]).await;
    let mut events = s.ws("/events").await.unwrap();
    let dir = &s.dir.0;
    let server_key = std::fs::read(dir.join("server.key")).unwrap();
    assert!(reset_admin(dir, "короткий", weak_kdf()).is_err());
    assert_eq!(s.machines().await.len(), 1, "отказ ничего не меняет");

    let new = "совсем другой пароль";
    let secret = reset_admin(dir, new, weak_kdf()).unwrap().totp_secret;
    assert_ne!(secret, s.secret);
    let r = s.api("GET", "/machines", Value::Null).await;
    assert_eq!(r.status, 401);
    let closed = async { while let Some(Ok(_)) = events.next().await {} };
    tokio::time::timeout(Duration::from_secs(5), closed)
        .await
        .expect("открытая вкладка пережила сброс");
    for (password, secret) in [(PASSWORD, &s.secret), (PASSWORD, &secret), (new, &s.secret)] {
        let r = s.login(password, &totp(secret, 1), &[]).await;
        assert_eq!(r.status, 401);
    }

    // Машина, токен LLM и ключ сервера остались.
    agent.assert_alive().await;
    let list = s.llm(&key, "GET", "/machines", Value::Null).await;
    assert_eq!(list.body["machines"][0]["online"], true);
    assert_eq!(std::fs::read(dir.join("server.key")).unwrap(), server_key);
    assert!(
        init(dir, new, weak_kdf()).is_err(),
        "init не перезаписывает"
    );

    let r = s.login(new, &totp(&secret, 0), &[]).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let (count, detail): (i64, Option<String>) = s
        .db()
        .query_row(
            "SELECT count(*), max(detail) FROM audit WHERE action = 'admin.reset' AND actor = 'local'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!((count, detail.as_deref()), (1, Some("null")));
}

#[tokio::test]
async fn admin_reset_needs_init() {
    let dir = TempDir::new();
    assert!(reset_admin(&dir.0, PASSWORD, weak_kdf()).is_err());
    assert!(!dir.0.exists());
}

/// Старый пароль проверяется долго, и сброс успевает раньше.
#[tokio::test]
async fn login_begun_before_reset_fails() {
    let dir = TempDir::new();
    let slow = KdfParams::new(64 * 1024, 40, 1, None).unwrap();
    let secret = init(&dir.0, PASSWORD, slow).unwrap().totp_secret;
    let s = Server {
        run: run_in(&dir.0, quick()).await,
        secret,
        cookie: String::new(),
        dir,
    };
    let reset = async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let dir = s.dir.0.clone();
        let work = move || reset_admin(&dir, "совсем другой пароль", weak_kdf()).is_ok();
        assert!(tokio::task::spawn_blocking(work).await.unwrap());
        Instant::now()
    };
    let login = async {
        let r = s.login(PASSWORD, &totp(&s.secret, 0), &[]).await;
        (r.status, Instant::now())
    };
    let ((status, answered), done) = tokio::join!(login, reset);
    assert!(done < answered, "сброс не успел, проверка ничего не значит");
    assert_eq!(status, 401);
    let sessions: i64 = s
        .db()
        .query_row("SELECT count(*) FROM sessions", [], |r| r.get(0))
        .unwrap();
    assert_eq!(sessions, 0);
}

#[test]
fn test_directory_is_removed_even_after_panic() {
    for fail in [false, true] {
        let (tx, rx) = std::sync::mpsc::channel();
        let test = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                let s = Server::new().await;
                let _machine = s.machine("pc").await;
                tx.send(s.dir.0.clone()).unwrap();
                assert!(!fail, "так и задумано");
            });
        });
        assert_eq!(test.join().is_err(), fail);
        assert!(!rx.recv().unwrap().exists());
    }
}
