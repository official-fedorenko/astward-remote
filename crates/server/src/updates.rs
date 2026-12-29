//! Обновления агента: загрузка, выдача для ручной установки, предложение машине.

use crate::{
    api::{detached, parse_id, stored_json, ApiError, IdPath, Json},
    artifacts::file_response,
    auth::Actor,
    db::{self, Audit},
    modules::{host, keep_binary, read_form, refuse},
    storage,
    util::now,
    Shared,
};
use axum::{
    extract::{multipart::MultipartRejection, Multipart, Path, State},
    http::StatusCode,
    response::Response,
    Extension,
};
use homectl_manifest::{target_matches, Component, Error, Manifest, Version};
use homectl_proto::{msg::SignedManifest, Control};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub async fn upload(
    State(app): State<Shared>,
    Extension(actor): Extension<Actor>,
    form: Result<Multipart, MultipartRejection>,
) -> Result<Json, ApiError> {
    let (text, signature, binary) = read_form(&app, form).await?;
    let signature = signature.ok_or_else(|| {
        ApiError::new(
            StatusCode::BAD_REQUEST,
            "bad_module",
            "обновление агента принимается только с подписью",
        )
    })?;
    detached(async move {
        let key = app.sign_key.ok_or_else(|| refuse(Error::NoKey))?;
        let bytes = text.as_bytes();
        let m = Manifest::open_with(&key, bytes, &signature, Component::Agent, "agent")
            .map_err(refuse)?;
        let keeping = app.packages.read().await;
        keep_binary(&app, &m, binary).await?;
        let version = m.version.to_string();
        let reply = json!({"version": version, "target": m.target, "sha256": m.sha256});
        let detail = reply.clone();
        let clash = app
            .db
            .call(move |c| {
                let clash = c
                    .prepare("SELECT target FROM agent_updates WHERE version = ? AND sha256 <> ?")?
                    .query_map([&version, &m.sha256], |r| r.get::<_, String>(0))?
                    .collect::<Result<Vec<_>, _>>()?
                    .iter()
                    .any(|t| target_matches(t, &m.target));
                if clash {
                    return Ok(true);
                }
                c.execute(
                    "INSERT OR REPLACE INTO agent_updates
                     (sha256, version, target, size, manifest, signature, added_at)
                     VALUES (?, ?, ?, ?, ?, ?, ?)",
                    params![
                        m.sha256,
                        version,
                        m.target,
                        m.size as i64,
                        text,
                        signature,
                        now()
                    ],
                )?;
                let audit = Audit {
                    detail,
                    ..actor.audit("agent.upload")
                };
                db::audit(c, now(), audit)?;
                Ok(false)
            })
            .await?;
        drop(keeping);
        if clash {
            storage::sweep_packages(&app).await;
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                "version_exists",
                "эта версия уже загружена с другим содержимым, поднимите версию",
            ));
        }
        Ok(Json(StatusCode::CREATED, reply))
    })
    .await
}

