//! Токены LLM: права, режимы, подтверждения, «Стоп».

use crate::{
    api::{parse_id, stored_json, ApiError, IdPath, Json, Parsed},
    assistants,
    auth::Actor,
    db::{self, Audit},
    machines, modules, queue, scripts, secret,
    tasks::present,
    util::{lock, now, random_token, sha256, valid_label},
    App, Shared,
};
use axum::{
    extract::{Path, State},
    http::StatusCode,
    Extension,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashMap},
    sync::Mutex,
    time::Instant,
};

pub const PREFIX: &str = "hcl_";
const GRANT_S: i64 = 15 * 60;
const FULL_S: i64 = 3600;
pub const MAX_FULL_S: i64 = 366 * 24 * 3600;
/// Незаконченные задачи одного токена: иначе он завалил бы владельца запросами.
pub const MAX_OPEN: i64 = 100;
// Пределы на токен: на том же диске живут журнал и задачи владельца.
/// Задачи и отказы за сутки (UTC): каждая оставляет строки в вечном журнале.
const DAY_TASKS: i64 = 3000;
/// Аргументы, вывод и результаты за сутки.
const DAY_BYTES: i64 = 512 << 20;
/// История задач: сверх этого старые удаляются раньше срока.
const HISTORY: i64 = 256 << 20;
const FRESH_S: i64 = 3600;
const DAY_S: i64 = 24 * 3600;

// Хватает на загрузку файла в 2 ГиБ кусками по 4 МиБ через гигабитную сеть.
const BURST: f64 = 200.0;
const PER_SECOND: f64 = 20.0;

/// Запросы каждого токена: запас и время, на которое он посчитан.
#[derive(Default)]
pub struct Rates(Mutex<HashMap<i64, (f64, Instant)>>);

impl Rates {
    pub fn allow(&self, token: i64, at: Instant) -> bool {
        let mut all = lock(&self.0);
        let (left, since) = all.entry(token).or_insert((BURST, at));
        let passed = at.saturating_duration_since(*since).as_secs_f64();
        *left = (*left + passed * PER_SECOND).min(BURST);
        *since = at;
        let ok = *left >= 1.0;
        if ok {
            *left -= 1.0;
        }
        ok
    }
}

/// Токен, с которым вовремя не закончили подключение кнопкой, не подходит (assistants.rs).
pub fn find(c: &Connection, token: &str, at: i64) -> rusqlite::Result<Option<(i64, String)>> {
    c.query_row(
        "SELECT id, name FROM tokens WHERE hash = ? AND NOT EXISTS (
           SELECT 1 FROM assistants
           WHERE token_id = tokens.id AND ready_at IS NULL
             AND coalesce(code_until, 0) <= ?)",
        params![sha256(token.as_bytes()), at],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .optional()
}

/// Машины, доступные токену, кроме отозванных.
pub fn machines_of(c: &Connection, token: i64) -> rusqlite::Result<Vec<i64>> {
    c.prepare(
        "SELECT id FROM machines WHERE revoked_at IS NULL AND id IN
           (SELECT value FROM json_each((SELECT machines FROM tokens WHERE id = ?)))
         ORDER BY id",
    )?
    .query_map([token], |r| r.get(0))?
    .collect()
}

/// Машины токена и разрешённые ему действия.
pub fn scope(c: &Connection, token: i64) -> rusqlite::Result<(Vec<i64>, Value)> {
    let actions: Option<String> = c
        .query_row("SELECT actions FROM tokens WHERE id = ?", [token], |r| {
            r.get(0)
        })
        .optional()?;
    let actions = actions.map_or(Value::Null, |a| stored_json(&a));
    Ok((machines_of(c, token)?, actions))
}

pub fn listed(actions: &Value, module: &str, action: &str) -> bool {
    let name = format!("{module}.{action}");
    module != assistants::MODULE
        && actions
            .as_array()
            .is_some_and(|all| all.iter().any(|a| *a == "*" || *a == *name))
}

