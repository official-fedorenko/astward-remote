//! Задачи: создание, отправка, итоги, просмотр и отмена.

use crate::{
    api::{detached, parse_id, stored_json, ApiError, IdPath, Json, Parsed},
    artifacts, assistants,
    auth::Actor,
    db::{self, Audit},
    hub::{Buf, Output, Unfinished},
    inputs::{self, Declared},
    llm::{self, canonical, Verdict},
    machines, modules, provision,
    queue::{self, APPROVAL_S},
    scripts, secret,
    storage::{self, quota_left},
    terminal::{close_if_abandoned, Terminal, View},
    util::{clip, hex, lock, log, now, sha256, valid_label},
    wol, App, Shared,
};
use axum::{
    extract::{rejection::QueryRejection, Path, Query, State},
    http::StatusCode,
    Extension,
};
use homectl_proto::{
    msg::{Done, RunAsWire, Status},
    valid_module_name,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Deserializer};
use serde_json::{json, Map, Value};
use std::sync::{Arc, Mutex};

const DEFAULT_TIMEOUT_MS: u64 = 60_000;
const INPUT_TIMEOUT_MS: u64 = 3600 * 1000;
const MAX_TIMEOUT_MS: u64 = 24 * 3600 * 1000;
/// Вместе с остальными полями сообщение `task` должно поместиться в один кадр.
const MAX_ARGS: usize = 60 * 1024;
const MAX_RESULT: usize = 32 * 1024;
/// Примерный размер строки задачи без аргументов и вывода.
const ROW_BYTES: usize = 512;
const KEEP_S: i64 = 30 * 24 * 3600;
const MAX_TTL_S: i64 = 7 * 24 * 3600;
/// Столько сервер помнит `request_id`.
const REPEAT_S: i64 = 24 * 3600;

/// Конечные состояния: из них задача уже не выходит.
pub const FINAL: &str = "('ok','error','cancelled','timeout','lost','expired','denied')";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewTask {
    machine: Option<i64>,
    group: Option<String>,
    module: Option<String>,
    action: Option<String>,
    args: Option<Map<String, Value>>,
    run_as: Option<RunAsWire>,
    #[serde(default, deserialize_with = "present")]
    timeout_ms: Option<Option<u64>>,
    #[serde(default)]
    ttl_s: i64,
    input: Option<Declared>,
    script_id: Option<i64>,
    request_id: Option<String>,
}

/// Отличает `"timeout_ms": null` от отсутствующего поля.
pub fn present<'de, T: Deserialize<'de>, D: Deserializer<'de>>(
    d: D,
) -> Result<Option<Option<T>>, D::Error> {
    Option::deserialize(d).map(Some)
}

pub struct Spec {
    pub module: String,
    pub action: String,
    pub args: Value,
    pub run_as: RunAsWire,
    /// Как в запросе: внешний `None` значит «по умолчанию».
    pub timeout_ms: Option<Option<u64>>,
    pub input: Option<Declared>,
}

/// Что запустить: действие из запроса или сценарий.
enum What {
    Action(Spec),
    Script {
        id: i64,
        timeout_ms: Option<Option<u64>>,
    },
}

/// `request_id` и хеш всего запроса: под тем же номером может прийти другой.
struct Repeat {
    id: String,
    body: Vec<u8>,
    /// Вместо `body`, если в запросе есть скрытое.
    marked: Vec<u8>,
}

struct Order {
    what: What,
    ttl_s: i64,
    repeat: Option<Repeat>,
}

pub fn check_action(module: &str, action: &str, args: &Value) -> Result<(), ApiError> {
    if module == "core" {
        match action {
            "wol" if args.as_object().is_some_and(|a| !a.is_empty()) => {
                return Err(ApiError::bad_request(
                    "core.wol: адрес подберёт сервер, args не нужны",
                ))
            }
            "wol" | "uninstall" | "reconfigure" => {}
            // Для установки и удаления модулей есть /machines/{id}/modules.
            _ => return Err(ApiError::not_supported("это действие core")),
        }
    } else if module == assistants::MODULE {
        return Err(assistants::only_by_button());
    } else if !valid_module_name(module) {
        return Err(ApiError::bad_request("module: неверное имя"));
    }
    if !valid_label(action) || action.len() > 64 {
        return Err(ApiError::bad_request("action: неверное имя"));
    }
    if args.to_string().len() > MAX_ARGS {
        return Err(ApiError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "too_large",
            "args больше 60 КиБ",
        ));
    }
    Ok(())
}

/// Что можно проверить без базы.
fn check(body: NewTask) -> Result<What, ApiError> {
    if matches!(body.timeout_ms, Some(Some(ms)) if !(1..=MAX_TIMEOUT_MS).contains(&ms)) {
        return Err(ApiError::bad_request("timeout_ms: от 1 до суток"));
    }
    if !(0..=MAX_TTL_S).contains(&body.ttl_s) {
        return Err(ApiError::bad_request("ttl_s: от 0 до 7 суток"));
    }
    if let Some(id) = body.script_id {
        let own = body.module.is_some()
            || body.action.is_some()
            || body.args.is_some()
            || body.run_as.is_some()
            || body.input.is_some();
        if own {
            return Err(ApiError::bad_request(
                "script_id: действие и параметры берутся из сценария",
            ));
        }
        return Ok(What::Script {
            id,
            timeout_ms: body.timeout_ms,
        });
    }
    let (Some(module), Some(action)) = (body.module, body.action) else {
        return Err(ApiError::bad_request("нужны module и action"));
    };
    let args = Value::Object(body.args.unwrap_or_default());
    check_action(&module, &action, &args)?;
    Ok(What::Action(Spec {
        module,
        action,
        args,
        run_as: body.run_as.unwrap_or(RunAsWire::User),
        timeout_ms: body.timeout_ms,
        input: body.input,
    }))
}