pub async fn list(State(app): State<Shared>) -> Result<Json, ApiError> {
    let rows = app
        .db
        .call(|c| {
            c.prepare(
                "SELECT version, target, sha256, size, added_at FROM agent_updates
                 ORDER BY added_at DESC, target",
            )?
            .query_map([], |r| {
                Ok(json!({
                    "version": r.get::<_, String>(0)?,
                    "target": r.get::<_, String>(1)?,
                    "sha256": r.get::<_, String>(2)?,
                    "size": r.get::<_, i64>(3)?,
                    "added_at": r.get::<_, i64>(4)?,
                }))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()
        })
        .await?;
    Ok(Json(StatusCode::OK, json!({"updates": rows})))
}

type Build = (Manifest, SignedManifest);

/// Подписанные сборки. Подпись проверяется каждый раз: ключ вшит в программу и мог смениться
/// вместе с ней.
fn signed(c: &Connection, key: Option<[u8; 32]>) -> rusqlite::Result<Vec<Build>> {
    let Some(key) = key else {
        return Ok(Vec::new());
    };
    let rows: Vec<(String, String)> = c
        .prepare("SELECT manifest, signature FROM agent_updates")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    Ok(rows
        .into_iter()
        .filter_map(|(manifest, signature)| {
            let bytes = manifest.as_bytes();
            let m = Manifest::open_with(&key, bytes, &signature, Component::Agent, "agent").ok()?;
            let signed = SignedManifest {
                manifest,
                signature: Some(signature),
            };
            Some((m, signed))
        })
        .collect())
}

/// Самая новая сборка для платформы.
pub fn latest(
    c: &Connection,
    key: Option<[u8; 32]>,
    host: &str,
) -> rusqlite::Result<Option<Build>> {
    let ours = signed(c, key)?
        .into_iter()
        .filter(|(m, _)| target_matches(&m.target, host));
    Ok(ours.max_by(|(a, _), (b, _)| a.version.cmp(&b.version)))
}

/// Самые новые сборки, по одной на платформу.
pub fn newest(c: &Connection, key: Option<[u8; 32]>) -> rusqlite::Result<Vec<Manifest>> {
    let mut out: Vec<Manifest> = Vec::new();
    for (m, _) in signed(c, key)? {
        match out
            .iter_mut()
            .find(|o| target_matches(&o.target, &m.target))
        {
            Some(o) if o.version >= m.version => {}
            Some(o) => *o = m,
            None => out.push(m),
        }
    }
    out.sort_by(|a, b| a.target.cmp(&b.target));
    Ok(out)
}

pub async fn download(
    State(app): State<Shared>,
    Path(target): Path<String>,
) -> Result<Response, ApiError> {
    let key = app.sign_key;
    let found = app.db.call(move |c| latest(c, key, &target)).await?;
    let (m, _) = found.ok_or_else(ApiError::not_found)?;
    let name = if m.target.contains("windows") {
        "homectl-agent.exe"
    } else {
        "homectl-agent"
    };
    file_response(&app.storage.package(&m.sha256), m.size, name).await
}

pub enum Offer {
    New(Version, SignedManifest),
    /// Установлена такая же версия или новее.
    Current,
    NoBuild,
}

/// Что можно предложить машине. Версию она сообщила сама в `hello`.
pub fn offer(c: &Connection, key: Option<[u8; 32]>, hello: &Value) -> rusqlite::Result<Offer> {
    let text = |name: &str| hello[name].as_str().unwrap_or("");
    let Some((m, signed)) = latest(c, key, &host(text("os"), text("arch")))? else {
        return Ok(Offer::NoBuild);
    };
    let installed: Result<Version, _> = text("agent_version").parse();
    Ok(if installed.is_ok_and(|v| m.version <= v) {
        Offer::Current
    } else {
        Offer::New(m.version, signed)
    })
}

/// Причины отказа, которые понимает панель; прочее от машины превращается в `other`.
const REASONS: [&str; 9] = [
    "busy",
    "bad_signature",
    "bad_manifest",
    "not_newer",
    "too_soon",
    "failed_3_times",
    "download",
    "replace",
    "not_available",
];
/// Записей в журнале на одно предложение. Машина могла бы чередовать итоги без конца, а журнал
/// вечный.
const MAX_RESULTS: u32 = 8;

/// Последнее обновление машины.
#[derive(Serialize, Deserialize)]
struct Last {
    version: String,
    state: String,
    reason: Option<String>,
    at: i64,
    #[serde(default)]
    results: u32,
    /// Машина начала загрузку и ещё не получила всё.
    #[serde(default)]
    loading: bool,
}

/// Поле `update` в списке машин.
pub fn shown(stored: Option<String>) -> Value {
    let last: Option<Last> = stored.and_then(|s| serde_json::from_str(&s).ok());
    last.map_or(
        Value::Null,
        |u| json!({"version": u.version, "state": u.state, "reason": u.reason, "at": u.at}),
    )
}

fn last(c: &Connection, machine: i64) -> rusqlite::Result<Option<Last>> {
    let text: Option<String> = c.query_row(
        "SELECT last_update FROM machines WHERE id = ?",
        [machine],
        |r| r.get(0),
    )?;
    Ok(text.and_then(|s| serde_json::from_str(&s).ok()))
}

fn save(c: &Connection, machine: i64, last: &Last) -> rusqlite::Result<()> {
    c.execute(
        "UPDATE machines SET last_update = ? WHERE id = ?",
        params![json!(last).to_string(), machine],
    )?;
    Ok(())
}

fn offered(c: &Connection, machine: i64, version: String, at: i64) -> rusqlite::Result<()> {
    let new = Last {
        version,
        state: "offered".into(),
        reason: None,
        at,
        results: 0,
        loading: false,
    };
    save(c, machine, &new)
}

fn finish(
    c: &Connection,
    machine: i64,
    mut last: Last,
    state: &str,
    reason: Option<&str>,
    at: i64,
) -> rusqlite::Result<()> {
    let noted = last.results < MAX_RESULTS;
    last.results = last.results.saturating_add(1);
    last.loading = false;
    last.state = state.into();
    last.reason = reason.map(str::to_owned);
    last.at = at;
    save(c, machine, &last)?;
    if !noted {
        return Ok(());
    }
    let audit = Audit {
        actor: "agent",
        action: "machine.update_result",
        machine: Some(machine),
        detail: json!({"version": last.version, "state": state, "reason": reason}),
        ..Default::default()
    };
    db::audit(c, at, audit)
}

/// Машина подключилась с этой версией агента. Сообщение о неудаче могло пропасть вместе со
/// связью, поэтому часть итогов видна только отсюда.
pub fn connected(c: &Connection, machine: i64, version: &str, at: i64) -> rusqlite::Result<()> {
    let Some(last) = last(c, machine)? else {
        return Ok(());
    };
    let older = match (version.parse::<Version>(), last.version.parse()) {
        (Ok(now), Ok(offered)) => now < offered,
        _ => version != last.version,
    };
    match last.state.as_str() {
        "done" if older => finish(c, machine, last, "failed", None, at),
        "done" => Ok(()),
        _ if version == last.version => finish(c, machine, last, "done", None, at),
        // Начатая загрузка обрыв не переживает. Прежняя версия без неё ничего не значит: агент
        // мог загрузить всё и ждать конца задач или следующего испытания.
        "offered" if last.loading => finish(c, machine, last, "refused", Some("download"), at),
        _ => Ok(()),
    }
}

/// Машина запросила файл. Если это предложенная сборка, загрузка началась, даже если прошлая
/// попытка не удалась. `None`: сборка другая, иначе сменилось ли состояние.
pub fn loading(
    c: &Connection,
    machine: i64,
    sha256: &str,
    at: i64,
) -> rusqlite::Result<Option<bool>> {
    let version: Option<String> = c
        .query_row(
            "SELECT version FROM agent_updates WHERE sha256 = ?",
            [sha256],
            |r| r.get(0),
        )
        .optional()?;
    let last = last(c, machine)?.filter(|u| u.state != "done");
    let Some(mut last) = last.filter(|u| Some(&u.version) == version.as_ref()) else {
        return Ok(None);
    };
    let changed = last.state != "offered";
    if changed {
        last.state = "offered".into();
        last.reason = None;
        last.at = at;
    }
    last.loading = true;
    save(c, machine, &last)?;
    Ok(Some(changed))
}

/// Файл отправлен целиком.
pub fn loaded(c: &Connection, machine: i64) -> rusqlite::Result<()> {
    if let Some(mut last) = last(c, machine)?.filter(|u| u.loading) {
        last.loading = false;
        save(c, machine, &last)?;
    }
    Ok(())
}

/// Сообщение агента `error`. `true`: состояние обновления изменилось.
pub fn reported(
    c: &Connection,
    machine: i64,
    code: &str,
    about: &str,
    at: i64,
) -> rusqlite::Result<bool> {
    let Some(last) = last(c, machine)? else {
        return Ok(false);
    };
    match code {
        // Сборка уже загружена и ждёт конца задач: предложение в силе.
        "update_refused" if about == "waiting" => Ok(false),
        "update_refused" if last.state == "offered" => {
            let known = REASONS.into_iter().find(|r| *r == about);
            finish(c, machine, last, "refused", known.or(Some("other")), at)?;
            Ok(true)
        }
        // И после `done`: новая программа могла подключиться и тут же упасть на испытании.
        "update_failed" if last.state != "failed" && last.version == about => {
            finish(c, machine, last, "failed", None, at)?;
            Ok(true)
        }
        _ => Ok(false),
    }
}

/// Обновление для агента, протокол которого не подходит. Предлагается при каждом подключении,
/// поэтому уже известный итог той же версии остаётся.
pub fn for_machine(
    c: &Connection,
    key: Option<[u8; 32]>,
    machine: i64,
    at: i64,
) -> rusqlite::Result<Option<SignedManifest>> {
    let Some(hello) = hello_of(c, machine)? else {
        return Ok(None);
    };
    let Offer::New(version, signed) = offer(c, key, &hello)? else {
        return Ok(None);
    };
    let version = version.to_string();
    if last(c, machine)?.is_none_or(|u| u.version != version) {
        offered(c, machine, version, at)?;
    }
    Ok(Some(signed))
}

fn hello_of(c: &Connection, machine: i64) -> rusqlite::Result<Option<Value>> {
    let hello: Option<String> = c
        .query_row(
            "SELECT hello FROM machines WHERE id = ? AND revoked_at IS NULL",
            [machine],
            |r| r.get(0),
        )
        .optional()?;
    Ok(hello.map(|h| stored_json(&h)))
}

pub async fn update(
    State(app): State<Shared>,
    Extension(actor): Extension<Actor>,
    Path(id): IdPath,
) -> Result<Json, ApiError> {
    let id = parse_id(&id)?;
    let conflict = |code, text| Ok(Err(ApiError::new(StatusCode::CONFLICT, code, text)));
    let a = app.clone();
    app.db
        .call(move |c| {
            let Some(hello) = hello_of(c, id)? else {
                return Ok(Err(ApiError::not_found()));
            };
            let (version, signed) = match offer(c, a.sign_key, &hello)? {
                Offer::New(version, signed) => (version.to_string(), signed),
                Offer::Current => {
                    return conflict("up_to_date", "на машине такая же версия или новее")
                }
                Offer::NoBuild => {
                    return Ok(Err(ApiError::new(
                        StatusCode::NOT_FOUND,
                        "no_build",
                        "агента для этой платформы на сервере нет",
                    )))
                }
            };
            if !a.hub.offer(id, Control::UpdateOffer(signed)) {
                return conflict("offline", "машина не на связи");
            }
            let audit = Audit {
                machine: Some(id),
                detail: json!({"version": version}),
                ..actor.audit("machine.update_offer")
            };
            db::audit(c, now(), audit)?;
            offered(c, id, version.clone(), now())?;
            a.events.machine(id);
            Ok(Ok(Json(StatusCode::ACCEPTED, json!({"version": version}))))
        })
        .await?
}
