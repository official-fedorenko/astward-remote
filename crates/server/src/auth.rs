//! Вход в панель: пароль и TOTP, сессии в cookie, ограничение попыток.

use crate::{
    api::{detached, ApiError, Json, Parsed},
    assistants,
    db::{self, Audit},
    init::MAX_PASSWORD,
    llm,
    net::{client_ip, rate_key},
    totp,
    util::{lock, now, random_token, sha256},
    App, Shared,
};
use argon2::{Argon2, PasswordHash, PasswordVerifier};
use axum::{
    extract::{ConnectInfo, Request, State},
    http::{header, HeaderMap, HeaderValue, Method, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
    Extension,
};
use rusqlite::OptionalExtension;
use serde::Deserialize;
use serde_json::json;
use std::{
    net::{IpAddr, SocketAddr},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::Semaphore;

const COOKIE: &str = "hc_session";
const SESSION_S: i64 = 30 * 24 * 3600;
/// Срок продлевается не чаще раза в час, иначе каждый запрос писал бы в базу.
const RENEW_AFTER_S: i64 = 3600;

const WINDOW: Duration = Duration::from_secs(15 * 60);
const MAX_PER_ADDR: usize = 5;
const SLOW_AFTER: usize = 20;

/// Кто выполняет запрос.
#[derive(Clone)]
pub struct Actor {
    pub name: String,
    pub ip: String,
    /// Пустая у токена.
    pub session: Vec<u8>,
    /// Запрос от LLM, а не из панели.
    pub token: Option<i64>,
}

impl Actor {
    pub fn audit<'a>(&'a self, action: &'a str) -> Audit<'a> {
        Audit {
            actor: &self.name,
            ip: Some(&self.ip),
            action,
            ..Default::default()
        }
    }
}

/// argon2 занимает память и ядро, поэтому сразу идёт не больше двух проверок: одна для адресов,
/// с которых уже входили, и одна для всех остальных. Поток чужих попыток не вытеснит владельца.
pub struct Logins {
    failures: Mutex<Attempts>,
    known: Mutex<Vec<IpAddr>>,
    for_known: Arc<Semaphore>,
    for_others: Arc<Semaphore>,
    /// Места в очереди остальных; сверх них сразу `429`.
    queue: Semaphore,
}

const MAX_QUEUE: usize = 16;
const MAX_KNOWN: usize = 16;

impl Logins {
    /// `known`: адреса недавних удачных входов.
    pub fn new(known: Vec<String>) -> Self {
        let known = known.iter().filter_map(|ip| ip.parse().ok());
        Self {
            failures: Mutex::default(),
            known: Mutex::new(known.map(rate_key).collect()),
            for_known: Arc::new(Semaphore::new(1)),
            for_others: Arc::new(Semaphore::new(1)),
            queue: Semaphore::new(MAX_QUEUE),
        }
    }

    fn is_known(&self, ip: IpAddr) -> bool {
        lock(&self.known).contains(&rate_key(ip))
    }

    fn succeeded(&self, ip: IpAddr) {
        lock(&self.failures).succeeded(ip);
        let key = rate_key(ip);
        let mut known = lock(&self.known);
        known.retain(|k| *k != key);
        known.insert(0, key);
        known.truncate(MAX_KNOWN);
    }
}

/// Последние адреса, с которых входили: после перезапуска они тоже считаются знакомыми.
pub fn known_addresses(c: &rusqlite::Connection, at: i64) -> rusqlite::Result<Vec<String>> {
    c.prepare(
        "SELECT ip FROM audit WHERE action = 'login' AND at > ? AND ip IS NOT NULL
         GROUP BY ip ORDER BY max(id) DESC LIMIT 16",
    )?
    .query_map([at - SESSION_S], |r| r.get(0))?
    .collect()
}

/// Тяжёлая работа вне потоков tokio. Разрешение уходит вместе с ней: если клиент отключится,
/// обработчик исчезнет, а она продолжится и должна оставаться посчитанной.
async fn heavy<T: Send + 'static>(
    permits: &Arc<Semaphore>,
    work: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    let permit = permits.clone().acquire_owned().await.ok()?;
    let done = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        work()
    });
    done.await.ok()
}

#[derive(Default)]
pub struct Attempts(Vec<(Instant, IpAddr)>);