struct Resolved {
    /// Интерактивное действие и чем его открывать.
    live: Option<View>,
    timeout_ms: Option<u64>,
}

/// Сверка запроса с манифестом модуля на машине. `None`: манифест неизвестен.
fn resolve(spec: &Spec, kind: Option<modules::Kind>, group: bool) -> Result<Resolved, ApiError> {
    let declared = match kind.as_ref().filter(|k| k.interactive) {
        None => None,
        Some(k) => match k.live.as_deref() {
            None => Some(View::Terminal),
            Some("screen") => Some(View::Screen),
            Some(_) => {
                return Err(ApiError::not_supported(
                    "такое живое действие: модуль новее сервера",
                ))
            }
        },
    };
    let live = modules::always_live(&spec.module, &spec.action).or(declared);
    let interactive = live.is_some();
    match (&spec.input, &kind) {
        (Some(_), None) => {
            return Err(ApiError::bad_request(
                "input: манифест модуля на этой машине неизвестен",
            ))
        }
        (Some(_), Some(k)) if !k.file_input => {
            return Err(ApiError::bad_request("input: действие не принимает файл"))
        }
        (None, Some(k)) if k.file_input => {
            return Err(ApiError::bad_request(
                "действию нужен input с размером файла",
            ))
        }
        _ => {}
    }
    if group && (interactive || spec.input.is_some()) {
        return Err(ApiError::bad_request(
            "group: только для действий без входного файла и терминала",
        ));
    }
    let timeout_ms = match spec.timeout_ms {
        Some(None) if !interactive => {
            return Err(ApiError::bad_request(
                "timeout_ms: null только у интерактивных действий",
            ))
        }
        Some(t) => t,
        None if interactive => None,
        None if spec.input.is_some() => Some(INPUT_TIMEOUT_MS),
        None => Some(DEFAULT_TIMEOUT_MS),
    };
    Ok(Resolved { live, timeout_ms })
}

pub fn run_as_name(run_as: RunAsWire) -> &'static str {
    match run_as {
        RunAsWire::User => "user",
        RunAsWire::System => "system",
    }
}

pub async fn create(
    State(app): State<Shared>,
    Extension(actor): Extension<Actor>,
    Parsed(raw): Parsed<Value>,
) -> Result<Json, ApiError> {
    let text = canonical(&raw);
    let (hash, marked) = (sha256(text.as_bytes()), app.secrets.mark(&text));
    drop(text);
    let mut body: NewTask =
        serde_json::from_value(raw).map_err(|e| ApiError::bad_request(format!("JSON: {e}")))?;
    let (target, group) = match (body.machine.take(), body.group.take()) {
        (Some(id), None) => (Target::Machine(id), false),
        (None, Some(name)) => (Target::Group(name), true),
        _ => {
            return Err(ApiError::bad_request(
                "нужно что-то одно: machine или group",
            ))
        }
    };
    let repeat = match body.request_id.take() {
        Some(id) if valid_label(&id) && id.chars().count() <= 64 => Some(Repeat {
            id,
            body: hash,
            marked,
        }),
        Some(_) => return Err(ApiError::bad_request("request_id: 1-64 знака")),
        None => None,
    };
    let ttl_s = body.ttl_s;
    let what = check(body)?;
    if let What::Action(Spec {
        input: Some(input), ..
    }) = &what
    {
        input.check(app.limits)?;
    }
    let order = Order {
        what,
        ttl_s,
        repeat,
    };
    let made = detached(launch(app, actor, order, target)).await?;
    if group {
        let ids: Vec<i64> = made.tasks.iter().map(|(id, _)| *id).collect();
        return Ok(Json(made.status(), json!({"tasks": ids})));
    }
    made.one()
}

/// Задача, которую сервер составил сам.
pub async fn launch_one(
    app: Shared,
    actor: Actor,
    spec: Spec,
    machine: i64,
) -> Result<Json, ApiError> {
    let order = Order {
        what: What::Action(spec),
        ttl_s: 0,
        repeat: None,
    };
    detached(launch(app, actor, order, Target::Machine(machine)))
        .await?
        .one()
}

/// Задача сервера внутри его транзакции. Отправляет её вызывающий. `None`: ставить некому.
pub fn own_task(
    app: &App,
    c: &Connection,
    spec: Spec,
    machine: i64,
    ttl_s: i64,
) -> rusqlite::Result<Option<i64>> {
    let server = Actor {
        name: "server".into(),
        ip: String::new(),
        session: Vec::new(),
        token: None,
    };
    let order = Order {
        what: What::Action(spec),
        ttl_s,
        repeat: None,
    };
    let target = Target::Machine(machine);
    let made = record(c, &server, order, target, &app.hub.online(), app.limits)?;
    Ok(made
        .ok()
        .and_then(|r| r.made.tasks.first().map(|(id, _)| *id)))
}

enum Target {
    Machine(i64),
    Group(String),
}

/// Задачи и их состояния. `new`: созданы сейчас, а не найдены по `request_id`.
struct Made {
    new: bool,
    tasks: Vec<(i64, String)>,
}

impl Made {
    fn status(&self) -> StatusCode {
        if self.new {
            StatusCode::CREATED
        } else {
            StatusCode::OK
        }
    }

    fn one(&self) -> Result<Json, ApiError> {
        let (id, state) = self.tasks.first().ok_or_else(ApiError::not_found)?;
        let status = if state == "pending_approval" {
            StatusCode::ACCEPTED
        } else {
            self.status()
        };
        Ok(Json(status, json!({"id": id, "state": state})))
    }
}

struct Recorded {
    made: Made,
    live: Option<View>,
    empty_input: bool,
    /// Настоящие аргументы задач, у которых записан скрытый вид.
    secrets: Vec<(i64, secret::Held)>,
}

