//! Кнопка «Подключить нейросеть»: одноразовый код, ход подключения и файл для скачивания.
//! Описание: docs/connect.md.
//!
//! Пока код не обменян на токен, в записи токена лежит случайный хеш: подходящего к нему токена
//! ни у кого нет.

use crate::{
    api::{detached, parse_id, stored_json, ApiError, IdPath, Json, Parsed},
    artifacts,
    auth::{too_many, Actor},
    db::{self, Audit, DbError},
    llm::{MAX_FULL_S, PREFIX},
    machines,
    modules::{self, host, install_spec},
    net::client_ip,
    provision::{builds, Build},
    queue,
    tasks::{self, Spec},
    util::{lock, log, now, random_token, sha256, valid_label},
    App, Shared,
};
use axum::{
    extract::{ConnectInfo, Path, State},
    http::{HeaderMap, StatusCode},
    response::Response,
    Extension,
};
use homectl_manifest::Version;
use homectl_proto::{
    msg::RunAsWire,
    ticket::{self, Ticket},
    valid_module_name,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    net::SocketAddr,
    time::{Duration, Instant},
};

/// Модуль, который подключает нейросеть. Обычной задачей, сценарием и токеном не запускается:
/// иначе одна нейросеть могла бы подключать другие.
pub const MODULE: &str = "assistant";
const HOST_CODE_S: i64 = 10 * 60;
const FILE_CODE_S: i64 = 3600;
/// За столько программа с новым токеном должна дойти до сервера или закончить задачу. Не успела:
/// токен не действует (`llm::find`), кто бы его ни получил.
const PROOF_S: i64 = 10 * 60;
const INSTALL_TIMEOUT_MS: u64 = 10 * 60 * 1000;
const CONNECT_TIMEOUT_MS: u64 = 120 * 1000;
const POLL: Duration = Duration::from_millis(200);
const MAX_SAVE_PAUSE: Duration = Duration::from_secs(60);

pub fn only_by_button() -> ApiError {
    ApiError::new(
        StatusCode::FORBIDDEN,
        "button_only",
        "нейросеть подключается только кнопкой в разделе «Ассистент»",
    )
}

fn conflict(code: &'static str, text: &str) -> ApiError {
    ApiError::new(StatusCode::CONFLICT, code, text)
}