impl Attempts {
    /// Попытка заранее считается неудачной, иначе параллельные запросы обошли бы предел.
    /// Возвращает число неудач со всех адресов.
    pub fn reserve(&mut self, at: Instant, ip: IpAddr) -> Option<usize> {
        self.0.retain(|(t, _)| at.duration_since(*t) < WINDOW);
        let key = rate_key(ip);
        if self.0.iter().filter(|(_, k)| *k == key).count() >= MAX_PER_ADDR {
            return None;
        }
        self.0.push((at, key));
        Some(self.0.len())
    }

    pub fn succeeded(&mut self, ip: IpAddr) {
        let key = rate_key(ip);
        self.0.retain(|(_, k)| *k != key);
    }
}

#[derive(Deserialize)]
pub struct Login {
    password: String,
    totp: String,
}

pub fn too_many(message: &str) -> ApiError {
    ApiError::new(StatusCode::TOO_MANY_REQUESTS, "too_many_attempts", message)
}

pub async fn login(
    State(app): State<Shared>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Parsed(body): Parsed<Login>,
) -> Result<Response, ApiError> {
    if !app.origin.matches(&headers) {
        return Err(ApiError::bad_origin());
    }
    let ip = client_ip(peer, &headers);
    let known = app.logins.is_known(ip);
    let Some(total) = lock(&app.logins.failures).reserve(Instant::now(), ip) else {
        return Err(too_many("слишком много попыток, подождите 15 минут"));
    };
    // Чужие неудачи только замедляют вход: запереть ими владельца нельзя.
    let flood = total > SLOW_AFTER;
    if flood && !known {
        tokio::time::sleep(app.timing.login_delay).await;
    }

    let admin = app
        .db
        .call(|c| {
            c.query_row("SELECT password_hash, totp_secret FROM admin", [], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?))
            })
            .optional()
        })
        .await?;
    let (hash, secret) = admin.ok_or_else(ApiError::internal)?;
    let _place = if known {
        None
    } else {
        let place = app.logins.queue.try_acquire();
        Some(place.map_err(|_| too_many("сервер занят проверкой входа, повторите позже"))?)
    };
    let permits = if known {
        &app.logins.for_known
    } else {
        &app.logins.for_others
    };
    let password = body.password;
    let password_ok = password.len() <= MAX_PASSWORD
        && heavy(permits, move || {
            PasswordHash::new(&hash).is_ok_and(|h| {
                Argon2::default()
                    .verify_password(password.as_bytes(), &h)
                    .is_ok()
            })
        })
        .await
        .unwrap_or(false);

    let token = random_token().map_err(|_| ApiError::internal())?;
    let session = sha256(token.as_bytes());
    let given = body.totp;
    let ok = app
        .db
        .call(move |c| {
            let at = now();
            let (last, current): (_, Vec<u8>) =
                c.query_row("SELECT totp_last_step, totp_secret FROM admin", [], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })?;
            // Пока проверялся пароль, `reset-admin` мог его сменить.
            let step = totp::verify(&secret, &given, at, last)
                .filter(|_| password_ok && current == secret);
            if let Some(step) = step {
                c.execute("UPDATE admin SET totp_last_step = ?", [step])?;
                c.execute(
                    "INSERT INTO sessions (hash, created_at, expires_at) VALUES (?, ?, ?)",
                    (session, at, at + SESSION_S),
                )?;
            }
            // Журнал нельзя чистить, поэтому поток подборов в него не пишем.
            if step.is_some() || !flood {
                db::audit(
                    c,
                    at,
                    Audit {
                        actor: "panel",
                        ip: Some(&ip.to_string()),
                        action: if step.is_some() {
                            "login"
                        } else {
                            "login.failed"
                        },
                        ..Default::default()
                    },
                )?;
            }
            Ok(step.is_some())
        })
        .await?;
    if !ok {
        return Err(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "bad_credentials",
            "неверный пароль или код",
        ));
    }
    app.logins.succeeded(ip);
    let mut response = Json(StatusCode::OK, json!({"ok": true})).into_response();
    set_cookie(&app, &mut response, &token, SESSION_S);
    Ok(response)
}

pub async fn logout(
    State(app): State<Shared>,
    Extension(actor): Extension<Actor>,
) -> Result<Response, ApiError> {
    let work = app.clone();
    detached(async move {
        let session = actor.session.clone();
        work.db
            .call(move |c| {
                c.execute("DELETE FROM sessions WHERE hash = ?", [&actor.session])?;
                db::audit(c, now(), actor.audit("logout"))
            })
            .await?;
        work.hub.logout(&session);
        work.events.logout(&session);
        Ok(())
    })
    .await?;
    let mut response = Json(StatusCode::OK, json!({"ok": true})).into_response();
    set_cookie(&app, &mut response, "", 0);
    Ok(response)
}