/// Записывает задачи и отправляет их. Вызывать через `detached`: если клиент отключится,
/// созданное всё равно должно быть отправлено.
async fn launch(app: Shared, actor: Actor, order: Order, target: Target) -> Result<Made, ApiError> {
    let online = app.hub.online();
    let (who, limits) = (actor.clone(), app.limits);
    // Запись и отправка в разных транзакциях: у отправленной задачи номер точно сохранён.
    let a = app.clone();
    let recorded = app
        .db
        .run(move |conn| {
            let mut made = db::with_tx(conn, |c| record(c, &who, order, target, &online, limits))?;
            // Ещё в потоке базы: подтверждение не должно опередить настоящие аргументы.
            if let Ok(made) = &mut made {
                a.secrets.put(std::mem::take(&mut made.secrets));
            }
            Ok(made)
        })
        .await??;
    let Recorded {
        mut made,
        live,
        empty_input,
        ..
    } = recorded;
    if !made.new {
        return Ok(made);
    }
    for (id, state) in &mut made.tasks {
        let id = *id;
        app.events.task(id, state);
        match state.as_str() {
            "awaiting_input" if empty_input => {
                *state = inputs::complete(&app, &actor, id).await?;
            }
            "pending_approval" => app.events.approval(id),
            "queued" => {
                let terminal = live.map(|view| Terminal::new(view, actor.session.clone()));
                let t = terminal.clone();
                let sent = queue::call(&app, move |app, c, at, out| {
                    queue::send(app, c, id, t, at, out)
                });
                // Ошибка базы уже в логе, остальные задачи группы она не останавливает.
                if let Ok((new, sent)) = sent.await {
                    *state = sent.into_iter().next().map_or(new, |(_, s)| s);
                }
                if let (Some(terminal), "sent") = (terminal, state.as_str()) {
                    close_if_abandoned(app.clone(), id as u64, terminal);
                }
            }
            _ => {}
        }
    }
    Ok(made)
}