/// Ключи по алфавиту: одинаковые аргументы дают одинаковую строку.
pub fn canonical(value: &Value) -> String {
    match value {
        Value::Object(map) => {
            let sorted: BTreeMap<_, _> = map.iter().collect();
            let fields: Vec<String> = sorted
                .iter()
                .map(|(k, v)| format!("{}:{}", Value::from(k.as_str()), canonical(v)))
                .collect();
            format!("{{{}}}", fields.join(","))
        }
        Value::Array(list) => {
            let items: Vec<String> = list.iter().map(canonical).collect();
            format!("[{}]", items.join(","))
        }
        other => other.to_string(),
    }
}

pub struct Request<'a> {
    pub token: i64,
    pub machine: i64,
    pub module: &'a str,
    pub action: &'a str,
    /// Канонический вид.
    pub args: &'a str,
    pub run_as: &'a str,
    /// Пустая строка: файла нет или он ещё не принят.
    pub sha256: &'a str,
    pub script: Option<i64>,
    /// В `args` скрытый вид: под него подошёл бы любой другой текст, поэтому «всегда» и
    /// сценарии не действуют.
    pub secret: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    Run,
    Ask,
    Deny(&'static str),
}

/// `true`: ещё `tasks` задач сегодня можно.
pub fn within_day(c: &Connection, token: i64, tasks: i64, at: i64) -> rusqlite::Result<bool> {
    let spent: Option<(i64, i64)> = c
        .query_row(
            "SELECT tasks, bytes FROM usage WHERE token_id = ? AND day = ?",
            [token, at / DAY_S],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let (have, bytes) = spent.unwrap_or_default();
    Ok(have + tasks <= DAY_TASKS && bytes < DAY_BYTES)
}

pub fn spend(
    c: &Connection,
    token: i64,
    tasks: i64,
    bytes: usize,
    at: i64,
) -> rusqlite::Result<()> {
    c.execute(
        "INSERT INTO usage (token_id, day, tasks, bytes) VALUES (?, ?, ?, ?)
         ON CONFLICT DO UPDATE SET tasks = tasks + excluded.tasks, bytes = bytes + excluded.bytes",
        [token, at / DAY_S, tasks, bytes as i64],
    )?;
    Ok(())
}

pub fn forget_usage(c: &Connection, at: i64) -> rusqlite::Result<()> {
    c.execute("DELETE FROM usage WHERE day < ?", [at / DAY_S])?;
    Ok(())
}

/// Удаляет давно законченные задачи токена, если история не помещается в предел. Свежий итог
/// остаётся в любом случае: его ещё не успели прочитать.
pub fn trim_history(c: &Connection, token: i64, at: i64) -> rusqlite::Result<()> {
    let total: i64 = c.query_row(
        "SELECT coalesce(sum(bytes), 0) FROM tasks WHERE token_id = ?",
        [token],
        |r| r.get(0),
    )?;
    if total > HISTORY {
        c.execute(
            "DELETE FROM tasks WHERE id IN
               (SELECT id FROM (SELECT id, finished_at,
                                       sum(bytes) OVER (ORDER BY finished_at DESC, id DESC
                                                        ROWS UNBOUNDED PRECEDING) AS total
                                FROM tasks WHERE token_id = ? AND finished_at IS NOT NULL)
                WHERE total > ? AND finished_at <= ?)",
            [token, HISTORY, at - FRESH_S],
        )?;
    }
    Ok(())
}

/// Раз в час: то, что при окончании было свежим, больше некому удалить, если токен молчит.
pub fn trim_all(c: &Connection, at: i64) -> rusqlite::Result<()> {
    let tokens: Vec<i64> = c
        .prepare("SELECT DISTINCT token_id FROM tasks WHERE token_id IS NOT NULL")?
        .query_map([], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    for token in tokens {
        trim_history(c, token, at)?;
    }
    Ok(())
}

/// Возвращает прежние режимы вместо `full`: истёкших к `at`, а без него всех.
pub fn end_full(c: &Connection, at: Option<i64>) -> rusqlite::Result<()> {
    c.execute(
        "UPDATE modes SET mode = before, expires_at = NULL
         WHERE mode = 'full' AND (?1 IS NULL OR expires_at <= ?1)",
        [at],
    )?;
    Ok(())
}

fn mode_of(c: &Connection, token: i64, machine: i64, at: i64) -> rusqlite::Result<String> {
    let mode = c
        .query_row(
            "SELECT iif(expires_at <= ?, before, mode) FROM modes
             WHERE token_id = ? AND machine_id = ?",
            [at, token, machine],
            |r| r.get(0),
        )
        .optional()?;
    Ok(mode.unwrap_or_else(|| "ask".into()))
}

/// Единственное место, где решается, что можно токену. Опасность берётся из манифеста,
/// который сервер проверил сам; чего он не знает, то опасно.
pub fn verdict(c: &Connection, q: &Request, at: i64) -> rusqlite::Result<Verdict> {
    let (machines, actions) = scope(c, q.token)?;
    if actions.is_null() {
        return Ok(Verdict::Deny("токен удалён"));
    }
    if !machines.contains(&q.machine) {
        return Ok(Verdict::Deny("машина токену недоступна"));
    }
    let name = format!("{}.{}", q.module, q.action);
    let wake = name == "core.wol";
    if !listed(&actions, q.module, q.action) || (q.module == "core" && !wake) {
        return Ok(Verdict::Deny("действие токену недоступно"));
    }
    let kind = modules::action(c, q.machine, q.module, q.action)?;
    if modules::always_live(q.module, q.action).is_some()
        || kind.as_ref().is_some_and(|k| k.interactive)
    {
        return Ok(Verdict::Deny("интерактивные действия только из панели"));
    }
    let mode = mode_of(c, q.token, q.machine, at)?;
    if mode == "off" {
        return Ok(Verdict::Deny("доступ к машине выключен"));
    }
    let safe =
        q.run_as != "system" && q.module != "exec" && (wake || kind.is_some_and(|k| !k.dangerous));
    if safe || mode == "full" {
        return Ok(Verdict::Run);
    }
    if mode == "readonly" {
        return Ok(Verdict::Deny("режим разрешает только безопасные действия"));
    }
    let allowed: bool = c.query_row(
        "SELECT EXISTS (SELECT 1 FROM grants
                        WHERE token_id = ?1 AND machine_id = ?2 AND expires_at > ?3)
             OR EXISTS (SELECT 1 FROM rules
                        WHERE NOT ?9 AND token_id = ?1 AND machine_id = ?2
                          AND module = ?4 AND action = ?5
                          AND args = ?6 AND run_as = ?7 AND sha256 = ?8)",
        params![q.token, q.machine, at, q.module, q.action, q.args, q.run_as, q.sha256, q.secret],
        |r| r.get(0),
    )?;
    let saved = match q.script {
        Some(id) if mode == "scripts" && !q.secret => scripts::still_same(c, id, q)?,
        _ => false,
    };
    Ok(if allowed || saved {
        Verdict::Run
    } else {
        Verdict::Ask
    })
}

pub async fn tokens(State(app): State<Shared>) -> Result<Json, ApiError> {
    let tokens = app
        .db
        .call(|c| {
            let at = now();
            let rows: Vec<(i64, String, String)> = c
                .prepare("SELECT id, name, actions FROM tokens ORDER BY id")?
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .collect::<Result<_, _>>()?;
            let mut out = Vec::new();
            for (id, name, actions) in rows {
                let modes: Vec<Value> = c
                    .prepare(
                        "SELECT machine_id, iif(expires_at <= ?1, before, mode),
                                iif(expires_at <= ?1, NULL, expires_at), before
                         FROM modes WHERE token_id = ?2 ORDER BY machine_id",
                    )?
                    .query_map([at, id], |r| {
                        let mode: String = r.get(1)?;
                        let after: Option<String> =
                            (mode == "full").then(|| r.get(3)).transpose()?;
                        Ok(json!({
                            "machine": r.get::<_, i64>(0)?,
                            "mode": mode,
                            "expires_at": r.get::<_, Option<i64>>(2)?,
                            "after": after,
                        }))
                    })?
                    .collect::<Result<_, _>>()?;
                out.push(json!({
                    "id": id, "name": name, "machines": machines_of(c, id)?,
                    "actions": stored_json(&actions), "modes": modes,
                    "connect": assistants::state(c, id, at)?,
                }));
            }
            Ok(out)
        })
        .await?;
    Ok(Json(StatusCode::OK, json!({"tokens": tokens})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewToken {
    name: String,
    machines: Vec<i64>,
    actions: Vec<String>,
}

pub async fn create_token(
    State(app): State<Shared>,
    Extension(actor): Extension<Actor>,
    Parsed(body): Parsed<NewToken>,
) -> Result<Json, ApiError> {
    if !valid_label(&body.name) {
        return Err(ApiError::bad_request("name: 1-128 байт"));
    }
    if body.machines.len() > 1000 || body.actions.len() > 1000 {
        return Err(ApiError::bad_request("machines и actions: не больше 1000"));
    }
    let named = |a: &String| a == "*" || (valid_label(a) && a.contains('.'));
    if !body.actions.iter().all(named) {
        return Err(ApiError::bad_request("actions: «модуль.действие» или «*»"));
    }
    let secret = random_token().map_err(|_| ApiError::internal())?;
    let token = format!("{PREFIX}{secret}");
    let hash = sha256(token.as_bytes());
    let id = app
        .db
        .call(move |c| {
            for m in &body.machines {
                if !machines::active(c, *m)? {
                    return Ok(None);
                }
            }
            let (machines, actions) = (json!(body.machines), json!(body.actions));
            c.execute(
                "INSERT INTO tokens (name, hash, machines, actions, created_at)
                 VALUES (?, ?, ?, ?, ?)",
                params![
                    body.name,
                    hash,
                    machines.to_string(),
                    actions.to_string(),
                    now()
                ],
            )?;
            let id = c.last_insert_rowid();
            let audit = Audit {
                detail: json!({"token": id, "name": body.name, "machines": machines,
                               "actions": actions}),
                ..actor.audit("token.create")
            };
            db::audit(c, now(), audit)?;
            Ok(Some(id))
        })
        .await?
        .ok_or_else(|| ApiError::bad_request("machines: такой машины нет"))?;
    app.events.token(id);
    Ok(Json(StatusCode::CREATED, json!({"id": id, "token": token})))
}

/// Изменение прав: одной транзакцией вместе с последствиями для задач. `false` значит `404`.
async fn change(
    app: Shared,
    work: impl FnOnce(&App, &Connection, i64, &mut Vec<queue::Ready>) -> rusqlite::Result<bool>
        + Send
        + 'static,
) -> Result<Json, ApiError> {
    if queue::call(&app, work).await?.0 {
        Ok(Json(StatusCode::OK, json!({"ok": true})))
    } else {
        Err(ApiError::not_found())
    }
}

pub async fn delete_token(
    State(app): State<Shared>,
    Extension(actor): Extension<Actor>,
    Path(id): IdPath,
) -> Result<Json, ApiError> {
    let id = parse_id(&id)?;
    change(app, move |app, c, at, _| {
        if c.execute("DELETE FROM tokens WHERE id = ?", [id])? == 0 {
            return Ok(false);
        }
        let tasks = queue::halt(app, c, Some(id), at)?;
        let audit = Audit {
            detail: json!({"token": id, "cancelled": tasks}),
            ..actor.audit("token.delete")
        };
        db::audit(c, at, audit)?;
        app.events.token(id);
        app.events.approval(id);
        Ok(true)
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewMode {
    mode: String,
    #[serde(default, deserialize_with = "present")]
    ttl_s: Option<Option<i64>>,
}

pub async fn set_mode(
    State(app): State<Shared>,
    Extension(actor): Extension<Actor>,
    Path((token, machine)): Path<(String, String)>,
    Parsed(body): Parsed<NewMode>,
) -> Result<Json, ApiError> {
    let (token, machine) = (parse_id(&token)?, parse_id(&machine)?);
    let NewMode { mode, ttl_s } = body;
    if !["off", "readonly", "ask", "scripts", "full"].contains(&mode.as_str()) {
        return Err(ApiError::bad_request(
            "mode: off, readonly, ask, scripts или full",
        ));
    }
    if mode != "full" && ttl_s.is_some() {
        return Err(ApiError::bad_request("ttl_s: только для full"));
    }
    if matches!(ttl_s, Some(Some(s)) if !(1..=MAX_FULL_S).contains(&s)) {
        return Err(ApiError::bad_request("ttl_s: от 1 с до года или null"));
    }
    let ttl = if mode == "full" {
        ttl_s.unwrap_or(Some(FULL_S))
    } else {
        None
    };
    change(app, move |app, c, at, out| {
        if !machines_of(c, token)?.contains(&machine) {
            return Ok(false);
        }
        let expires = ttl.map(|t| at + t);
        c.execute(
            "INSERT INTO modes (token_id, machine_id, mode, expires_at) VALUES (?, ?, ?, ?)
             ON CONFLICT DO UPDATE SET before = iif(mode = 'full', before, mode),
                                       mode = excluded.mode, expires_at = excluded.expires_at",
            params![token, machine, mode, expires],
        )?;
        // Явно выбранный режим отменяет и прежние «15 минут».
        c.execute(
            "DELETE FROM grants WHERE token_id = ? AND machine_id = ?",
            [token, machine],
        )?;
        let audit = Audit {
            machine: Some(machine),
            detail: json!({"token": token, "mode": mode, "expires_at": expires}),
            ..actor.audit("llm.mode")
        };
        db::audit(c, at, audit)?;
        queue::review(app, c, token, at, out)?;
        app.events.token(token);
        Ok(true)
    })
    .await
}

/// «Стоп». Вместо `full` возвращается прежний режим, остальные не меняются: сбросив `off` или
/// `readonly` в `ask`, он дал бы новые права.
pub async fn stop(
    State(app): State<Shared>,
    Extension(actor): Extension<Actor>,
) -> Result<Json, ApiError> {
    change(app, move |app, c, at, _| {
        c.execute("DELETE FROM grants", [])?;
        end_full(c, None)?;
        assistants::forget_full(c)?;
        let tasks = queue::halt(app, c, None, at)?;
        let audit = Audit {
            detail: json!({"cancelled": tasks}),
            ..actor.audit("llm.stop")
        };
        db::audit(c, at, audit)?;
        app.events.token(0);
        app.events.approval(0);
        Ok(true)
    })
    .await
}

pub async fn approvals(State(app): State<Shared>) -> Result<Json, ApiError> {
    let online = app.hub.online();
    let a = app.clone();
    let body = app
        .db
        .call(move |c| {
            let at = now();
            let approvals: Vec<Value> = c
                .prepare(
                    "SELECT id, token_id, coalesce(wakes, machine_id), module, action, args,
                            run_as, approval_until, size, sha256, machine_id, ttl_s, secret
                     FROM tasks LEFT JOIN inputs ON task_id = id
                     WHERE state = 'pending_approval' AND approval_until > ? ORDER BY id",
                )?
                .query_map([at], |r| {
                    let size: Option<i64> = r.get(8)?;
                    let sha256: Option<String> = r.get(9)?;
                    let id: i64 = r.get(0)?;
                    // Разрешая «•••», владелец разрешил бы что угодно: ему видно настоящее.
                    let held = if r.get(12)? { a.secrets.get(id) } else { None };
                    let (args, secret) = match held {
                        Some(held) => (held.args, held.names),
                        None => (stored_json(&r.get::<_, String>(5)?), Vec::new()),
                    };
                    Ok(json!({
                        "id": id,
                        "token": r.get::<_, i64>(1)?,
                        "machine": r.get::<_, i64>(2)?,
                        "module": r.get::<_, String>(3)?,
                        "action": r.get::<_, String>(4)?,
                        "args": args,
                        "secret": secret,
                        "run_as": r.get::<_, String>(6)?,
                        "expires_at": r.get::<_, i64>(7)?,
                        "input": size.map(|s| json!({"size": s, "sha256": sha256})),
                        // Исполнитель: у `core.wol` это сосед, а не та машина, что в `machine`.
                        "online": online.contains(&r.get(10)?),
                        "ttl_s": r.get::<_, i64>(11)?,
                    }))
                })?
                .collect::<Result<_, _>>()?;
            let rules: Vec<Value> = c
                .prepare(
                    "SELECT id, token_id, machine_id, module, action, args, run_as FROM rules
                     ORDER BY id",
                )?
                .query_map([], |r| {
                    Ok(json!({
                        "id": r.get::<_, i64>(0)?,
                        "token": r.get::<_, i64>(1)?,
                        "machine": r.get::<_, i64>(2)?,
                        "module": r.get::<_, String>(3)?,
                        "action": r.get::<_, String>(4)?,
                        "args": stored_json(&r.get::<_, String>(5)?),
                        "run_as": r.get::<_, String>(6)?,
                    }))
                })?
                .collect::<Result<_, _>>()?;
            let grants: Vec<Value> = c
                .prepare(
                    "SELECT token_id, machine_id, expires_at FROM grants WHERE expires_at > ?
                     ORDER BY token_id, machine_id",
                )?
                .query_map([at], |r| {
                    Ok(json!({
                        "token": r.get::<_, i64>(0)?,
                        "machine": r.get::<_, i64>(1)?,
                        "expires_at": r.get::<_, i64>(2)?,
                    }))
                })?
                .collect::<Result<_, _>>()?;
            Ok(json!({"approvals": approvals, "rules": rules, "grants": grants}))
        })
        .await?;
    Ok(Json(StatusCode::OK, body))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Decision {
    decision: String,
}

pub async fn decide(
    State(app): State<Shared>,
    Extension(actor): Extension<Actor>,
    Path(id): IdPath,
    Parsed(body): Parsed<Decision>,
) -> Result<Json, ApiError> {
    let id = parse_id(&id)?;
    let decision = body.decision;
    if !["once", "always", "15m", "deny"].contains(&decision.as_str()) {
        return Err(ApiError::bad_request(
            "decision: once, always, 15m или deny",
        ));
    }
    let (found, _) = queue::call(&app, move |app, c, at, out| {
        let task: Option<(i64, i64, bool)> = c
            .query_row(
                "SELECT token_id, coalesce(wakes, machine_id), secret FROM tasks
                     WHERE id = ? AND token_id IS NOT NULL",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((token, machine, secret)) = task else {
            return Ok(Err(ApiError::not_found()));
        };
        // Опоздавшее нажатие не должно оставить после себя «всегда».
        if !queue::pending(c, id, at)? {
            return Ok(Err(ApiError::new(
                StatusCode::CONFLICT,
                "already_decided",
                "запрос уже закрыт",
            )));
        }
        if secret && decision == "always" {
            return Ok(Err(secret::refused("«всегда» для них запрещено")));
        }
        match decision.as_str() {
            "always" => {
                c.execute(
                    "INSERT OR IGNORE INTO rules
                         (token_id, machine_id, module, action, args, run_as, sha256)
                         SELECT token_id, coalesce(wakes, machine_id), module, action, args,
                                run_as, coalesce(sha256, '')
                         FROM tasks LEFT JOIN inputs ON task_id = id WHERE id = ?",
                    [id],
                )?;
            }
            "15m" => {
                c.execute(
                    "INSERT OR REPLACE INTO grants (token_id, machine_id, expires_at)
                         VALUES (?, ?, ?)",
                    [token, machine, at + GRANT_S],
                )?;
            }
            _ => {}
        }
        queue::decide(app, c, id, decision != "deny", at, out)?;
        let audit = Audit {
            machine: Some(machine),
            task: Some(id),
            detail: json!({"token": token, "decision": decision}),
            ..actor.audit("llm.decision")
        };
        db::audit(c, at, audit)?;
        queue::review(app, c, token, at, out)?;
        Ok(Ok(()))
    })
    .await?;
    found?;
    Ok(Json(StatusCode::OK, json!({"ok": true})))
}

pub async fn delete_rule(
    State(app): State<Shared>,
    Extension(actor): Extension<Actor>,
    Path(id): IdPath,
) -> Result<Json, ApiError> {
    let id = parse_id(&id)?;
    change(app, move |app, c, at, _| {
        let found: Option<(i64, i64, String, String)> = c
            .query_row(
                "DELETE FROM rules WHERE id = ? RETURNING token_id, machine_id, module, action",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;
        let Some((token, machine, module, action)) = found else {
            return Ok(false);
        };
        let audit = Audit {
            machine: Some(machine),
            detail: json!({"token": token, "module": module, "action": action}),
            ..actor.audit("llm.rule.delete")
        };
        db::audit(c, at, audit)?;
        app.events.approval(id);
        Ok(true)
    })
    .await
}

pub async fn delete_grant(
    State(app): State<Shared>,
    Extension(actor): Extension<Actor>,
    Path((token, machine)): Path<(String, String)>,
) -> Result<Json, ApiError> {
    let (token, machine) = (parse_id(&token)?, parse_id(&machine)?);
    change(app, move |app, c, at, _| {
        let n = c.execute(
            "DELETE FROM grants WHERE token_id = ? AND machine_id = ?",
            [token, machine],
        )?;
        if n == 0 {
            return Ok(false);
        }
        let audit = Audit {
            machine: Some(machine),
            detail: json!({"token": token}),
            ..actor.audit("llm.grant.delete")
        };
        db::audit(c, at, audit)?;
        app.events.approval(token);
        Ok(true)
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn rate_is_per_token() {
        let r = Rates::default();
        let t = Instant::now();
        for _ in 0..200 {
            assert!(r.allow(1, t));
        }
        assert!(!r.allow(1, t) && r.allow(2, t));
        let later = t + Duration::from_secs(1);
        assert_eq!((0..30).filter(|_| r.allow(1, later)).count(), 20);
    }

    #[test]
    fn canonical_args() {
        let a: Value = serde_json::from_str(r#"{"b":[1,{"y":2,"x":"\n"}],"a":null}"#).unwrap();
        assert_eq!(canonical(&a), r#"{"a":null,"b":[1,{"x":"\n","y":2}]}"#);
        assert_ne!(canonical(&json!({"a": 1})), canonical(&json!({"a": "1"})));
    }

    /// Токен 1 для машины 1 с модулем `files`: `list` безопасно, `write` опасно.
    fn base(actions: Value) -> Connection {
        let c = db::memory();
        let sha = "a".repeat(64);
        let manifest = json!({"component": "module", "name": "files", "version": "1.0.0",
            "api": 1, "target": "x86_64-unknown-linux-gnu", "size": 1, "sha256": sha,
            "actions": [{"name": "list", "dangerous": false}, {"name": "write", "dangerous": true},
                        {"name": "live", "dangerous": false, "interactive": true}]});
        let hello = json!({"modules": [{"name": "files", "version": "1.0.0", "sha256": sha}]});
        for id in [1, 2] {
            c.execute(
                "INSERT INTO machines (id, name, public_key, created_at, last_seen, last_ip, hello)
                 VALUES (?1, 'pc', ?1, 0, 0, '', ?2)",
                params![id, hello.to_string()],
            )
            .unwrap();
        }
        c.execute(
            "INSERT INTO modules (name, sha256, machine_id, version, target, size, manifest,
                                  signed, uploaded)
             VALUES ('files', ?, 0, '1.0.0', '', 1, ?, 1, 0)",
            [sha, manifest.to_string()],
        )
        .unwrap();
        c.execute(
            "INSERT INTO tokens (id, name, hash, machines, actions, created_at)
             VALUES (1, 't', x'00', '[1]', ?, 0)",
            [actions.to_string()],
        )
        .unwrap();
        c
    }

    fn of<'a>(module: &'a str, action: &'a str) -> Request<'a> {
        Request {
            token: 1,
            machine: 1,
            module,
            action,
            args: "{}",
            run_as: "user",
            sha256: "",
            script: None,
            secret: false,
        }
    }

    fn mode(c: &Connection, mode: &str, expires: Option<i64>) {
        c.execute(
            "INSERT OR REPLACE INTO modes (token_id, machine_id, mode, expires_at)
             VALUES (1, 1, ?, ?)",
            params![mode, expires],
        )
        .unwrap();
    }

    /// r: выполнить, a: спросить, d: отказать.
    fn letter(c: &Connection, q: &Request, at: i64) -> char {
        match verdict(c, q, at).unwrap() {
            Verdict::Run => 'r',
            Verdict::Ask => 'a',
            Verdict::Deny(_) => 'd',
        }
    }

    #[test]
    fn modes_and_danger() {
        let c = base(json!(["*"]));
        let asked = [
            of("files", "list"),
            of("core", "wol"),
            of("files", "write"),
            of("exec", "run"),
            Request {
                run_as: "system",
                ..of("files", "list")
            },
            of("files", "unknown"),
            of("other", "list"),
            // Не разрешается ни в каком режиме.
            of("exec", "shell"),
            of("screen", "control"),
            of("files", "live"),
            of("core", "uninstall"),
            of("core", "module_install"),
            of("assistant", "connect"),
        ];
        let line = |at| asked.iter().map(|q| letter(&c, q, at)).collect::<String>();
        assert_eq!(line(0), "rraaaaadddddd", "по умолчанию ask");
        for (name, want) in [
            ("off", "ddddddddddddd"),
            ("readonly", "rrddddddddddd"),
            ("ask", "rraaaaadddddd"),
            ("scripts", "rraaaaadddddd"),
            ("full", "rrrrrrrdddddd"),
        ] {
            mode(&c, name, None);
            assert_eq!(line(0), want, "{name}");
        }
        mode(&c, "full", Some(100));
        assert_eq!(line(99), "rrrrrrrdddddd");
        assert_eq!(line(100), "rraaaaadddddd");
        // Подпись не подтверждена: пометке «безопасно» верить нельзя.
        c.execute("UPDATE modules SET signed = 0", []).unwrap();
        assert_eq!(letter(&c, &of("files", "list"), 100), 'a');
    }

    #[test]
    fn token_scope() {
        let c = base(json!(["files.list"]));
        mode(&c, "full", None);
        assert_eq!(letter(&c, &of("files", "list"), 0), 'r');
        assert_eq!(letter(&c, &of("files", "write"), 0), 'd');
        let foreign = Request {
            machine: 2,
            ..of("files", "list")
        };
        assert_eq!(letter(&c, &foreign, 0), 'd');
        c.execute("UPDATE machines SET revoked_at = 1 WHERE id = 1", [])
            .unwrap();
        assert_eq!(letter(&c, &of("files", "list"), 0), 'd');
        let c = base(json!([]));
        assert_eq!(letter(&c, &of("files", "list"), 0), 'd');
        let c = base(json!(["*"]));
        c.execute("DELETE FROM tokens", []).unwrap();
        assert_eq!(letter(&c, &of("files", "list"), 0), 'd');
    }

    #[test]
    fn rules_match_exactly() {
        let c = base(json!(["*"]));
        c.execute(
            "INSERT INTO rules (token_id, machine_id, module, action, args, run_as, sha256)
             VALUES (1, 1, 'files', 'write', '{\"p\":1}', 'user', 'aa')",
            [],
        )
        .unwrap();
        let exact = || Request {
            args: "{\"p\":1}",
            sha256: "aa",
            ..of("files", "write")
        };
        assert_eq!(letter(&c, &exact(), 0), 'r');
        for other in [
            Request {
                args: "{\"p\":2}",
                ..exact()
            },
            Request {
                sha256: "bb",
                ..exact()
            },
            Request {
                sha256: "",
                ..exact()
            },
            Request {
                run_as: "system",
                ..exact()
            },
            Request {
                action: "write2",
                ..exact()
            },
        ] {
            assert_eq!(letter(&c, &other, 0), 'a');
        }
        let hidden = Request {
            secret: true,
            ..exact()
        };
        assert_eq!(
            letter(&c, &hidden, 0),
            'a',
            "скрытому виду правило не верит"
        );
        mode(&c, "readonly", None);
        assert_eq!(letter(&c, &exact(), 0), 'd', "readonly сильнее «всегда»");
        mode(&c, "ask", None);
        c.execute(
            "INSERT INTO grants (token_id, machine_id, expires_at) VALUES (1, 1, 50)",
            [],
        )
        .unwrap();
        let run = of("exec", "run");
        assert_eq!((letter(&c, &run, 49), letter(&c, &run, 50)), ('r', 'a'));
    }

    #[test]
    fn scripts_must_not_change() {
        let c = base(json!(["*"]));
        c.execute(
            "INSERT INTO scripts (id, name, module, action, args, run_as, machines)
             VALUES (7, 's', 'exec', 'run', '{}', 'user', '[1]')",
            [],
        )
        .unwrap();
        let q = || Request {
            script: Some(7),
            ..of("exec", "run")
        };
        assert_eq!(letter(&c, &q(), 0), 'a', "в ask сценарий тоже спрашивает");
        mode(&c, "scripts", None);
        assert_eq!(letter(&c, &q(), 0), 'r');
        assert_eq!(letter(&c, &of("exec", "run"), 0), 'a');
        let hidden = Request {
            secret: true,
            ..q()
        };
        assert_eq!(letter(&c, &hidden, 0), 'a');
        for change in ["args = '{\"cmd\":1}'", "args = '{}', machines = '[2]'"] {
            c.execute(&format!("UPDATE scripts SET {change}"), [])
                .unwrap();
            assert_eq!(letter(&c, &q(), 0), 'a', "{change}");
        }
    }
}