/// Пропускает только с живой сессией; изменяющие запросы ещё и с верным `Origin`.
pub async fn require_session(
    State(app): State<Shared>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    mut request: Request,
    next: Next,
) -> Response {
    // Токену закрыто всё, что не разрешено явно: такие маршруты сюда не попадают.
    if bearer(request.headers()).is_some() {
        return ApiError::new(
            StatusCode::FORBIDDEN,
            "panel_only",
            "этот запрос доступен только из панели",
        )
        .into_response();
    }
    let ip = client_ip(peer, request.headers());
    let Some(token) = cookie(request.headers()) else {
        return ApiError::unauthorized().into_response();
    };
    let session = sha256(token.as_bytes());
    let checked = app.db.call({
        let session = session.clone();
        move |c| check_session(c, &session, now())
    });
    let renewed = match checked.await {
        Ok(Some(renewed)) => renewed,
        Ok(None) => return ApiError::unauthorized().into_response(),
        Err(_) => return ApiError::internal().into_response(),
    };
    let reading = matches!(*request.method(), Method::GET | Method::HEAD);
    if !reading && !app.origin.matches(request.headers()) {
        return ApiError::bad_origin().into_response();
    }
    request.extensions_mut().insert(Actor {
        name: "panel".into(),
        ip: ip.to_string(),
        session,
        token: None,
    });
    let mut response = next.run(request).await;
    // Выход уже поставил свою пустую cookie.
    if renewed && !response.headers().contains_key(header::SET_COOKIE) {
        set_cookie(&app, &mut response, &token, SESSION_S);
    }
    response
}

/// Маршруты, открытые и панели, и токенам LLM.
pub async fn session_or_token(
    state: State<Shared>,
    peer: ConnectInfo<SocketAddr>,
    mut request: Request,
    next: Next,
) -> Response {
    let Some(token) = bearer(request.headers()) else {
        return require_session(state, peer, request, next).await;
    };
    // Неясно, чьи права применять.
    if cookie(request.headers()).is_some() {
        return ApiError::bad_request("cookie и Authorization вместе").into_response();
    }
    let ip = client_ip(peer.0, request.headers());
    let app = &state.0;
    let found = app.db.call(move |c| {
        let at = now();
        let Some((id, name)) = llm::find(c, &token, at)? else {
            return Ok(None);
        };
        Ok(Some((id, name, assistants::used(c, id, at)?)))
    });
    let (id, name) = match found.await {
        Ok(Some((id, name, first))) => {
            if first {
                app.events.token(id);
            }
            (id, name)
        }
        Ok(None) => return ApiError::unauthorized().into_response(),
        Err(_) => return ApiError::internal().into_response(),
    };
    if !app.rates.allow(id, Instant::now()) {
        return ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limited",
            "слишком много запросов, повторите позже",
        )
        .into_response();
    }
    request.extensions_mut().insert(Actor {
        name: format!("token:{id} {name}"),
        ip: ip.to_string(),
        session: Vec::new(),
        token: Some(id),
    });
    next.run(request).await
}

/// `Some` и при непонятном токене: такой запрос точно не от панели.
fn bearer(headers: &HeaderMap) -> Option<String> {
    headers.get_all(header::AUTHORIZATION).iter().find_map(|v| {
        let v = v.as_bytes();
        let (scheme, token) = v.split_at_checked(6)?;
        scheme
            .eq_ignore_ascii_case(b"bearer")
            .then(|| String::from_utf8_lossy(token).trim().to_owned())
    })
}

/// Проверка для открытых WebSocket. Срок не продлевает: иначе забытая вкладка держала бы
/// сессию вечно.
pub async fn session_alive(app: &App, hash: &[u8]) -> bool {
    let hash = hash.to_vec();
    let alive = app.db.call(move |c| {
        c.query_row(
            "SELECT EXISTS (SELECT 1 FROM sessions WHERE hash = ? AND expires_at > ?)",
            (hash, now()),
            |r| r.get(0),
        )
    });
    alive.await.unwrap_or(false)
}