/// Задачи, уже созданные по этому `request_id`.
fn repeated(
    c: &Connection,
    owner: i64,
    repeat: &Repeat,
    at: i64,
) -> rusqlite::Result<Option<Result<Made, ApiError>>> {
    let found: Option<(Vec<u8>, String)> = c
        .query_row(
            "SELECT body, tasks FROM requests
             WHERE token_id = ? AND request_id = ? AND created_at > ?",
            params![owner, repeat.id, at - REPEAT_S],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((body, ids)) = found else {
        return Ok(None);
    };
    if body != repeat.body && body != repeat.marked {
        return Ok(Some(Err(ApiError::new(
            StatusCode::CONFLICT,
            "request_id_reused",
            "с этим request_id уже был другой запрос",
        ))));
    }
    let tasks = c
        .prepare(
            "SELECT id, state FROM tasks WHERE id IN (SELECT value FROM json_each(?)) ORDER BY id",
        )?
        .query_map([ids], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    Ok(Some(Ok(Made { new: false, tasks })))
}

struct Plan {
    /// Кому уйдёт задача.
    machine: i64,
    /// То, что ляжет в базу: у скрытого скрытый вид.
    args: Value,
    held: Option<secret::Held>,
    timeout_ms: Option<u64>,
    /// Спящая машина, если будим её через соседа.
    wakes: Option<i64>,
    state: &'static str,
}

/// Всё проверяется до первой вставки: внутренний `Err` транзакцию не отменяет.
fn record(
    c: &Connection,
    who: &Actor,
    order: Order,
    target: Target,
    online: &std::collections::HashSet<i64>,
    limits: crate::storage::Limits,
) -> rusqlite::Result<Result<Recorded, ApiError>> {
    let at = now();
    let owner = who.token.unwrap_or(0);
    if let Some(repeat) = &order.repeat {
        if let Some(found) = repeated(c, owner, repeat, at)? {
            return Ok(found.map(|made| Recorded {
                made,
                live: None,
                empty_input: false,
                secrets: Vec::new(),
            }));
        }
    }
    let day_over = || {
        Ok(Err(ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "daily_limit",
            "суточный предел токена исчерпан, он обновится в 00:00 UTC",
        )))
    };
    if let Some(token) = who.token {
        if !llm::within_day(c, token, 1, at)? {
            return day_over();
        }
    }
    let group = matches!(target, Target::Group(_));
    let mut machines = match target {
        Target::Machine(id) if machines::active(c, id)? => vec![id],
        Target::Machine(_) => vec![],
        Target::Group(name) => machines::in_group(c, &name)?,
    };
    if let Some(token) = who.token {
        let own = llm::machines_of(c, token)?;
        machines.retain(|m| own.contains(m));
    }
    if machines.is_empty() {
        return Ok(Err(ApiError::not_found()));
    }
    let (spec, script) = match order.what {
        What::Action(spec) => (spec, None),
        What::Script { id, timeout_ms } => {
            let Some(s) = scripts::load(c, id)? else {
                return Ok(Err(ApiError::not_found()));
            };
            if s.module == assistants::MODULE {
                return Ok(Err(assistants::only_by_button()));
            }
            machines.retain(|m| s.machines.contains(m));
            if machines.is_empty() {
                return Ok(Err(ApiError::bad_request("сценарий не для этой машины")));
            }
            let spec = Spec {
                module: s.module,
                action: s.action,
                args: Value::Object(s.args),
                run_as: s.run_as,
                timeout_ms,
                input: None,
            };
            (spec, Some(id))
        }
    };
    let ttl_s = order.ttl_s;
    let run_as = run_as_name(spec.run_as);
    let wake = spec.module == "core" && spec.action == "wol";
    let conflict = |code, text| Ok(Err(ApiError::new(StatusCode::CONFLICT, code, text)));
    let mut plan = Vec::new();
    let mut live = None;
    for machine in machines {
        let kind = modules::action(c, machine, &spec.module, &spec.action)?;
        let how = match resolve(&spec, kind, group) {
            Ok(how) => how,
            Err(e) => return Ok(Err(e)),
        };
        if how.live.is_some() && ttl_s > 0 {
            return Ok(Err(ApiError::bad_request(
                "ttl_s: интерактивное действие в очередь не ставится",
            )));
        }
        live = live.or(how.live);
        let rule = secret::rule(c, Some(machine), &spec.module, &spec.action)?;
        let (args, held) = match rule.hide(&spec.args) {
            None => (spec.args.clone(), None),
            Some(_) if ttl_s > 0 => {
                return Ok(Err(ApiError::bad_request(
                    "ttl_s: задача со скрытыми аргументами в очередь не ставится",
                )))
            }
            Some((view, names)) => {
                let args = spec.args.clone();
                (view, Some(secret::Held { args, names }))
            }
        };
        let mut state = "queued";
        if let Some(token) = who.token {
            let request = llm::Request {
                token,
                machine,
                module: &spec.module,
                action: &spec.action,
                args: &canonical(&args),
                run_as,
                sha256: "",
                script,
                secret: held.is_some(),
            };
            match llm::verdict(c, &request, at)? {
                Verdict::Run => {}
                Verdict::Ask => state = "pending_approval",
                Verdict::Deny(why) => {
                    let audit = Audit {
                        machine: Some(machine),
                        detail: json!({"module": spec.module, "action": spec.action,
                                       "run_as": run_as, "reason": why}),
                        ..who.audit("task.refused")
                    };
                    db::audit(c, at, audit)?;
                    llm::spend(c, token, 1, 0, at)?;
                    return Ok(Err(ApiError::new(StatusCode::FORBIDDEN, "denied", why)));
                }
            }
        }
        // Спрашивать о файле рано: его содержимое ещё неизвестно.
        if spec.input.is_some() {
            state = "awaiting_input";
        }
        let mut one = Plan {
            machine,
            args,
            held,
            timeout_ms: how.timeout_ms,
            wakes: None,
            state,
        };
        if wake {
            if online.contains(&machine) {
                if group {
                    continue;
                }
                return conflict("already_online", "машина уже на связи");
            }
            match wol::plan(c, machine, online)? {
                Some(p) => {
                    one.machine = p.helper;
                    one.args = p.args;
                    one.wakes = Some(machine);
                }
                None if group => continue,
                None => {
                    return conflict(
                        "no_neighbour",
                        "будить некому: в той же сети никого на связи",
                    )
                }
            }
        }
        plan.push(one);
    }
    if let Some(token) = who.token {
        let open: i64 = c.query_row(
            &format!("SELECT count(*) FROM tasks WHERE token_id = ? AND state NOT IN {FINAL}"),
            [token],
            |r| r.get(0),
        )?;
        if open + plan.len() as i64 > llm::MAX_OPEN {
            return Ok(Err(ApiError::new(
                StatusCode::TOO_MANY_REQUESTS,
                "too_many_tasks",
                "у токена слишком много незаконченных задач",
            )));
        }
        if !llm::within_day(c, token, plan.len() as i64, at)? {
            return day_over();
        }
    }
    if let Some(input) = &spec.input {
        if quota_left(c, "inputs", limits, who.token.is_some())? < input.size {
            return Ok(Err(ApiError::new(
                StatusCode::INSUFFICIENT_STORAGE,
                "quota",
                "место для входных файлов на сервере кончилось",
            )));
        }
    }

    let hidden = plan.iter().any(|p| p.held.is_some());
    let mut secrets = Vec::new();
    let mut tasks = Vec::new();
    for p in plan {
        let text = canonical(&p.args);
        c.execute(
            "INSERT INTO tasks (machine_id, module, action, args, run_as, timeout_ms, state,
                                created_by, created_at, token_id, script_id, ttl_s, expires_at,
                                approval_until, wakes, bytes, secret)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            params![
                p.machine,
                spec.module,
                spec.action,
                text,
                run_as,
                p.timeout_ms.map(|t| t as i64),
                p.state,
                who.name,
                at,
                who.token,
                script,
                ttl_s,
                at + ttl_s,
                (p.state == "pending_approval").then_some(at + APPROVAL_S),
                p.wakes,
                (ROW_BYTES + text.len()) as i64,
                p.held.is_some(),
            ],
        )?;
        let id = c.last_insert_rowid();
        if let Some(token) = who.token {
            llm::spend(c, token, 1, ROW_BYTES + text.len(), at)?;
        }
        if let Some(input) = &spec.input {
            c.execute(
                "INSERT INTO inputs (task_id, size, sha256, touched_at) VALUES (?, ?, ?, ?)",
                params![id, input.size as i64, input.sha256, at],
            )?;
        }
        let audit = Audit {
            machine: Some(p.machine),
            task: Some(id),
            detail: json!({"module": spec.module, "action": spec.action, "run_as": run_as,
                           "args": db::audit_args(&text, who.token.is_some()),
                           "args_sha256": hex(&sha256(text.as_bytes())), "wakes": p.wakes, "script": script,
                           "state": p.state}),
            ..who.audit("task.create")
        };
        db::audit(c, at, audit)?;
        tasks.push((id, p.state.to_owned()));
        secrets.extend(p.held.map(|held| (id, held)));
    }
    if let Some(repeat) = &order.repeat {
        let body = if hidden { &repeat.marked } else { &repeat.body };
        let ids: Vec<i64> = tasks.iter().map(|(id, _)| *id).collect();
        c.execute(
            "INSERT OR REPLACE INTO requests (token_id, request_id, body, tasks, created_at)
             VALUES (?, ?, ?, ?, ?)",
            params![owner, repeat.id, body, json!(ids).to_string(), at],
        )?;
    }
    Ok(Ok(Recorded {
        made: Made { new: true, tasks },
        live,
        secrets,
        empty_input: spec.input.is_some_and(|i| i.size == 0),
    }))
}

