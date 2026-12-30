//! Машины: приём `hello`, список, переименование, отзыв.

use crate::{
    api::{detached, parse_id, stored_json, ApiError, IdPath, Json, Parsed},
    auth::Actor,
    db::{self, Audit},
    enroll,
    installer::{self, Invited},
    llm, modules, provision, queue, updates,
    util::{clean, clip, now, valid_label},
    Shared,
};
use axum::{
    extract::{Path, State},
    http::StatusCode,
    Extension,
};
use homectl_proto::{
    msg::{Hello, ModuleInfo},
    negotiate, valid_module_name, PROTO_MAX, PROTO_MIN,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Deserialize;
use serde_json::{json, Value};

pub enum Admission {
    Accepted {
        machine: i64,
        proto: u32,
        /// Подключилась сейчас по приглашению.
        invited: bool,
    },
    Rejected(&'static str),
    /// По ссылке на установщик подключилось слишком много машин.
    Later {
        retry_after_s: u64,
    },
    /// Ключ незнаком, машина просит подключить её кнопкой.
    Pair(Newcomer),
    /// Машина своя, но протокол не подходит.
    Outdated {
        machine: i64,
        invited: bool,
    },
}

/// Машина с незнакомым ключом, как она себя описала. Размеры уже ограничены.
#[derive(Clone)]
pub struct Newcomer {
    pub key: [u8; 32],
    pub ip: String,
    pub hostname: String,
    pub os: String,
    pub arch: String,
    pub user: String,
    pub privileged: bool,
    needs_update: bool,
    /// `hello` для базы.
    pub hello: String,
}

/// Имя для показа владельцу: свободное, при повторе с номером.
fn free_name(c: &Connection, wanted: &str) -> rusqlite::Result<String> {
    let mut wanted = clean(wanted, 128);
    if wanted.is_empty() {
        wanted = "Без имени".into();
    }
    let mut name = wanted.clone();
    let mut n = 1;
    while c.query_row(
        "SELECT EXISTS (SELECT 1 FROM machines WHERE name = ? AND revoked_at IS NULL)",
        [&name],
        |r| r.get(0),
    )? {
        n += 1;
        clip(&mut wanted, 110);
        name = format!("{wanted} {n}");
    }
    Ok(name)
}

fn insert(c: &Connection, who: &Newcomer, name: &str, at: i64) -> rusqlite::Result<i64> {
    c.execute(
        "INSERT INTO machines (name, public_key, created_at, last_seen, last_ip, needs_update, hello)
         VALUES (?1, ?2, ?3, ?3, ?4, ?5, ?6)",
        params![name, who.key, at, who.ip, who.needs_update, who.hello],
    )?;
    Ok(c.last_insert_rowid())
}

/// Машина подключена установщиком: свободное имя и план модулей. Возвращает её номер и имя.
pub fn add(c: &Connection, who: &Newcomer, name: &str, at: i64) -> rusqlite::Result<(i64, String)> {
    let name = free_name(c, name)?;
    let id = insert(c, who, &name, at)?;
    provision::plan(c, id, &who.os, &who.arch)?;
    Ok((id, name))
}

/// Решает судьбу соединения с уже доказанным ключом `peer`. Вызывать внутри транзакции.
pub fn admit(
    c: &Connection,
    peer: &[u8; 32],
    mut hello: Hello,
    ip: &str,
    at: i64,
) -> rusqlite::Result<Admission> {
    let token = hello.enroll_token.take();
    let known: Option<(i64, bool)> = c
        .query_row(
            "SELECT id, revoked_at IS NOT NULL FROM machines WHERE public_key = ?",
            [peer],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let proto = negotiate((hello.proto_min, hello.proto_max), (PROTO_MIN, PROTO_MAX));
    sanitize(&mut hello);
    // Это о соединении, а не о машине.
    let pair = std::mem::take(&mut hello.pair);
    let temporary = std::mem::take(&mut hello.temporary);
    if let (Some((id, _)), true) = (known, temporary) {
        // Установщик модулей не знает, а у машины они могут стоять и работать.
        hello.modules = modules::installed(c, id)?;
    }
    let text = json!(hello).to_string();
    let mut invited = false;
    let machine = match (known, token) {
        (Some((_, true)), _) => return Ok(Admission::Rejected("revoked")),
        // Токен известного ключа не трогаем: он мог остаться после потерянного `welcome`.
        (Some((id, false)), _) => {
            c.execute(
                "UPDATE machines SET last_seen = ?, last_ip = ?, needs_update = ?, hello = ? WHERE id = ?",
                params![at, ip, proto.is_none(), text, id],
            )?;
            // Версия установщика не говорит, чем кончилось обновление агента.
            if !temporary {
                updates::connected(c, id, &hello.agent_version, at)?;
            }
            id
        }
        (None, token) => {
            let who = Newcomer {
                key: *peer,
                ip: ip.into(),
                user: clean(hello.meta.get("user").map_or("", String::as_str), 128),
                hostname: hello.hostname,
                os: hello.os,
                arch: hello.arch,
                privileged: hello.privileged,
                needs_update: proto.is_none(),
                hello: text,
            };
            let Some(token) = token else {
                return Ok(if pair {
                    Admission::Pair(who)
                } else {
                    Admission::Rejected("unknown_device")
                });
            };
            let (id, name, invite) = if let Some(name) = enroll::burn(c, &token, at)? {
                (insert(c, &who, &name, at)?, name, None)
            } else {
                let invite = match installer::accept(c, &token, at)? {
                    Invited::Yes(invite) => invite,
                    Invited::No => return Ok(Admission::Rejected("bad_token")),
                    Invited::Later { retry_after_s } => {
                        return Ok(Admission::Later { retry_after_s });
                    }
                };
                let (id, name) = add(c, &who, &who.hostname, at)?;
                c.execute(
                    "UPDATE machines SET invite_id = ? WHERE id = ?",
                    [invite, id],
                )?;
                invited = true;
                (id, name, Some(invite))
            };
            db::audit(
                c,
                at,
                Audit {
                    actor: "agent",
                    ip: Some(ip),
                    action: "machine.enroll",
                    machine: Some(id),
                    detail: json!({"name": name, "hostname": who.hostname, "invite": invite}),
                    ..Default::default()
                },
            )?;
            id
        }
    };
    Ok(match proto {
        Some(proto) => Admission::Accepted {
            machine,
            proto,
            invited,
        },
        None => Admission::Outdated { machine, invited },
    })
}

/// `hello` хранится и показывается, поэтому размеры ограничены, а чужие имена модулей отброшены.
fn sanitize(hello: &mut Hello) {
    hello.hostname = clean(&hello.hostname, 255);
    for s in [&mut hello.agent_version, &mut hello.os, &mut hello.arch] {
        *s = clean(s, 64);
    }
    hello.net.truncate(64);
    for net in &mut hello.net {
        clip(&mut net.mac, 64);
        clip(&mut net.ip, 64);
    }
    sanitize_modules(&mut hello.modules);
    let meta = std::mem::take(&mut hello.meta);
    hello.meta = meta
        .into_iter()
        .filter(|(k, _)| k.len() <= 64)
        .take(32)
        .map(|(k, mut v)| {
            clip(&mut v, 1024);
            (k, v)
        })
        .collect();
}

fn sanitize_modules(modules: &mut Vec<ModuleInfo>) {
    modules.retain(|m| valid_module_name(&m.name));
    modules.truncate(128);
    for m in modules {
        clip(&mut m.version, 64);
        clip(&mut m.sha256, 64);
    }
}

pub fn set_modules(
    c: &Connection,
    machine: i64,
    mut modules: Vec<ModuleInfo>,
) -> rusqlite::Result<()> {
    sanitize_modules(&mut modules);
    let text: String = c.query_row("SELECT hello FROM machines WHERE id = ?", [machine], |r| {
        r.get(0)
    })?;
    let mut hello = stored_json(&text);
    if let Some(map) = hello.as_object_mut() {
        map.insert("modules".into(), json!(modules));
        c.execute(
            "UPDATE machines SET hello = ? WHERE id = ?",
            params![hello.to_string(), machine],
        )?;
    }
    Ok(())
}

pub fn seen(c: &Connection, machine: i64, at: i64) -> rusqlite::Result<()> {
    c.execute(
        "UPDATE machines SET last_seen = ? WHERE id = ?",
        [at, machine],
    )?;
    Ok(())
}

pub fn active(c: &Connection, machine: i64) -> rusqlite::Result<bool> {
    c.query_row(
        "SELECT EXISTS (SELECT 1 FROM machines WHERE id = ? AND revoked_at IS NULL)",
        [machine],
        |r| r.get(0),
    )
}

pub fn in_group(c: &Connection, group: &str) -> rusqlite::Result<Vec<i64>> {
    c.prepare(
        "SELECT id FROM machines WHERE revoked_at IS NULL
         AND EXISTS (SELECT 1 FROM json_each(groups) WHERE value = ?) ORDER BY id",
    )?
    .query_map([group], |r| r.get(0))?
    .collect()
}

pub async fn list(
    State(app): State<Shared>,
    Extension(actor): Extension<Actor>,
) -> Result<Json, ApiError> {
    let online = app.hub.online();
    let machines = app
        .db
        .call(move |c| {
            let own = actor.token.map(|t| llm::machines_of(c, t)).transpose()?;
            c.prepare(
                "SELECT id, name, groups, created_at, last_seen, last_ip, needs_update, hello,
                        last_update, invite_id
                 FROM machines WHERE revoked_at IS NULL
                   AND (?1 IS NULL OR id IN (SELECT value FROM json_each(?1))) ORDER BY id",
            )?
            .query_map([own.map(|ids| json!(ids).to_string())], |r| {
                let id: i64 = r.get(0)?;
                let on = online.contains(&id);
                let last_seen: i64 = if on { now() } else { r.get(4)? };
                let mut out = json!({
                    "id": id,
                    "name": r.get::<_, String>(1)?,
                    "groups": stored_json(&r.get::<_, String>(2)?),
                    "online": on,
                    "created_at": r.get::<_, i64>(3)?,
                    "last_seen": last_seen,
                    "last_ip": r.get::<_, String>(5)?,
                    "needs_update": r.get::<_, bool>(6)?,
                    "update": updates::shown(r.get(8)?),
                    "invite": r.get::<_, Option<i64>>(9)?,
                });
                let hello = stored_json(&r.get::<_, String>(7)?);
                for key in [
                    "hostname",
                    "os",
                    "arch",
                    "agent_version",
                    "privileged",
                    "user_session",
                    "net",
                    "modules",
                    "meta",
                ] {
                    out[key] = hello.get(key).cloned().unwrap_or(Value::Null);
                }
                Ok(out)
            })?
            .collect::<rusqlite::Result<Vec<_>>>()
        })
        .await?;
    Ok(Json(StatusCode::OK, json!({"machines": machines})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Patch {
    name: Option<String>,
    groups: Option<Vec<String>>,
}

pub async fn update(
    State(app): State<Shared>,
    Extension(actor): Extension<Actor>,
    Path(id): IdPath,
    Parsed(body): Parsed<Patch>,
) -> Result<Json, ApiError> {
    let id = parse_id(&id)?;
    if body.name.as_deref().is_some_and(|n| !valid_label(n)) {
        return Err(ApiError::bad_request("name: 1-128 байт"));
    }
    if let Some(groups) = &body.groups {
        if groups.len() > 32 || !groups.iter().all(|g| valid_label(g)) {
            return Err(ApiError::bad_request("groups: до 32 имён по 1-128 байт"));
        }
    }
    let found = app
        .db
        .call(move |c| {
            let groups = body.groups.map(|g| json!(g));
            let changed = c.execute(
                "UPDATE machines SET name = coalesce(?, name), groups = coalesce(?, groups)
                 WHERE id = ? AND revoked_at IS NULL",
                params![body.name, groups.as_ref().map(Value::to_string), id],
            )?;
            if changed == 1 {
                db::audit(
                    c,
                    now(),
                    Audit {
                        machine: Some(id),
                        detail: json!({"name": body.name, "groups": groups}),
                        ..actor.audit("machine.update")
                    },
                )?;
            }
            Ok(changed == 1)
        })
        .await?;
    if found {
        app.events.machine(id);
        Ok(Json(StatusCode::OK, json!({"ok": true})))
    } else {
        Err(ApiError::not_found())
    }
}

pub async fn revoke(
    State(app): State<Shared>,
    Extension(actor): Extension<Actor>,
    Path(id): IdPath,
) -> Result<Json, ApiError> {
    let id = parse_id(&id)?;
    let found = detached(async move {
        let a = app.clone();
        let found = app
            .db
            .call(move |c| {
                let changed = c.execute(
                    "UPDATE machines SET revoked_at = ? WHERE id = ? AND revoked_at IS NULL",
                    [now(), id],
                )?;
                if changed == 1 {
                    for table in ["modes", "grants", "rules", "setup"] {
                        c.execute(&format!("DELETE FROM {table} WHERE machine_id = ?"), [id])?;
                    }
                    queue::machine_gone(&a, c, id, now())?;
                    let audit = Audit {
                        machine: Some(id),
                        ..actor.audit("machine.revoke")
                    };
                    db::audit(c, now(), audit)?;
                }
                Ok(changed == 1)
            })
            .await?;
        // Сначала база, потом разрыв: переподключиться отозванный ключ уже не сможет.
        // Рвём и при повторном отзыве, чтобы он всегда был надёжным способом отключить машину.
        app.hub.kick(id);
        app.events.machine(id);
        Ok(found)
    })
    .await?;
    if found {
        Ok(Json(StatusCode::OK, json!({"ok": true})))
    } else {
        Err(ApiError::not_found())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn hello(token: Option<&str>, proto: u32) -> Hello {
        serde_json::from_value(json!({
            "proto_min": proto, "proto_max": proto, "agent_version": "0.1.0",
            "hostname": "pc", "os": "linux", "arch": "x86_64", "enroll_token": token,
        }))
        .unwrap()
    }

    #[test]
    fn admission_rules() {
        let c = db::memory();
        for t in ["t1", "t2"] {
            enroll::add_token(&c, t, "pc", 0, Duration::from_secs(100), Audit::default()).unwrap();
        }
        let run =
            |key: u8, token, proto| match admit(&c, &[key; 32], hello(token, proto), "::1", 50) {
                Ok(Admission::Accepted { .. }) => "ok",
                Ok(Admission::Rejected(code)) => code,
                Ok(Admission::Outdated { .. }) => "outdated",
                Ok(Admission::Pair(_)) => "pair",
                Ok(Admission::Later { .. }) => "later",
                Err(e) => panic!("{e}"),
            };
        assert_eq!(run(1, None, 1), "unknown_device");
        assert_eq!(run(1, Some("нет"), 1), "bad_token");
        assert_eq!(run(1, Some("t1"), 1), "ok");
        assert_eq!(run(2, Some("t1"), 1), "bad_token", "токен одноразовый");
        assert_eq!(run(1, Some("мусор"), 1), "ok", "ключ важнее токена");
        assert_eq!(run(1, Some("t2"), 1), "ok");
        assert_eq!(run(3, Some("t2"), 9), "outdated", "t2 был цел");
        assert_eq!(run(3, None, 1), "ok", "ключ записан и при чужом протоколе");
        c.execute("UPDATE machines SET revoked_at = 1", []).unwrap();
        assert_eq!(run(1, Some("t2"), 1), "revoked");
        let stored: String = c
            .query_row("SELECT group_concat(hello) FROM machines", [], |r| r.get(0))
            .unwrap();
        assert!(!stored.contains("t2") && !stored.contains("мусор"));
    }

    #[test]
    fn free_names() {
        let c = db::memory();
        let long = "я".repeat(64);
        let mut key = 0;
        let mut add = |name: &str| {
            key += 1;
            let mut h = hello(None, 1);
            h.pair = true;
            let Ok(Admission::Pair(who)) = admit(&c, &[key; 32], h, "::1", 0) else {
                panic!("не заявка");
            };
            super::add(&c, &who, name, 0).unwrap().1
        };
        assert_eq!([add("pc"), add("pc"), add("pc")], ["pc", "pc 2", "pc 3"]);
        assert_eq!([add("\u{202e}"), add("  ")], ["Без имени", "Без имени 2"]);
        assert_eq!(add(&long), long);
        assert!(valid_label(&add(&long)));
        c.execute("UPDATE machines SET revoked_at = 1", []).unwrap();
        assert_eq!(add("pc"), "pc", "имя отозванной свободно");
    }

    #[test]
    fn hello_is_bounded() {
        let mut h = hello(None, 1);
        h.hostname = "я".repeat(1000);
        h.meta = (0..100)
            .map(|i| (i.to_string(), "x".repeat(5000)))
            .collect();
        h.modules = ["exec", "core", "../x"]
            .map(|n| ModuleInfo {
                name: n.into(),
                version: "1".into(),
                sha256: String::new(),
                signed: true,
                disabled: false,
            })
            .into();
        sanitize(&mut h);
        assert!(h.hostname.len() <= 255 && h.meta.len() == 32 && h.modules.len() == 1);
        assert!(h.meta.values().all(|v| v.len() == 1024));
    }
}