fn no_module() -> ApiError {
    conflict(
        "no_assistant_module",
        "на сервере нет подписанного модуля assistant для этой системы",
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct New {
    name: String,
    machines: Vec<i64>,
    mode: String,
    /// Срок полного доступа, `null` значит бессрочно.
    ttl_s: Option<i64>,
    /// Где работает нейросеть; `null`: подключит файл.
    host: Option<i64>,
}

impl New {
    fn check(&self) -> Result<(), ApiError> {
        if !valid_label(&self.name) {
            return Err(ApiError::bad_request("name: 1-128 байт"));
        }
        if !(1..=1000).contains(&self.machines.len()) {
            return Err(ApiError::bad_request("machines: от 1 до 1000"));
        }
        match (self.mode.as_str(), self.ttl_s) {
            ("ask", None) | ("full", None) => Ok(()),
            ("full", Some(s)) if (1..=MAX_FULL_S).contains(&s) => Ok(()),
            ("full", _) => Err(ApiError::bad_request("ttl_s: от 1 с до года или null")),
            ("ask", _) => Err(ApiError::bad_request("ttl_s: только для full")),
            _ => Err(ApiError::bad_request("mode: ask или full")),
        }
    }
}

/// Имя файла доступа. `client` занят обычным входом.
fn slug(name: &str, taken: impl Fn(&str) -> rusqlite::Result<bool>) -> rusqlite::Result<String> {
    let mut base = String::new();
    for c in name.chars() {
        if c.is_ascii_alphanumeric() {
            base.push(c.to_ascii_lowercase());
        } else if !base.is_empty() && !base.ends_with('-') {
            base.push('-');
        }
        if base.len() == 24 {
            break;
        }
    }
    let base = base.trim_end_matches('-');
    let base = if base.contains(|c: char| c.is_ascii_lowercase()) {
        base
    } else {
        MODULE
    };
    let mut name = base.to_owned();
    let mut n = 1;
    while name == "client" || !valid_module_name(&name) || taken(&name)? {
        n += 1;
        name = format!("{base}-{n}");
    }
    Ok(name)
}

fn insert(c: &Connection, new: &New, actor: &Actor, at: i64) -> rusqlite::Result<Option<i64>> {
    for m in new.machines.iter().chain(&new.host) {
        if !machines::active(c, *m)? {
            return Ok(None);
        }
    }
    let slug = slug(&new.name, |s| {
        c.query_row(
            "SELECT EXISTS (SELECT 1 FROM assistants WHERE slug = ?)",
            [s],
            |r| r.get(0),
        )
    })?;
    let machines = json!(new.machines);
    c.execute(
        "INSERT INTO tokens (name, hash, machines, actions, created_at)
         VALUES (?, randomblob(32), ?, '[\"*\"]', ?)",
        params![new.name, machines.to_string(), at],
    )?;
    let id = c.last_insert_rowid();
    c.execute(
        "INSERT INTO assistants (token_id, slug, host, mode, full_s) VALUES (?, ?, ?, ?, ?)",
        params![id, slug, new.host, new.mode, new.ttl_s],
    )?;
    let audit = Audit {
        machine: new.host,
        detail: json!({"token": id, "name": new.name, "machines": machines, "mode": new.mode,
                       "ttl_s": new.ttl_s}),
        ..actor.audit("assistant.create")
    };
    db::audit(c, at, audit)?;
    Ok(Some(id))
}

/// Новый код вместо прежнего. Права, которые дал прежний, пропадают. `false`: подключать уже
/// нечего.
fn issue(c: &Connection, id: i64, code: &str, ttl_s: i64, at: i64) -> rusqlite::Result<bool> {
    let n = c.execute(
        "UPDATE assistants SET code = ?, code_until = ?, error_code = NULL, error_message = NULL
         WHERE token_id = ? AND ready_at IS NULL",
        params![sha256(code.as_bytes()), at + ttl_s, id],
    )?;
    if n > 0 {
        lock_out(c, id)?;
    }
    Ok(n > 0)
}

/// Прежний токен больше не подходит, выданные с ним режимы сняты.
fn lock_out(c: &Connection, id: i64) -> rusqlite::Result<()> {
    c.execute("UPDATE tokens SET hash = randomblob(32) WHERE id = ?", [id])?;
    for table in ["modes", "grants", "rules"] {
        c.execute(&format!("DELETE FROM {table} WHERE token_id = ?"), [id])?;
    }
    Ok(())
}

/// Меняет код на токен. `None`: код неверный, просроченный или уже использован.
fn redeem(
    c: &Connection,
    code: &str,
    token: &str,
    at: i64,
) -> rusqlite::Result<Option<(i64, String)>> {
    let found: Option<(i64, String, String, Option<i64>)> = c
        .query_row(
            "UPDATE assistants SET code = NULL, code_until = ?3
             WHERE code = ?2 AND code_until > ?1 RETURNING token_id, slug, mode, full_s",
            params![at, sha256(code.as_bytes()), at + PROOF_S],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let Some((id, slug, mode, full_s)) = found else {
        return Ok(None);
    };
    c.execute(
        "UPDATE tokens SET hash = ? WHERE id = ?",
        params![sha256(token.as_bytes()), id],
    )?;
    if mode == "full" {
        c.execute(
            "INSERT OR REPLACE INTO modes (token_id, machine_id, mode, expires_at)
             SELECT t.id, m.value, 'full', ? FROM tokens t, json_each(t.machines) m WHERE t.id = ?",
            params![full_s.map(|s| at + s), id],
        )?;
    }
    Ok(Some((id, slug)))
}

/// Токен пригодился: файл, о котором больше узнать неоткуда, сработал. `true`: впервые.
pub fn used(c: &Connection, id: i64, at: i64) -> rusqlite::Result<bool> {
    let n = c.execute(
        "UPDATE assistants SET ready_at = ?
         WHERE token_id = ? AND host IS NULL AND ready_at IS NULL",
        [at, id],
    )?;
    Ok(n > 0)
}

fn finish(c: &Connection, id: i64, result: &Result<(), Why>, at: i64) -> rusqlite::Result<()> {
    match result {
        Ok(()) => {
            c.execute(
                "UPDATE assistants SET ready_at = ? WHERE token_id = ?",
                [at, id],
            )?;
        }
        Err((code, message)) => {
            c.execute(
                "UPDATE assistants SET code = NULL, code_until = NULL, error_code = ?,
                                       error_message = ? WHERE token_id = ?",
                params![code, message, id],
            )?;
            lock_out(c, id)?;
        }
    }
    Ok(())
}

/// При запуске: подключения, которые вёл прежний процесс, продолжить некому.
pub fn interrupted(c: &Connection, at: i64) -> rusqlite::Result<()> {
    let ids: Vec<i64> = c
        .prepare(
            "SELECT token_id FROM assistants
             WHERE host IS NOT NULL AND ready_at IS NULL AND error_code IS NULL",
        )?
        .query_map([], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    for id in ids {
        let why = ("interrupted".into(), "сервер перезапускался".into());
        finish(c, id, &Err(why), at)?;
    }
    Ok(())
}

/// «Стоп» снимает и тот полный доступ, который ещё не начался.
pub fn forget_full(c: &Connection) -> rusqlite::Result<()> {
    c.execute(
        "UPDATE assistants SET mode = 'ask', full_s = NULL WHERE mode = 'full'",
        [],
    )?;
    Ok(())
}

/// Как идёт подключение. `None`: обычный токен.
pub fn state(c: &Connection, token: i64, at: i64) -> rusqlite::Result<Option<Value>> {
    c.query_row(
        "SELECT host, a.mode, full_s, code_until, ready_at, a.error_code, a.error_message,
                action, result, code IS NULL
         FROM assistants a LEFT JOIN tasks t ON t.id = task_id WHERE a.token_id = ?",
        [token],
        |r| {
            let host: Option<i64> = r.get(0)?;
            let until: Option<i64> = r.get(3)?;
            let ready = r.get::<_, Option<i64>>(4)?.is_some();
            let claimed: bool = r.get(9)?;
            let mut error: Option<String> = r.get(5)?;
            let state = match (ready, &error, host) {
                (true, ..) => "connected",
                (_, Some(_), _) => "failed",
                (_, None, Some(_)) => "connecting",
                _ if until.is_none() => "new",
                _ if until.is_some_and(|u| u > at) && claimed => "claimed",
                _ if until.is_some_and(|u| u > at) => "waiting",
                _ => "failed",
            };
            if state == "failed" && claimed && error.is_none() {
                error = Some("no_contact".into());
            }
            let action: Option<String> = r.get(7)?;
            let result: Option<String> = r.get(8)?;
            let message =
                |code| json!({"code": code, "message": r.get::<_, Option<String>>(6).ok()});
            Ok(json!({
                "state": state,
                "host": host,
                "mode": r.get::<_, String>(1)?,
                "ttl_s": r.get::<_, Option<i64>>(2)?,
                "until": until.filter(|_| ["waiting", "claimed"].contains(&state)),
                "installing": state == "connecting" && action.as_deref() == Some("module_install"),
                "error": error.map(message),
                "result": result.filter(|_| ready).map(|t| stored_json(&t)),
            }))
        },
    )
    .optional()
}

/// Что поставить на машину перед подключением. `Err`: ставить нечего, а модуля там нет.
fn missing(c: &Connection, machine: i64) -> rusqlite::Result<Result<Option<Build>, ApiError>> {
    let (os, arch) = modules::platform(c, machine)?;
    let newest = builds(c, &host(&os, &arch))?.remove(MODULE);
    let have = modules::installed(c, machine)?;
    let have = have.iter().find(|m| m.name == MODULE);
    Ok(match (newest, have) {
        (None, None) => Err(no_module()),
        (None, Some(_)) => Ok(None),
        (Some(new), have) => {
            let fits = have.is_some_and(|m| {
                m.sha256 == new.sha256 || m.version.parse().is_ok_and(|v: Version| v > new.version)
            });
            Ok((!fits).then_some(new))
        }
    })
}

/// Очереди здесь нет: владелец сидит у окна и ждёт.
async fn reachable(app: &App, machine: i64) -> Result<(), ApiError> {
    if !app.hub.online().contains(&machine) {
        return Err(conflict("offline", "компьютер не в сети"));
    }
    app.db.call(move |c| missing(c, machine)).await??;
    Ok(())
}

pub async fn create(
    State(app): State<Shared>,
    Extension(actor): Extension<Actor>,
    Parsed(new): Parsed<New>,
) -> Result<Json, ApiError> {
    new.check()?;
    detached(async move {
        let host = new.host;
        let who = actor.clone();
        if let Some(host) = host {
            reachable(&app, host).await?;
        }
        let id = app
            .db
            .call(move |c| insert(c, &new, &who, now()))
            .await?
            .ok_or_else(|| ApiError::bad_request("machines: такой машины нет"))?;
        app.events.token(id);
        if let Some(host) = host {
            tokio::spawn(lead(app, actor, id, host));
        }
        Ok(Json(StatusCode::CREATED, json!({"id": id})))
    })
    .await
}

/// «Повторить» для машины с агентом.
pub async fn repeat(
    State(app): State<Shared>,
    Extension(actor): Extension<Actor>,
    Path(id): IdPath,
) -> Result<Json, ApiError> {
    let id = parse_id(&id)?;
    detached(async move {
        let host: Option<Option<i64>> = app
            .db
            .call(move |c| {
                c.query_row(
                    "SELECT host FROM assistants WHERE token_id = ?",
                    [id],
                    |r| r.get(0),
                )
                .optional()
            })
            .await?;
        let host = host.flatten().ok_or_else(ApiError::not_found)?;
        reachable(&app, host).await?;
        let failed = app
            .db
            .call(move |c| {
                c.execute(
                    "UPDATE assistants SET error_code = NULL, error_message = NULL, task_id = NULL
                     WHERE token_id = ? AND error_code IS NOT NULL",
                    [id],
                )
            })
            .await?;
        if failed == 0 {
            return Err(conflict(
                "already_connected",
                "уже подключается или подключена",
            ));
        }
        app.events.token(id);
        tokio::spawn(lead(app, actor, id, host));
        Ok(Json(StatusCode::OK, json!({"ok": true})))
    })
    .await
}

/// Почему не вышло: код и текст.
type Why = (String, String);

fn why(e: ApiError) -> Why {
    let (code, message) = e.parts();
    (code.into(), message.into())
}

fn base(e: DbError) -> Why {
    why(e.into())
}

/// Ставит модуль, если его нет, и подключает. Итог виден в `GET /tokens`.
async fn lead(app: Shared, actor: Actor, id: i64, machine: i64) {
    let result = steps(&app, actor, id, machine).await;
    // Не записать итог нельзя: панель вечно показывала бы «Подключается…».
    let mut pause = Duration::from_secs(1);
    loop {
        let result = result.clone();
        let saved = queue::call(&app, move |app, c, at, _| {
            finish(c, id, &result, at)?;
            if result.is_err() {
                // Программа могла успеть что-то запустить с токеном, который теперь отозван.
                queue::halt(app, c, Some(id), at)?;
            }
            Ok(())
        });
        if saved.await.is_ok() {
            break;
        }
        log!("подключение нейросети {id}: итог не записан");
        tokio::time::sleep(pause).await;
        pause = (pause * 2).min(MAX_SAVE_PAUSE);
    }
    app.events.approval(id);
    app.events.token(id);
}

async fn steps(app: &Shared, actor: Actor, id: i64, machine: i64) -> Result<(), Why> {
    let missing = app.db.call(move |c| missing(c, machine)).await;
    if let Some(build) = missing.map_err(base)?.map_err(why)? {
        let mut spec = install_spec(&build.manifest, Some(&build.signature));
        spec.timeout_ms = Some(Some(INSTALL_TIMEOUT_MS));
        step(app, actor.clone(), id, machine, spec).await?;
    }
    let code = random_token().map_err(|_| why(ApiError::internal()))?;
    let secret = code.clone();
    let issued = app
        .db
        .call(move |c| issue(c, id, &secret, HOST_CODE_S, now()))
        .await;
    if !issued.map_err(base)? {
        return Err(why(ApiError::not_found()));
    }
    let spec = Spec {
        module: MODULE.into(),
        action: "connect".into(),
        args: json!({"url": app.origin.text, "code": code}),
        run_as: RunAsWire::User,
        timeout_ms: Some(Some(CONNECT_TIMEOUT_MS)),
        input: None,
    };
    step(app, actor, id, machine, spec).await
}

/// Одна задача от начала до конца.
async fn step(app: &Shared, actor: Actor, id: i64, machine: i64, spec: Spec) -> Result<(), Why> {
    let made = tasks::launch_one(app.clone(), actor, spec, machine)
        .await
        .map_err(why)?;
    let task = made.1["id"].as_i64().unwrap_or(0);
    let noted = app.db.call(move |c| {
        c.execute(
            "UPDATE assistants SET task_id = ? WHERE token_id = ?",
            [task, id],
        )
    });
    noted.await.map_err(base)?;
    app.events.token(id);
    loop {
        let ended = app
            .db
            .call(move |c| {
                c.query_row(
                    &format!(
                        "SELECT state, error_code, error_message FROM tasks
                         WHERE id = ? AND state IN {}",
                        tasks::FINAL
                    ),
                    [task],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()
            })
            .await
            .map_err(base)?;
        let ended: Option<(String, Option<String>, Option<String>)> = ended;
        match ended {
            Some((state, ..)) if state == "ok" => return Ok(()),
            Some((state, code, message)) => {
                return Err((code.unwrap_or(state), message.unwrap_or_default()))
            }
            None => tokio::time::sleep(POLL).await,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Order {
    target: String,
}

/// Файл с новым кодом. Скачать его можно и повторно: прежний файл перестаёт действовать.
pub async fn file(
    State(app): State<Shared>,
    Extension(actor): Extension<Actor>,
    Path(id): IdPath,
    Parsed(order): Parsed<Order>,
) -> Result<Response, ApiError> {
    let id = parse_id(&id)?;
    detached(async move {
        // До открытия файла уборка не должна счесть его лишним.
        let keeping = app.packages.read().await;
        let target = order.target.clone();
        let build = app
            .db
            .call(move |c| Ok(builds(c, &target)?.remove(MODULE)))
            .await?
            .ok_or_else(no_module)?;
        let program =
            artifacts::open_exact(&app.storage.package(&build.sha256), build.size).await?;
        drop(keeping);
        let code = random_token().map_err(|_| ApiError::internal())?;
        let tail = ticket::encode(&Ticket {
            u: app.origin.text.clone(),
            c: code.clone(),
        })
        .ok_or_else(ApiError::internal)?;
        let state = app
            .db
            .call(move |c| {
                let at = now();
                let host: Option<Option<i64>> = c
                    .query_row(
                        "SELECT host FROM assistants WHERE token_id = ?",
                        [id],
                        |r| r.get(0),
                    )
                    .optional()?;
                if host != Some(None) {
                    return Ok(None);
                }
                let issued = issue(c, id, &code, FILE_CODE_S, at)?;
                if issued {
                    let audit = Audit {
                        detail: json!({"token": id, "target": order.target}),
                        ..actor.audit("assistant.file")
                    };
                    db::audit(c, at, audit)?;
                }
                Ok(Some(issued))
            })
            .await?;
        match state {
            None => return Err(ApiError::not_found()),
            Some(false) => return Err(conflict("already_connected", "уже подключена")),
            Some(true) => {}
        }
        app.events.token(id);
        let name = if build.windows {
            "astward-remote-connect.exe"
        } else {
            "astward-remote-connect"
        };
        artifacts::attachment(program, tail, build.size, name)
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Claim {
    code: String,
}

/// Без входа: право даёт сам код.
pub async fn claim(
    State(app): State<Shared>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Parsed(body): Parsed<Claim>,
) -> Result<Json, ApiError> {
    let ip = client_ip(peer, &headers);
    if lock(&app.claims).reserve(Instant::now(), ip).is_none() {
        return Err(too_many("слишком много попыток, подождите 15 минут"));
    }
    detached(async move {
        let secret = random_token().map_err(|_| ApiError::internal())?;
        let token = format!("{PREFIX}{secret}");
        let new = token.clone();
        let found = app
            .db
            .call(move |c| {
                let at = now();
                let found = redeem(c, &body.code, &new, at)?;
                if let Some((id, _)) = &found {
                    let audit = Audit {
                        actor: "assistant",
                        ip: Some(&ip.to_string()),
                        action: "assistant.claim",
                        detail: json!({"token": id}),
                        ..Default::default()
                    };
                    db::audit(c, at, audit)?;
                }
                Ok(found)
            })
            .await?;
        let Some((id, name)) = found else {
            return Err(ApiError::new(
                StatusCode::NOT_FOUND,
                "bad_code",
                "код не подходит: он уже использован, отменён или устарел",
            ));
        };
        lock(&app.claims).succeeded(ip);
        app.events.token(id);
        Ok(Json(
            StatusCode::OK,
            json!({"id": id, "name": name, "token": token}),
        ))
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm;

    fn base() -> Connection {
        let c = db::memory();
        c.pragma_update(None, "foreign_keys", true).unwrap();
        c.execute_batch(
            "INSERT INTO machines (id, name, public_key, created_at, last_seen, last_ip, hello)
             VALUES (1, 'a', x'01', 0, 0, '', '{}'), (2, 'b', x'02', 0, 0, '', '{}')",
        )
        .unwrap();
        c
    }

    fn add(c: &Connection, mode: &str, ttl_s: Option<i64>, host: Option<i64>) -> i64 {
        let actor = Actor {
            name: "panel".into(),
            ip: String::new(),
            session: Vec::new(),
            token: None,
        };
        let new = New {
            name: "Codex".into(),
            machines: vec![1, 2],
            mode: mode.into(),
            ttl_s,
            host,
        };
        new.check().unwrap();
        insert(c, &new, &actor, 100).unwrap().unwrap()
    }

    fn state_of(c: &Connection, id: i64, at: i64) -> String {
        let v = state(c, id, at).unwrap().unwrap();
        v["state"].as_str().unwrap().to_owned()
    }

    #[test]
    fn names_of_files() {
        let free = |s: &str| slug(s, |_| Ok(false)).unwrap();
        for (name, want) in [
            ("Codex", "codex"),
            ("  Claude  Code!", "claude-code"),
            ("Нейросеть", "assistant"),
            ("Модель 7", "assistant"),
            ("client", "client-2"),
            ("CON", "con-2"),
            ("..\\..\\x", "x"),
        ] {
            assert_eq!(free(name), want, "{name}");
        }
        assert_eq!(free(&"x".repeat(100)).len(), 24);
        let busy = slug("Codex", |s| Ok(["codex", "codex-2"].contains(&s))).unwrap();
        assert_eq!(busy, "codex-3");
    }

    #[test]
    fn code_works_once_and_expires() {
        let c = base();
        let id = add(&c, "ask", None, None);
        assert_eq!(state_of(&c, id, 100), "new", "файл ещё не скачан");
        assert!(issue(&c, id, "a", 60, 100).unwrap());
        assert_eq!(state_of(&c, id, 159), "waiting");
        assert_eq!(state_of(&c, id, 160), "failed");
        assert!(redeem(&c, "x", "t", 101).unwrap().is_none());
        assert!(redeem(&c, "a", "t", 160).unwrap().is_none(), "срок");
        // Повтор отменяет прежний код.
        assert!(issue(&c, id, "b", 60, 200).unwrap());
        assert!(redeem(&c, "a", "t", 201).unwrap().is_none());
        assert!(llm::find(&c, "t", 201).unwrap().is_none());
        assert_eq!(
            redeem(&c, "b", "t", 201).unwrap(),
            Some((id, "codex".into()))
        );
        assert!(redeem(&c, "b", "u", 201).unwrap().is_none(), "один раз");
        assert_eq!(llm::find(&c, "t", 202).unwrap().unwrap().0, id);
        assert_eq!(
            state_of(&c, id, 202),
            "claimed",
            "код взяли, но не проверили"
        );
        assert!(used(&c, id, 203).unwrap() && !used(&c, id, 204).unwrap());
        assert_eq!(state_of(&c, id, 999), "connected");
        assert!(!issue(&c, id, "c", 60, 202).unwrap(), "уже подключена");
        // Второе подключение с тем же именем получает другой файл.
        let next = add(&c, "ask", None, None);
        issue(&c, next, "d", 60, 200).unwrap();
        assert_eq!(redeem(&c, "d", "v", 201).unwrap().unwrap().1, "codex-2");
        c.execute("DELETE FROM tokens WHERE id = ?", [next])
            .unwrap();
        assert!(state(&c, next, 0).unwrap().is_none());
    }

    #[test]
    fn token_dies_if_program_never_came() {
        let c = base();
        let found = |token: &str, at| llm::find(&c, token, at).unwrap().is_some();
        for host in [None, Some(1)] {
            let id = add(&c, "full", None, host);
            issue(&c, id, "a", FILE_CODE_S, 100).unwrap();
            // Код обменян в последний миг: на первый запрос всё равно есть время.
            let at = 99 + FILE_CODE_S;
            redeem(&c, "a", "t", at).unwrap().unwrap();
            let end = at + PROOF_S;
            assert!(found("t", end - 1) && !found("t", end) && !found("t", end + 30 * 86400));
            if host.is_none() {
                assert_eq!(state_of(&c, id, end - 1), "claimed");
                let v = state(&c, id, end).unwrap().unwrap();
                assert_eq!(
                    (&v["state"], &v["error"]["code"]),
                    (&json!("failed"), &json!("no_contact"))
                );
                // Новый файл начинает сначала.
                assert!(issue(&c, id, "b", 60, end).unwrap());
                assert_eq!(state_of(&c, id, end), "waiting");
                redeem(&c, "b", "t", end).unwrap().unwrap();
                used(&c, id, end).unwrap();
            } else {
                finish(&c, id, &Ok(()), end).unwrap();
            }
            assert!(
                found("t", end + 30 * 86400),
                "подключённой срок не касается"
            );
            lock_out(&c, id).unwrap();
        }
    }

    #[test]
    fn full_access_counts_from_claim() {
        let modes = |c: &Connection, id: i64| -> Vec<(i64, String, Option<i64>)> {
            c.prepare("SELECT machine_id, mode, expires_at FROM modes WHERE token_id = ?")
                .unwrap()
                .query_map([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .unwrap()
                .map(Result::unwrap)
                .collect()
        };
        let c = base();
        let id = add(&c, "full", Some(3600), Some(1));
        issue(&c, id, "a", 600, 200).unwrap();
        assert!(modes(&c, id).is_empty(), "до обмена кода прав нет");
        redeem(&c, "a", "t", 500).unwrap().unwrap();
        assert!(
            !used(&c, id, 500).unwrap(),
            "о машине с агентом скажет задача"
        );
        let full = |m| (m, "full".to_owned(), Some(4100));
        assert_eq!(modes(&c, id), [full(1), full(2)]);
        // Подключить не вышло: токен и режим пропадают.
        assert_eq!(state_of(&c, id, 501), "connecting");
        finish(&c, id, &Err(("network".into(), "нет связи".into())), 501).unwrap();
        assert_eq!(state_of(&c, id, 501), "failed");
        assert!(modes(&c, id).is_empty() && llm::find(&c, "t", 501).unwrap().is_none());

        let id = add(&c, "full", None, None);
        issue(&c, id, "b", 600, 200).unwrap();
        redeem(&c, "b", "u", 500).unwrap().unwrap();
        assert_eq!(modes(&c, id)[0].2, None, "бессрочно");

        // «Стоп», пока код ждёт.
        let id = add(&c, "full", None, None);
        issue(&c, id, "c", 600, 200).unwrap();
        forget_full(&c).unwrap();
        redeem(&c, "c", "v", 500).unwrap().unwrap();
        assert!(modes(&c, id).is_empty());
    }

    #[test]
    fn restart_breaks_only_unfinished() {
        let c = base();
        let (going, file, ready) = (
            add(&c, "ask", None, Some(1)),
            add(&c, "ask", None, None),
            add(&c, "ask", None, Some(1)),
        );
        issue(&c, going, "a", 600, 100).unwrap();
        issue(&c, file, "b", 600, 100).unwrap();
        finish(&c, ready, &Ok(()), 100).unwrap();
        interrupted(&c, 101).unwrap();
        assert!(redeem(&c, "a", "t", 102).unwrap().is_none());
        assert_eq!(state_of(&c, going, 102), "failed");
        assert_eq!(state_of(&c, file, 102), "waiting");
        assert_eq!(state_of(&c, ready, 102), "connected");
    }
}