#[derive(Clone)]
pub struct Outcome {
    pub state: &'static str,
    exit_code: Option<i32>,
    result: Option<String>,
    error: Option<(String, String)>,
}

impl Outcome {
    pub fn state(state: &'static str) -> Self {
        Self {
            state,
            exit_code: None,
            result: None,
            error: None,
        }
    }

    pub fn error(code: &str, message: &str) -> Self {
        Self::refused("error", code, message)
    }

    pub fn refused(state: &'static str, code: &str, message: &str) -> Self {
        Self {
            error: Some((code.into(), message.into())),
            ..Self::state(state)
        }
    }

    fn from_done(done: Done, large: &Buf) -> Self {
        let mut out = Self::state(match done.status {
            Status::Ok => "ok",
            Status::Error => "error",
            Status::Cancelled => "cancelled",
            Status::Timeout => "timeout",
        });
        out.exit_code = done.exit_code;
        out.error = done.error.map(|e| {
            let (mut code, mut message) = (e.code, e.message);
            clip(&mut code, 64);
            clip(&mut message, 4096);
            (code, message)
        });
        if done.status == Status::Ok && !large.data.is_empty() {
            // Обрезанный JSON бесполезен, поэтому здесь ошибка, а не `truncated`.
            if large.truncated {
                return Self::error(
                    "bad_result",
                    "результат больше 1 МиБ или у сервера нет места под вывод",
                );
            }
            match serde_json::from_slice::<Value>(&large.data) {
                Ok(v) => out.result = Some(v.to_string()),
                Err(_) => return Self::error("bad_result", "результат не JSON"),
            }
        } else if !done.result.is_null() {
            let text = done.result.to_string();
            if text.len() > MAX_RESULT {
                return Self::error("bad_result", "result больше 32 КиБ");
            }
            out.result = Some(text);
        }
        out
    }
}

pub async fn running(app: &App, id: u64) {
    let _ = app
        .db
        .call(move |c| {
            c.execute(
                "UPDATE tasks SET state = 'running' WHERE id = ? AND state IN ('queued','sent')",
                [id as i64],
            )
        })
        .await;
    app.events.task(id as i64, "running");
}

/// `failed`: артефакт задачи не сохранён.
pub async fn done(app: &App, conn: u64, done: Done, failed: Option<artifacts::Fail>) {
    let id = done.id;
    if let Some(output) = app.hub.finishing(conn, id) {
        let mut outcome = Outcome::from_done(done, &output.large);
        if let (Some(code), "ok") = (failed, outcome.state) {
            outcome = Outcome::error(code, "файл-результат не сохранён");
        }
        conclude(app, id, outcome, output).await;
    }
}

/// Связь оборвалась или агент молчит: повторять эти задачи сервер сам не будет.
pub async fn lose(app: &App, tasks: Unfinished) {
    for (id, output) in tasks {
        conclude(app, id, Outcome::state("lost"), output).await;
    }
}

async fn conclude(app: &App, id: u64, outcome: Outcome, output: Arc<Output>) {
    let last = json!({
        "t": "done",
        "state": outcome.state,
        "exit_code": outcome.exit_code,
        "error": outcome.error.as_ref().map(|(c, m)| json!({"code": c, "message": m})),
    });
    finish(app, id as i64, outcome, output).await;
    if let Some(terminal) = app.hub.forget(id) {
        terminal.end(last.to_string());
    }
}

/// Завершает задачу, которой у агента нет, и освобождает место её файла.
pub fn close(
    app: &App,
    c: &Connection,
    id: i64,
    outcome: Outcome,
    at: i64,
) -> rusqlite::Result<()> {
    store(c, id, &outcome, &Output::default(), at)?;
    app.secrets.forget(id);
    if c.execute("DELETE FROM inputs WHERE task_id = ?", [id])? > 0 {
        storage::remove(&app.storage.input(id));
    }
    app.events.task(id, outcome.state);
    Ok(())
}

/// Завершает задачу, если она ещё ждёт файл. Если база не приняла и это, запись повторит
/// `save_again`: новых кусков у задачи может уже не быть.
async fn end_waiting(app: &Shared, id: i64, outcome: Outcome) {
    let (a, copy) = (app.clone(), outcome.clone());
    let ended = app
        .db
        .call(move |c| {
            let waits: bool = c.query_row(
                "SELECT EXISTS (SELECT 1 FROM tasks WHERE id = ? AND state = 'awaiting_input')",
                [id],
                |r| r.get(0),
            )?;
            if waits && !a.hub.has(id as u64) {
                close(&a, c, id, copy, now())?;
            }
            Ok(())
        })
        .await;
    if ended.is_err() {
        lock(&app.unsaved.0).push((id, outcome));
    }
}

pub async fn refuse_input(app: &Shared, id: i64, code: &str, message: &str) {
    end_waiting(app, id, Outcome::error(code, message)).await;
}

pub async fn expire_input(app: &Shared, id: i64) {
    let outcome = Outcome::refused("expired", "no_input", "файл так и не загрузили");
    end_waiting(app, id, outcome).await;
}

/// Итоги, которые база не приняла: без них задача навсегда осталась бы выполняющейся.
#[derive(Default)]
pub struct Unsaved(pub Mutex<Vec<(i64, Outcome)>>);

impl Unsaved {
    pub fn has(&self, id: i64) -> bool {
        lock(&self.0).iter().any(|(i, _)| *i == id)
    }
}

