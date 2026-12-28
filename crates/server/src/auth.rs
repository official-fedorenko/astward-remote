//! Вход в панель: пароль и TOTP, сессии в cookie, ограничение попыток.

use crate::{
    api::{ApiError, Json, Parsed},
    db::{self, Audit},
    init::MAX_PASSWORD,
    net::{client_ip, rate_key},
    totp,
    util::{lock, now, random_token, sha256},
    Shared,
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
    sync::Mutex,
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

/// Кто выполняет запрос. Токены LLM добавятся сюда же.
#[derive(Clone)]
pub struct Actor {
    pub name: String,
    pub ip: String,
    session: Vec<u8>,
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

pub struct Logins {
    failures: Mutex<Attempts>,
    /// argon2 занимает память и ядро: не больше двух проверок сразу.
    kdf: Semaphore,
}

impl Default for Logins {
    fn default() -> Self {
        Self {
            failures: Mutex::default(),
            kdf: Semaphore::new(2),
        }
    }
}

#[derive(Default)]
struct Attempts(Vec<(Instant, IpAddr)>);

impl Attempts {
    /// Попытка заранее считается неудачной, иначе параллельные запросы обошли бы предел.
    /// Возвращает число неудач со всех адресов.
    fn reserve(&mut self, at: Instant, ip: IpAddr) -> Option<usize> {
        self.0.retain(|(t, _)| at.duration_since(*t) < WINDOW);
        let key = rate_key(ip);
        if self.0.iter().filter(|(_, k)| *k == key).count() >= MAX_PER_ADDR {
            return None;
        }
        self.0.push((at, key));
        Some(self.0.len())
    }

    fn succeeded(&mut self, ip: IpAddr) {
        let key = rate_key(ip);
        self.0.retain(|(_, k)| *k != key);
    }
}

#[derive(Deserialize)]
pub struct Login {
    password: String,
    totp: String,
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
    let Some(total) = lock(&app.logins.failures).reserve(Instant::now(), ip) else {
        return Err(ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "too_many_attempts",
            "слишком много попыток, подождите 15 минут",
        ));
    };
    // Чужие неудачи только замедляют вход: запереть ими владельца нельзя.
    let flood = total > SLOW_AFTER;
    if flood {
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
    let password_ok = body.password.len() <= MAX_PASSWORD && {
        let permit = app.logins.kdf.acquire().await;
        let password = body.password;
        let checked = tokio::task::spawn_blocking(move || {
            PasswordHash::new(&hash).is_ok_and(|h| {
                Argon2::default()
                    .verify_password(password.as_bytes(), &h)
                    .is_ok()
            })
        })
        .await;
        drop(permit);
        checked.unwrap_or(false)
    };

    let token = random_token().map_err(|_| ApiError::internal())?;
    let session = sha256(token.as_bytes());
    let given = body.totp;
    let ok = app
        .db
        .call(move |c| {
            let at = now();
            let last = c.query_row("SELECT totp_last_step FROM admin", [], |r| r.get(0))?;
            let step = totp::verify(&secret, &given, at, last).filter(|_| password_ok);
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
    lock(&app.logins.failures).succeeded(ip);
    let mut response = Json(StatusCode::OK, json!({"ok": true})).into_response();
    set_cookie(&app, &mut response, &token, SESSION_S);
    Ok(response)
}

pub async fn logout(
    State(app): State<Shared>,
    Extension(actor): Extension<Actor>,
) -> Result<Response, ApiError> {
    app.db
        .call(move |c| {
            c.execute("DELETE FROM sessions WHERE hash = ?", [&actor.session])?;
            db::audit(c, now(), actor.audit("logout"))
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
    });
    let mut response = next.run(request).await;
    // Выход уже поставил свою пустую cookie.
    if renewed && !response.headers().contains_key(header::SET_COOKIE) {
        set_cookie(&app, &mut response, &token, SESSION_S);
    }
    response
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

fn set_cookie(app: &crate::App, response: &mut Response, token: &str, max_age: i64) {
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
