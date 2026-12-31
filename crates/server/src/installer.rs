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

mod android;
pub mod link;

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
use tokio::fs::File;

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
    let program = Program::open(app, &target).await?;
    let token = invite
        .is_some()
        .then(random_token)
        .transpose()
        .map_err(|_| ApiError::internal())?;
    let hash = token.as_ref().map(|t| sha256(t.as_bytes()));
    let response = program.with_setup(app, token)?;
    // Приглашение появляется последним: при отказе выше владельцу нечего отзывать.
    if let (Some(name), Some(hash)) = (invite, hash) {
        app.db
            .call(move |c| {
                let id = add_invite(c, &hash, &name, &target)?;
                let audit = Audit {
                    detail: json!({"id": id, "name": name, "target": target}),
                    ..actor.audit("installer.create")
                };
                db::audit(c, now(), audit)
            })
            .await?;
        app.events.installer();
    }
    Ok(response)
}

fn add_invite(c: &Connection, hash: &[u8], name: &str, target: &str) -> rusqlite::Result<i64> {
    c.execute(
        "INSERT INTO invites (hash, name, target, created_at) VALUES (?, ?, ?, ?)",
        params![hash, name, target, now()],
    )?;
    Ok(c.last_insert_rowid())
}

/// Программа, в которую впишут настройки подключения.
enum Program {
    Agent(Box<Manifest>, File),
    /// Приложение для Android целиком.
    Apk(Vec<u8>),
}

impl Program {
    async fn open(app: &App, target: &str) -> Result<Self, ApiError> {
        if target == android::TARGET {
            return android::open(app).await.map(Self::Apk);
        }
        let (m, file) = open_build(app, target.into()).await?;
        Ok(Self::Agent(Box::new(m), file))
    }

    /// `token`: приглашение; без него машину подключит владелец по коду.
    fn with_setup(self, app: &App, token: Option<String>) -> Result<Response, ApiError> {
        let setup = Setup {
            e: vec![Endpoint {
                u: app.node_url.clone().ok_or_else(ApiError::internal)?,
                k: STANDARD.encode(app.key.public),
                p: 10,
            }],
            t: token,
        };
        match self {
            Self::Agent(m, file) => setup_file(&m, file, &setup),
            Self::Apk(apk) => android::stamped(&apk, &setup),
        }
    }
}

/// Самая новая годная сборка и её открытый файл.
async fn open_build(app: &App, target: String) -> Result<(Manifest, File), ApiError> {
    let conflict = |code, text: &str| ApiError::new(StatusCode::CONFLICT, code, text);
    if app.node_url.is_none() {
        return Err(conflict("no_node_url", NO_URL));
    }
    // До открытия файла уборка не должна счесть его лишним.
    let _keeping = app.packages.read().await;
    let key = app.sign_key;
    let found = app
        .db
        .call(move |c| updates::latest(c, key, &target))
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
    Ok((m, file))
}

/// Ответ: программа, а за ней адрес сервера и приглашение.
fn setup_file(m: &Manifest, file: File, setup: &Setup) -> Result<Response, ApiError> {
    let tail = setup::encode(setup).ok_or_else(ApiError::internal)?;
    let name = if m.target.contains("windows") {
        "astward-remote-setup.exe"
    } else {
        "astward-remote-setup"
    };
    artifacts::attachment(file, tail, m.size, name)
}

pub enum Invited {
    /// Номер приглашения.
    Yes(i64),
    /// Приглашения нет или оно отозвано.
    No,
    /// По открытой ссылке уже подключилось слишком много машин.
    Later { retry_after_s: u64 },
}

/// Засчитывает машину приглашению. Вызывать только для нового ключа и в одной транзакции
/// с записью машины и её `invite_id`: по ним считается предел ссылки.
pub fn accept(c: &Connection, token: &str, at: i64) -> rusqlite::Result<Invited> {
    let id: Option<i64> = c
        .query_row(
            "SELECT id FROM invites WHERE hash = ? AND revoked_at IS NULL",
            [sha256(token.as_bytes())],
            |r| r.get(0),
        )
        .optional()?;
    let Some(id) = id else {
        return Ok(Invited::No);
    };
    if link::load(c)?.is_some_and(|l| l.invite == id) {
        if let Some(retry_after_s) = link::wait(c, id, at)? {
            return Ok(Invited::Later { retry_after_s });
        }
    }
    c.execute("UPDATE invites SET used = used + 1 WHERE id = ?", [id])?;
    Ok(Invited::Yes(id))
}

pub async fn list(State(app): State<Shared>) -> Result<Json, ApiError> {
    let key = app.sign_key;
    let (targets, invites, pairing, link) = app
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
            Ok((targets, invites, pairing(c)?, link::load(c)?))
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
               "invites": invites, "link": link::shown(&app, link.as_ref()),
               "android": android::shown(&app).await}),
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

/// `false`: такого приглашения нет или оно уже отозвано.
fn revoke_in(c: &Connection, actor: &Actor, id: i64) -> rusqlite::Result<bool> {
    let name: Option<String> = c
        .query_row(
            "UPDATE invites SET revoked_at = ? WHERE id = ? AND revoked_at IS NULL RETURNING name",
            [now(), id],
            |r| r.get(0),
        )
        .optional()?;
    let Some(name) = name else {
        return Ok(false);
    };
    let audit = Audit {
        detail: json!({"id": id, "name": name}),
        ..actor.audit("installer.revoke")
    };
    db::audit(c, now(), audit)?;
    Ok(true)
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
                if revoke_in(c, &actor, id)? {
                    return link::revoked(c, &actor, id).map(|()| true);
                }
                c.query_row(
                    "SELECT EXISTS (SELECT 1 FROM invites WHERE id = ?)",
                    [id],
                    |r| r.get(0),
                )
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