async fn finish(app: &App, id: i64, outcome: Outcome, output: Arc<Output>) {
    let state = outcome.state;
    let full = outcome.clone();
    let saved = app
        .db
        .call(move |c| store(c, id, &full, &output, now()))
        .await;
    if saved.is_err() {
        let mut short = outcome;
        // Большой вывод мог не поместиться на диск, а само состояние поместится.
        short.result = None;
        short.error = short.error.or_else(|| {
            Some((
                "output_lost".into(),
                "сервер не смог сохранить вывод".into(),
            ))
        });
        if !save_short(app, id, short.clone()).await {
            lock(&app.unsaved.0).push((id, short));
        }
    }
    app.events.task(id, state);
}

async fn save_short(app: &App, id: i64, outcome: Outcome) -> bool {
    app.db
        .call(move |c| store(c, id, &outcome, &Output::default(), now()))
        .await
        .is_ok()
}

pub async fn save_again(app: &Shared) {
    // До записи итог остаётся в списке: по нему видно, что отправлять задачу уже нельзя.
    let waiting = lock(&app.unsaved.0).clone();
    for (id, outcome) in waiting {
        let a = app.clone();
        let saved = app.db.call(move |c| close(&a, c, id, outcome, now())).await;
        if saved.is_ok() {
            log!("задача {id}: итог записан с повторной попытки");
            lock(&app.unsaved.0).retain(|(i, _)| *i != id);
        }
    }
}

