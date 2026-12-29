//! Файл-установщик: программа агента, к которой дописаны адрес сервера и, если нужно,
//! приглашение.

use crate::{
    api::{detached, parse_id, ApiError, IdPath, Json, Parsed},
    artifacts,
    auth::Actor,
    db::{self, Audit},
    net, updates,
    util::{now, random_token, sha256, valid_label},
    App, Shared,
};
use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::Response,
    Extension,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use homectl_manifest::{Manifest, Version};
use homectl_proto::setup::{self, Endpoint, Setup};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Deserialize;
use serde_json::json;

/// Раньше программа не умела читать настройки из своего хвоста.
const MIN_AGENT: &str = "0.2.0";
const NO_URL: &str = "сервер запущен без --public-node-url";

fn ready(m: &Manifest) -> bool {
    MIN_AGENT
        .parse::<Version>()
        .is_ok_and(|min| m.version >= min)
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase", deny_unknown_fields)]
pub enum Order {
    Code { target: String },
    Open { target: String, name: String },
}

pub async fn download(
    State(app): State<Shared>,
    Extension(actor): Extension<Actor>,
    Parsed(order): Parsed<Order>,
) -> Result<Response, ApiError> {
    let (target, invite) = match order {
        Order::Code { target } => (target, None),
        Order::Open { name, .. } if !valid_label(&name) => {
            return Err(ApiError::bad_request("name: 1-128 байт"));
        }
        Order::Open { target, name } => (target, Some(name)),
    };
    detached(async move { build(&app, actor, target, invite).await }).await
}

async fn build(
    app: &App,
    actor: Actor,
    target: String,
    invite: Option<String>,
) -> Result<Response, ApiError> {
    let conflict = |code, text: &str| ApiError::new(StatusCode::CONFLICT, code, text);
    let url = app
        .node_url
        .as_ref()
        .ok_or_else(|| conflict("no_node_url", NO_URL))?;
    // До открытия файла уборка не должна счесть его лишним.
    let keeping = app.packages.read().await;
    let (key, wanted) = (app.sign_key, target.clone());
    let found = app
        .db
        .call(move |c| updates::latest(c, key, &wanted))
        .await?;
    let (m, _) = found.ok_or_else(|| {
        ApiError::new(
            StatusCode::NOT_FOUND,
            "no_build",
            "подписанного агента для этой системы на сервере нет",
        )
    })?;
    if !ready(&m) {
        return Err(conflict(
            "agent_too_old",
            &format!(
                "установщику нужен агент от {MIN_AGENT}, на сервере {}",
                m.version
            ),
        ));
    }
    let file = artifacts::open_exact(&app.storage.package(&m.sha256), m.size).await?;
    drop(keeping);

    let token = invite
        .is_some()
        .then(random_token)
        .transpose()
        .map_err(|_| ApiError::internal())?;
    let hash = token.as_ref().map(|t| sha256(t.as_bytes()));
    let tail = setup::encode(&Setup {
        e: vec![Endpoint {
            u: url.clone(),
            k: STANDARD.encode(app.key.public),
            p: 10,
        }],
        t: token,
    })
    .ok_or_else(ApiError::internal)?;
    // Приглашение появляется последним: при отказе выше владельцу нечего отзывать.
    if let (Some(name), Some(hash)) = (invite, hash) {
        app.db
            .call(move |c| {
                let at = now();
                c.execute(
                    "INSERT INTO invites (hash, name, target, created_at) VALUES (?, ?, ?, ?)",
                    params![hash, name, target, at],
                )?;
                let id = c.last_insert_rowid();
                let audit = Audit {
                    detail: json!({"id": id, "name": name, "target": target}),
                    ..actor.audit("installer.create")
                };
                db::audit(c, at, audit)
            })
            .await?;
        app.events.installer();
    }
    let name = if m.target.contains("windows") {
        "astward-remote-setup.exe"
    } else {
        "astward-remote-setup"
    };
    artifacts::attachment(file, tail, m.size, name)
}

/// Засчитывает машину приглашению. `None`: приглашения нет или оно отозвано. Вызывать только
/// для нового ключа и в одной транзакции с его записью.
pub fn accept(c: &Connection, token: &str) -> rusqlite::Result<Option<i64>> {
    c.query_row(
        "UPDATE invites SET used = used + 1 WHERE hash = ? AND revoked_at IS NULL RETURNING id",
        [sha256(token.as_bytes())],
        |r| r.get(0),
    )
    .optional()
}

pub async fn list(State(app): State<Shared>) -> Result<Json, ApiError> {
    let key = app.sign_key;
    let (targets, invites, pairing) = app
        .db
        .call(move |c| {
            let targets: Vec<_> = updates::newest(c, key)?
                .iter()
                .map(|m| json!({"target": m.target, "version": m.version, "ready": ready(m)}))
                .collect();
            let invites = c
                .prepare(
                    "SELECT id, name, target, created_at, used, revoked_at IS NOT NULL
                     FROM invites ORDER BY id DESC",
                )?
                .query_map([], |r| {
                    Ok(json!({
                        "id": r.get::<_, i64>(0)?,
                        "name": r.get::<_, String>(1)?,
                        "target": r.get::<_, String>(2)?,
                        "created_at": r.get::<_, i64>(3)?,
                        "used": r.get::<_, i64>(4)?,
                        "revoked": r.get::<_, bool>(5)?,
                    }))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok((targets, invites, pairing(c)?))
        })
        .await?;
    let warning = match &app.node_url {
        None => Some(NO_URL),
        Some(url) => net::is_loopback_url(url)
            .then_some("адрес сервера локальный, файл подойдёт только этому компьютеру"),
    };
    Ok(Json(
        StatusCode::OK,
        json!({"min_agent": MIN_AGENT, "pairing": pairing, "warning": warning, "targets": targets,
               "invites": invites}),
    ))
}

const PAIRING: &str = "pairing";

/// Принимает ли сервер заявки с кодом.
pub fn pairing(c: &Connection) -> rusqlite::Result<bool> {
    let off: bool = c.query_row(
        "SELECT EXISTS (SELECT 1 FROM settings WHERE name = ? AND value = 'off')",
        [PAIRING],
        |r| r.get(0),
    )?;
    Ok(!off)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Switch {
    enabled: bool,
}

pub async fn set_pairing(
    State(app): State<Shared>,
    Extension(actor): Extension<Actor>,
    Parsed(Switch { enabled }): Parsed<Switch>,
) -> Result<Json, ApiError> {
    detached(async move {
        let a = app.clone();
        let changed = app
            .db
            .run(move |conn| {
                let changed = db::with_tx(conn, |c| {
                    if pairing(c)? == enabled {
                        return Ok(false);
                    }
                    c.execute(
                        "INSERT INTO settings (name, value) VALUES (?1, ?2)
                         ON CONFLICT (name) DO UPDATE SET value = ?2",
                        [PAIRING, if enabled { "on" } else { "off" }],
                    )?;
                    let audit = Audit {
                        detail: json!({"enabled": enabled}),
                        ..actor.audit("installer.pairing")
                    };
                    db::audit(c, now(), audit)?;
                    Ok(true)
                })?;
                // Ещё в потоке базы: новая заявка между записью и закрытием не проскочит.
                if !enabled && a.pairings.turn_off() {
                    a.events.pairing();
                }
                Ok(changed)
            })
            .await?;
        if changed {
            app.events.installer();
        }
        Ok(Json(StatusCode::OK, json!({"ok": true})))
    })
    .await
}

/// Повторный отзыв тоже успешен, но в журнал не пишется.
pub async fn revoke(
    State(app): State<Shared>,
    Extension(actor): Extension<Actor>,
    Path(id): IdPath,
) -> Result<Json, ApiError> {
    let id = parse_id(&id)?;
    detached(async move {
        let found = app
            .db
            .call(move |c| {
                let name: Option<String> = c
                    .query_row(
                        "UPDATE invites SET revoked_at = ? WHERE id = ? AND revoked_at IS NULL
                         RETURNING name",
                        [now(), id],
                        |r| r.get(0),
                    )
                    .optional()?;
                let Some(name) = name else {
                    return c.query_row(
                        "SELECT EXISTS (SELECT 1 FROM invites WHERE id = ?)",
                        [id],
                        |r| r.get(0),
                    );
                };
                let audit = Audit {
                    detail: json!({"id": id, "name": name}),
                    ..actor.audit("installer.revoke")
                };
                db::audit(c, now(), audit)?;
                Ok(true)
            })
            .await?;
        if !found {
            return Err(ApiError::not_found());
        }
        app.events.installer();
        Ok(Json(StatusCode::OK, json!({"ok": true})))
    })
    .await
}