/// `Some(true)`: срок продлён, cookie надо выдать заново.
fn check_session(c: &rusqlite::Connection, hash: &[u8], at: i64) -> rusqlite::Result<Option<bool>> {
    let expires: Option<i64> = c
        .query_row(
            "SELECT expires_at FROM sessions WHERE hash = ? AND expires_at > ?",
            (hash, at),
            |r| r.get(0),
        )
        .optional()?;
    let Some(expires) = expires else {
        return Ok(None);
    };
    let renew = expires < at + SESSION_S - RENEW_AFTER_S;
    if renew {
        c.execute(
            "UPDATE sessions SET expires_at = ? WHERE hash = ?",
            (at + SESSION_S, hash),
        )?;
    }
    Ok(Some(renew))
}

fn cookie(headers: &HeaderMap) -> Option<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find(|(name, value)| *name == COOKIE && !value.is_empty())
        .map(|(_, value)| value.to_owned())
}

fn set_cookie(app: &App, response: &mut Response, token: &str, max_age: i64) {
    let secure = if app.origin.secure_cookie {
        "; Secure"
    } else {
        ""
    };
    let text =
        format!("{COOKIE}={token}; Path=/; HttpOnly; SameSite=Strict; Max-Age={max_age}{secure}");
    if let Ok(value) = HeaderValue::from_str(&text) {
        response.headers_mut().insert(header::SET_COOKIE, value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attempts_limit_one_address_only() {
        let mut a = Attempts::default();
        let t = Instant::now();
        let ip = |n: u8| IpAddr::from([10, 0, 0, n]);
        for _ in 0..5 {
            assert!(a.reserve(t, ip(1)).is_some());
        }
        assert_eq!(a.reserve(t, ip(1)), None);
        for n in 2..=10 {
            for _ in 0..5 {
                a.reserve(t, ip(n)).unwrap();
            }
        }
        assert_eq!(a.reserve(t, ip(200)), Some(51), "другой адрес не заперт");
        assert_eq!(a.reserve(t + WINDOW, ip(1)), Some(1));
        a.succeeded(ip(1));
        assert_eq!(a.reserve(t + WINDOW, ip(1)), Some(1));
    }

    #[tokio::test]
    async fn abandoned_check_still_holds_its_place() {
        let permits = Arc::new(Semaphore::new(1));
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let (started, running) = tokio::sync::oneshot::channel();
        let check = heavy(&permits, move || {
            let _ = started.send(());
            let _ = wait.recv();
        });
        // Клиент ушёл, когда проверка уже идёт.
        tokio::select! {
            _ = check => panic!("проверка не должна была закончиться"),
            _ = running => {}
        }
        assert_eq!(permits.available_permits(), 0, "работа ещё идёт");
        drop(release);
        let _ = permits.acquire().await.unwrap();
    }

    #[test]
    fn known_addresses_survive_restart() {
        let c = db::memory();
        for (at, action, ip) in [
            (10, "login", "10.0.0.1"),
            (SESSION_S + 20, "login", "2001:db8::5"),
            (SESSION_S + 21, "login.failed", "10.0.0.3"),
        ] {
            let audit = Audit {
                action,
                ip: Some(ip),
                ..Default::default()
            };
            db::audit(&c, at, audit).unwrap();
        }
        let logins = Logins::new(known_addresses(&c, SESSION_S + 30).unwrap());
        let known = |ip: &str| logins.is_known(ip.parse().unwrap());
        assert!(known("2001:db8::9") && !known("10.0.0.1") && !known("10.0.0.3"));
        for n in 0..20 {
            logins.succeeded(IpAddr::from([10, 0, 1, n]));
        }
        assert!(known("10.0.1.19") && !known("10.0.1.0"));
    }

    #[test]
    fn session_slides_and_expires() {
        let c = db::memory();
        c.execute(
            "INSERT INTO sessions VALUES (x'01', 0, ?)",
            [1000 + SESSION_S],
        )
        .unwrap();
        let check = |at| check_session(&c, &[1], at).unwrap();
        assert_eq!(check(1000), Some(false));
        assert_eq!(check(1000 + RENEW_AFTER_S + 1), Some(true));
        assert_eq!(check(1000 + SESSION_S + 1), Some(true), "срок скользит");
        assert_eq!(check(3000 + 3 * SESSION_S), None);
        assert_eq!(check_session(&c, &[2], 1000).unwrap(), None);
    }
}