fn store(
    c: &Connection,
    id: i64,
    outcome: &Outcome,
    output: &Output,
    at: i64,
) -> rusqlite::Result<()> {
    let (code, message) = outcome.error.clone().unzip();
    let more = outcome.result.as_ref().map_or(0, String::len)
        + message.as_ref().map_or(0, String::len)
        + output.stdout.data.len()
        + output.stderr.data.len();
    let found: Option<(i64, Option<i64>)> = c
        .query_row(
            &format!(
                "UPDATE tasks SET state = ?, finished_at = ?, exit_code = ?, result = ?,
                                  error_code = ?, error_message = ?, bytes = bytes + ?
                 WHERE id = ? AND state NOT IN {FINAL} RETURNING machine_id, token_id"
            ),
            params![
                outcome.state,
                at,
                outcome.exit_code,
                outcome.result,
                code,
                message,
                more as i64,
                id
            ],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((machine, token)) = found else {
        return Ok(());
    };
    provision::done(c, id, outcome.state)?;
    for (stream, buf) in [(1, &output.stdout), (2, &output.stderr)] {
        if !buf.data.is_empty() {
            c.execute(
                "INSERT INTO task_output (task_id, stream, data, truncated) VALUES (?, ?, ?, ?)",
                params![id, stream, buf.data, buf.truncated],
            )?;
        }
    }
    if let Some(token) = token {
        llm::spend(c, token, 0, more, at)?;
        llm::trim_history(c, token, at)?;
    }
    db::audit(
        c,
        at,
        Audit {
            actor: "server",
            action: "task.finish",
            machine: Some(machine),
            task: Some(id),
            detail: json!({"state": outcome.state, "exit_code": outcome.exit_code, "error": code}),
            ..Default::default()
        },
    )
}

/// При запуске: у агентов прежнего процесса итог уже не узнать. Очередь и запросы подтверждения
/// остаются, кроме задач со скрытыми аргументами: настоящих больше нет.
pub fn lose_all_unfinished(c: &Connection, at: i64) -> rusqlite::Result<()> {
    let ids: Vec<i64> = c
        .prepare(
            "SELECT id FROM tasks WHERE state IN ('sent','running')
             OR (state = 'queued' AND ttl_s = 0)
             OR (secret AND state IN ('awaiting_input','pending_approval','queued'))
             OR (state = 'awaiting_input' AND id IN
                 (SELECT task_id FROM inputs WHERE received = size))",
        )?
        .query_map([], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    for id in ids {
        store(c, id, &Outcome::state("lost"), &Output::default(), at)?;
    }
    Ok(())
}

pub fn purge(c: &Connection, at: i64) -> rusqlite::Result<()> {
    c.execute("DELETE FROM tasks WHERE finished_at < ?", [at - KEEP_S])?;
    c.execute(
        "DELETE FROM requests WHERE created_at <= ?",
        [at - REPEAT_S],
    )?;
    llm::forget_usage(c, at)?;
    llm::trim_all(c, at)
}

/// Чужая задача для токена не существует.
pub async fn own(app: &App, actor: &Actor, id: i64) -> Result<(), ApiError> {
    let Some(token) = actor.token else {
        return Ok(());
    };
    let own: bool = app
        .db
        .call(move |c| {
            c.query_row(
                "SELECT EXISTS (SELECT 1 FROM tasks WHERE id = ? AND token_id = ?)",
                [id, token],
                |r| r.get(0),
            )
        })
        .await?;
    own.then_some(()).ok_or_else(ApiError::not_found)
}

pub async fn show(
    State(app): State<Shared>,
    Extension(actor): Extension<Actor>,
    Path(id): IdPath,
) -> Result<Json, ApiError> {
    let id = parse_id(&id)?;
    own(&app, &actor, id).await?;
    // Сначала живое: если задачи здесь уже нет, её итог точно в базе.
    let live = app.hub.peek(id as u64);
    let found = app
        .db
        .call(move |c| load(c, id, actor.token.is_some()))
        .await?;
    let (mut task, stored) = found.ok_or_else(ApiError::not_found)?;
    let out = live.unwrap_or_else(|| Arc::new(stored));
    task["stdout"] = String::from_utf8_lossy(&out.stdout.data).into();
    task["stderr"] = String::from_utf8_lossy(&out.stderr.data).into();
    task["truncated"] = json!({"stdout": out.stdout.truncated, "stderr": out.stderr.truncated});
    Ok(Json(StatusCode::OK, task))
}

/// `llm`: пробуждение показать на спящей машине, соседа токену знать незачем.
fn load(c: &Connection, id: i64, llm: bool) -> rusqlite::Result<Option<(Value, Output)>> {
    let task = c
        .query_row(
            "SELECT iif(?2, coalesce(wakes, machine_id), machine_id), module, action, args, run_as,
                    state, created_at, exit_code, result, error_code, error_message, created_by, secret
             FROM tasks WHERE id = ?1",
            params![id, llm],
            |r| {
                let error = r.get::<_, Option<String>>(9)?.map(
                    |code| json!({"code": code, "message": r.get::<_, String>(10).unwrap_or_default()}),
                );
                Ok(json!({
                    "id": id,
                    "created_by": r.get::<_, String>(11)?,
                    "machine": r.get::<_, i64>(0)?,
                    "module": r.get::<_, String>(1)?,
                    "action": r.get::<_, String>(2)?,
                    "args": stored_json(&r.get::<_, String>(3)?),
                    "secret": r.get::<_, bool>(12)?,
                    "run_as": r.get::<_, String>(4)?,
                    "state": r.get::<_, String>(5)?,
                    "created_at": r.get::<_, i64>(6)?,
                    "exit_code": r.get::<_, Option<i32>>(7)?,
                    "result": r.get::<_, Option<String>>(8)?.map(|t| stored_json(&t)),
                    "error": error,
                }))
            },
        )
        .optional()?;
    let Some(mut task) = task else {
        return Ok(None);
    };
    task["artifacts"] = artifacts::of_task(c, id)?.into();
    let mut out = Output::default();
    let mut rows =
        c.prepare("SELECT stream, data, truncated FROM task_output WHERE task_id = ?")?;
    let mut rows = rows.query([id])?;
    while let Some(r) = rows.next()? {
        let buf = Buf {
            data: r.get(1)?,
            truncated: r.get(2)?,
        };
        match r.get::<_, i64>(0)? {
            1 => out.stdout = buf,
            _ => out.stderr = buf,
        }
    }
    Ok(Some((task, out)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Filter {
    machine: Option<i64>,
    state: Option<String>,
    before: Option<i64>,
    limit: Option<i64>,
}

/// Список без вывода и результата. Слишком длинные `args` заменяются на `null`:
/// целиком они есть в `GET /tasks/{id}`.
pub async fn list(
    State(app): State<Shared>,
    Extension(actor): Extension<Actor>,
    filter: Result<Query<Filter>, QueryRejection>,
) -> Result<Json, ApiError> {
    let Query(f) =
        filter.map_err(|_| ApiError::bad_request("параметры: machine, state, before, limit"))?;
    let tasks = app
        .db
        .call(move |c| {
            c.prepare(
                "SELECT id, iif(?5 IS NULL, machine_id, coalesce(wakes, machine_id)) AS seen,
                        module, action, iif(length(args) <= 4096, args, 'null'),
                        run_as, state, created_at, exit_code, error_code, error_message, created_by,
                        secret
                 FROM tasks
                 WHERE id < ?1 AND (?2 IS NULL OR seen = ?2) AND (?3 IS NULL OR state = ?3)
                   AND (?5 IS NULL OR token_id = ?5)
                 ORDER BY id DESC LIMIT ?4",
            )?
            .query_map(
                params![
                    f.before.unwrap_or(i64::MAX),
                    f.machine,
                    f.state,
                    f.limit.unwrap_or(50).clamp(1, 100),
                    actor.token
                ],
                |r| {
                    let error = r.get::<_, Option<String>>(9)?.map(
                        |code| json!({"code": code, "message": r.get::<_, String>(10).unwrap_or_default()}),
                    );
                    Ok(json!({
                        "id": r.get::<_, i64>(0)?,
                        "machine": r.get::<_, i64>(1)?,
                        "module": r.get::<_, String>(2)?,
                        "action": r.get::<_, String>(3)?,
                        "args": stored_json(&r.get::<_, String>(4)?),
                        "secret": r.get::<_, bool>(12)?,
                        "run_as": r.get::<_, String>(5)?,
                        "state": r.get::<_, String>(6)?,
                        "created_at": r.get::<_, i64>(7)?,
                        "created_by": r.get::<_, String>(11)?,
                        "exit_code": r.get::<_, Option<i32>>(8)?,
                        "error": error,
                    }))
                },
            )?
            .collect::<rusqlite::Result<Vec<_>>>()
        })
        .await?;
    Ok(Json(StatusCode::OK, json!({"tasks": tasks})))
}

pub async fn exists(app: &App, id: i64) -> Result<bool, ApiError> {
    Ok(app
        .db
        .call(move |c| {
            c.query_row(
                "SELECT EXISTS (SELECT 1 FROM tasks WHERE id = ?)",
                [id],
                |r| r.get(0),
            )
        })
        .await?)
}

pub async fn cancel(
    State(app): State<Shared>,
    Extension(actor): Extension<Actor>,
    Path(id): IdPath,
) -> Result<Json, ApiError> {
    let id = parse_id(&id)?;
    own(&app, &actor, id).await?;
    let a = app.clone();
    let answer = app
        .db
        .call(move |c| queue::cancel(&a, c, id, &actor, now()))
        .await?;
    let (status, state) = answer.ok_or_else(ApiError::not_found)?;
    if status == StatusCode::SERVICE_UNAVAILABLE {
        return Err(ApiError::new(
            status,
            "busy",
            "машина не принимает сообщения, повторите",
        ));
    }
    Ok(Json(status, json!({"id": id, "state": state})))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn body(v: Value) -> Result<Spec, ApiError> {
        match check(serde_json::from_value(v).unwrap())? {
            What::Action(spec) => Ok(spec),
            What::Script { .. } => panic!("это сценарий"),
        }
    }

    #[test]
    fn request_checks() {
        let ok = body(json!({"module": "exec", "action": "run"})).unwrap();
        assert_eq!((ok.timeout_ms, ok.run_as), (None, RunAsWire::User));
        for bad in [
            json!({"module": "exec"}),
            json!({"module": "../x", "action": "run"}),
            json!({"module": "core", "action": "module_install"}),
            json!({"module": "assistant", "action": "connect"}),
            json!({"module": "core", "action": "wol", "args": {"mac": "x"}}),
            json!({"module": "exec", "action": "run", "timeout_ms": 0}),
            json!({"module": "exec", "action": "run", "timeout_ms": 86_400_001}),
            json!({"module": "exec", "action": "run", "ttl_s": -1}),
            json!({"module": "exec", "action": "run", "ttl_s": MAX_TTL_S + 1}),
            json!({"module": "exec", "action": "run", "script_id": 1}),
            json!({"module": "exec", "action": "run", "args": {"x": "y".repeat(MAX_ARGS)}}),
        ] {
            assert!(
                body(bad.clone()).is_err(),
                "{}",
                &bad.to_string()[..40.min(bad.to_string().len())]
            );
        }
    }

    #[test]
    fn request_against_manifest() {
        let spec = |v: Value| body(v).unwrap();
        let kind = |file_input, interactive| {
            Some(modules::Kind {
                file_input,
                interactive,
                live: None,
                dangerous: true,
            })
        };
        let timeout = |v: Value, k| resolve(&spec(v), k, false).ok().map(|r| r.timeout_ms);
        let run = json!({"module": "x", "action": "y"});
        let null = json!({"module": "x", "action": "y", "timeout_ms": null});
        let file = json!({"module": "x", "action": "y", "input": {"size": 1}});
        let shell = json!({"module": "exec", "action": "shell"});
        assert_eq!(timeout(run.clone(), None), Some(Some(60_000)));
        assert_eq!(timeout(run.clone(), kind(false, false)), Some(Some(60_000)));
        assert_eq!(timeout(run.clone(), kind(true, false)), None, "нужен файл");
        assert_eq!(timeout(run, kind(false, true)), Some(None));
        assert_eq!(timeout(null.clone(), None), None);
        assert_eq!(timeout(null, kind(false, true)), Some(None));
        assert_eq!(
            timeout(file.clone(), kind(true, false)),
            Some(Some(3_600_000))
        );
        assert_eq!(timeout(file.clone(), kind(false, false)), None);
        assert_eq!(timeout(file.clone(), None), None);
        assert_eq!(timeout(shell.clone(), None), Some(None));
        let screen = json!({"module": "x", "action": "y"});
        let live = |live: &str| {
            let mut k = kind(false, true);
            if let Some(k) = &mut k {
                k.live = Some(live.into());
            }
            resolve(&spec(screen.clone()), k, false)
                .ok()
                .map(|r| r.live)
        };
        assert_eq!(live("screen"), Some(Some(View::Screen)));
        assert_eq!(live("later"), None);
        let known = json!({"module": "screen", "action": "view"});
        let known = resolve(&spec(known), None, false).ok().map(|r| r.live);
        assert_eq!(known, Some(Some(View::Screen)));
        assert!(resolve(&spec(file), kind(true, false), true).is_err());
        assert!(resolve(&spec(shell), None, true).is_err());
    }

    #[test]
    fn biggest_task_fits_one_frame() {
        let msg = homectl_proto::Control::Task(homectl_proto::msg::TaskMsg {
            id: (1 << 52) - 1,
            module: "m".repeat(32),
            action: "\"".repeat(64),
            args: json!({"x": "y".repeat(MAX_ARGS - 8)}),
            timeout_ms: Some(MAX_TIMEOUT_MS),
            run_as: RunAsWire::System,
        });
        assert!(msg.to_json().unwrap().len() < homectl_proto::frame::MAX_PLAINTEXT);
    }

    #[test]
    fn large_result() {
        let done = || Done {
            id: 1,
            status: Status::Ok,
            exit_code: Some(0),
            result: json!(1),
            error: None,
        };
        let of = |data: &[u8], truncated| {
            let buf = Buf {
                data: data.to_vec(),
                truncated,
            };
            Outcome::from_done(done(), &buf)
        };
        assert_eq!(of(b"[1,2]", false).result.as_deref(), Some("[1,2]"));
        assert_eq!(of(b"", false).result.as_deref(), Some("1"));
        assert_eq!(of(b"[1,", false).state, "error");
        assert_eq!(of(b"[1]", true).state, "error");
        let big = Done {
            result: json!("x".repeat(MAX_RESULT)),
            ..done()
        };
        assert_eq!(Outcome::from_done(big, &Buf::default()).state, "error");
    }

    #[test]
    fn final_state_is_final() {
        let c = db::memory();
        c.execute_batch(
            "INSERT INTO machines (id, name, public_key, created_at, last_seen, last_ip, hello)
             VALUES (1, 'pc', x'01', 0, 0, '', '{}');
             INSERT INTO tasks (id, machine_id, module, action, args, run_as, state, created_by, created_at)
             VALUES (1, 1, 'exec', 'run', '{}', 'user', 'running', 'panel', 0);",
        )
        .unwrap();
        lose_all_unfinished(&c, 5).unwrap();
        store(&c, 1, &Outcome::state("ok"), &Output::default(), 6).unwrap();
        let (task, _) = load(&c, 1, false).unwrap().unwrap();
        assert_eq!(task["state"], "lost");
        purge(&c, 5 + KEEP_S).unwrap();
        assert!(load(&c, 1, false).unwrap().is_some());
        purge(&c, 6 + KEEP_S).unwrap();
        assert!(load(&c, 1, false).unwrap().is_none());
    }
}
