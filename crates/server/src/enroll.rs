//! Одноразовые токены регистрации и строка подключения.

use crate::{
    db::{self, Audit},
    init, net,
    util::{now, random_token, sha256, valid_label},
    Res,
};
use base64::{
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
    Engine,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::json;
use std::{path::Path, time::Duration};

pub(crate) const TTL: Duration = Duration::from_secs(15 * 60);
const NODE_URL: &str = "node_url";

/// Локальная регистрация с самого сервера, в том числе рядом с работающим процессом.
pub enum Enrolled {
    /// Токен случайный: он есть только в этой строке.
    Connect {
        line: String,
        /// Адрес в строке ведёт на саму машину, где её откроют.
        loopback: bool,
    },
    /// Токен принёс вызывающий, повторять его в выводе нельзя.
    OwnToken { server_key: String },
}

pub fn enroll(data: &Path, name: &str, ttl: Duration, token: Option<&str>) -> Res<Enrolled> {
    if !valid_label(name) {
        return Err("имя машины: 1-128 байт без управляющих символов".into());
    }
    if let Some(t) = token {
        if t.len() != 43 || !URL_SAFE_NO_PAD.decode(t).is_ok_and(|v| v.len() == 32) {
            return Err("токен: ожидается base64url, 43 символа".into());
        }
    }
    let key = init::load_key(data)?;
    let mut conn = init::open_db(data)?;
    let (own, result) = match token {
        Some(t) => (
            t.to_owned(),
            Enrolled::OwnToken {
                server_key: STANDARD.encode(key.public),
            },
        ),
        None => {
            let url: Option<String> = conn
                .query_row(
                    "SELECT value FROM settings WHERE name = ?",
                    [NODE_URL],
                    |r| r.get(0),
                )
                .optional()?;
            let url = url.ok_or(
                "адрес для агентов ещё неизвестен: один раз запустите сервер с --public-node-url",
            )?;
            let t = random_token()?;
            let connect = connect_string(&url, &key.public, &t);
            let loopback = net::is_loopback_url(&url);
            (
                t,
                Enrolled::Connect {
                    line: connect,
                    loopback,
                },
            )
        }
    };
    let new = db::with_tx(&mut conn, |c| {
        let who = Audit {
            actor: "local",
            action: "enroll.create",
            ..Default::default()
        };
        add_token(c, &own, name, now(), ttl, who)
    })?;
    if !new {
        return Err("этот токен уже выдавался".into());
    }
    Ok(result)
}

/// `false`: такой токен уже был, в том числе использованный.
pub(crate) fn add_token(
    conn: &Connection,
    token: &str,
    name: &str,
    at: i64,
    ttl: Duration,
    who: Audit,
) -> rusqlite::Result<bool> {
    let expires = at + ttl.as_secs() as i64;
    let new = conn.execute(
        "INSERT OR IGNORE INTO enroll_tokens (hash, name, expires_at) VALUES (?, ?, ?)",
        params![sha256(token.as_bytes()), name, expires],
    )? == 1;
    if new {
        db::audit(
            conn,
            at,
            Audit {
                detail: json!({"name": name, "expires_at": expires}),
                ..who
            },
        )?;
    }
    Ok(new)
}

/// Гасит токен и возвращает имя машины. Проверка и гашение: один оператор.
pub(crate) fn burn(conn: &Connection, token: &str, at: i64) -> rusqlite::Result<Option<String>> {
    conn.query_row(
        "UPDATE enroll_tokens SET used_at = ?1
         WHERE hash = ?2 AND used_at IS NULL AND expires_at > ?1 RETURNING name",
        params![at, sha256(token.as_bytes())],
        |r| r.get(0),
    )
    .optional()
}

/// Запоминает адрес для агентов, чтобы его знала команда `enroll`.
pub(crate) fn remember_url(conn: &Connection, url: &str) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO settings (name, value) VALUES (?1, ?2)
         ON CONFLICT (name) DO UPDATE SET value = ?2",
        [NODE_URL, url],
    )?;
    Ok(())
}

pub(crate) fn connect_string(url: &str, server_key: &[u8; 32], token: &str) -> String {
    let body = json!({"e": [{"u": url, "k": STANDARD.encode(server_key), "p": 10}], "t": token});
    format!("hc1.{}", URL_SAFE_NO_PAD.encode(body.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_burns_once_and_expires() {
        let conn = db::memory();
        let ttl = Duration::from_secs(10);
        let add = |t: &str| add_token(&conn, t, "pc", 100, ttl, Audit::default()).unwrap();
        assert!(add("a") && add("b"));
        assert_eq!(burn(&conn, "a", 109).unwrap().as_deref(), Some("pc"));
        assert_eq!(burn(&conn, "a", 109).unwrap(), None);
        assert!(!add("a"), "использованный токен нельзя выдать снова");
        assert_eq!(burn(&conn, "b", 110).unwrap(), None);
        assert_eq!(burn(&conn, "нет", 101).unwrap(), None);
    }
}
