//! Задачи: создание, отправка, итоги, просмотр и отмена.

use crate::{
    api::{detached, parse_id, stored_json, ApiError, IdPath, Json, Parsed},
    artifacts,
    auth::Actor,
    db::{self, Audit},
    hub::{Buf, Dispatch, Output, Unfinished},
    inputs::{self, Declared, Input},
    machines, modules,
    storage::{self, quota_left},
    terminal::{close_if_abandoned, Terminal},
    util::{clip, lock, log, now, valid_label},
    wol, App, Shared,
};
use axum::{
    extract::{rejection::QueryRejection, Path, Query, State},
    http::StatusCode,
    Extension,
};
use homectl_proto::{
    msg::{Done, RunAsWire, Status, TaskMsg},
    valid_module_name,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Deserializer};
use serde_json::{json, Map, Value};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

const DEFAULT_TIMEOUT_MS: u64 = 60_000;
const INPUT_TIMEOUT_MS: u64 = 3600 * 1000;
const MAX_TIMEOUT_MS: u64 = 24 * 3600 * 1000;
/// Вместе с остальными полями сообщение `task` должно поместиться в один кадр.
const MAX_ARGS: usize = 60 * 1024;
const MAX_RESULT: usize = 32 * 1024;
const KEEP_S: i64 = 30 * 24 * 3600;

/// Конечные состояния: из них задача уже не выходит. `denied` появится с режимами LLM.
const FINAL: &str = "('ok','error','cancelled','timeout','lost','expired','denied')";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewTask {
    machine: Option<i64>,
    group: Option<String>,
    module: Option<String>,
    action: Option<String>,
    #[serde(default)]
    args: Map<String, Value>,
    run_as: Option<RunAsWire>,
    #[serde(default, deserialize_with = "present")]
    timeout_ms: Option<Option<u64>>,
    #[serde(default)]
    ttl_s: u64,
    input: Option<Declared>,
    script_id: Option<Value>,
}

/// Отличает `"timeout_ms": null` от отсутствующего поля.
fn present<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Option<u64>>, D::Error> {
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

/// Что можно проверить без базы.
fn check(body: NewTask) -> Result<Spec, ApiError> {
    if body.script_id.is_some() {
        return Err(ApiError::not_supported("script_id"));
    }
    if body.ttl_s > 0 {
        return Err(ApiError::not_supported("ttl_s больше 0"));
    }
    let (Some(module), Some(action)) = (body.module, body.action) else {
        return Err(ApiError::bad_request("нужны module и action"));
    };
    if module == "core" {
        match action.as_str() {
            "wol" if !body.args.is_empty() => {
                return Err(ApiError::bad_request(
                    "core.wol: адрес подберёт сервер, args не нужны",
                ))
            }
            "wol" | "uninstall" | "reconfigure" => {}
            // Для установки и удаления модулей есть /machines/{id}/modules.
            _ => return Err(ApiError::not_supported("это действие core")),
        }
    } else if !valid_module_name(&module) {
        return Err(ApiError::bad_request("module: неверное имя"));
    }
    if !valid_label(&action) || action.len() > 64 {
        return Err(ApiError::bad_request("action: неверное имя"));
    }
    if matches!(body.timeout_ms, Some(Some(ms)) if !(1..=MAX_TIMEOUT_MS).contains(&ms)) {
        return Err(ApiError::bad_request("timeout_ms: от 1 до суток"));
    }
    let args = Value::Object(body.args);
    if args.to_string().len() > MAX_ARGS {
        return Err(ApiError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "too_large",
            "args больше 60 КиБ",
        ));
    }
    Ok(Spec {
        module,
        action,
        args,
        run_as: body.run_as.unwrap_or(RunAsWire::User),
        timeout_ms: body.timeout_ms,
        input: body.input,
    })
}

struct Resolved {
    interactive: bool,
    timeout_ms: Option<u64>,
}

/// Сверка запроса с манифестом модуля на машине. `None`: манифест неизвестен.
fn resolve(spec: &Spec, kind: Option<modules::Kind>, group: bool) -> Result<Resolved, ApiError> {
    let interactive = kind.as_ref().is_some_and(|k| k.interactive)
        || (spec.module == "exec" && spec.action == "shell");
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
    Ok(Resolved {
        interactive,
        timeout_ms,
    })
}

fn run_as_name(run_as: RunAsWire) -> &'static str {
    match run_as {
        RunAsWire::User => "user",
        RunAsWire::System => "system",
    }
}

pub async fn create(
    State(app): State<Shared>,
    Extension(actor): Extension<Actor>,
    Parsed(mut body): Parsed<NewTask>,
) -> Result<Json, ApiError> {
    let (machine, group) = (body.machine.take(), body.group.take());
    if machine.is_some() == group.is_some() {
        return Err(ApiError::bad_request(
            "нужно что-то одно: machine или group",
        ));
    }
    let spec = check(body)?;
    if let Some(input) = &spec.input {
        input.check(app.limits)?;
    }
    match machine {
        Some(machine) => launch_one(app, actor, spec, machine).await,
        None => {
            let made = detached(launch(app, actor, spec, Target::Group(group))).await?;
            let ids: Vec<i64> = made.iter().map(|(id, _)| *id).collect();
            Ok(Json(StatusCode::CREATED, json!({"tasks": ids})))
        }
    }
}

pub async fn launch_one(
    app: Shared,
    actor: Actor,
    spec: Spec,
    machine: i64,
) -> Result<Json, ApiError> {
    let made = detached(launch(app, actor, spec, Target::Machine(machine))).await?;
    let (id, state) = made.first().ok_or_else(ApiError::not_found)?;
    Ok(Json(StatusCode::CREATED, json!({"id": id, "state": state})))
}

enum Target {
    Machine(i64),
    Group(Option<String>),
}

struct Created {
    id: i64,
    machine: i64,
    args: Value,
    how: Resolved,
}

/// Записывает задачи и отправляет их. Вызывать через `detached`: если клиент отключится,
/// созданное всё равно должно быть отправлено.
async fn launch(
    app: Shared,
    actor: Actor,
    spec: Spec,
    target: Target,
) -> Result<Vec<(i64, &'static str)>, ApiError> {
    let online = app.hub.online();
    let (who, limits) = (actor.clone(), app.limits);
    let (spec, created) = app
        .db
        .call(move |c| {
            let created = record(c, &who, &spec, target, &online, limits)?;
            Ok((spec, created))
        })
        .await?;
    let mut out = Vec::new();
    for t in created? {
        app.events.task(t.id, "queued");
        let state = match &spec.input {
            Some(input) if input.size == 0 => inputs::complete(&app, &actor, t.id).await?,
            Some(_) => "awaiting_input",
            None => {
                let msg = TaskMsg {
                    id: t.id as u64,
                    module: spec.module.clone(),
                    action: spec.action.clone(),
                    args: t.args,
                    timeout_ms: t.how.timeout_ms,
                    run_as: spec.run_as,
                };
                let terminal = t
                    .how
                    .interactive
                    .then(|| Terminal::new(actor.session.clone()));
                send(&app, t.machine, msg, None, terminal).await
            }
        };
        out.push((t.id, state));
    }
    Ok(out)
}

/// Всё проверяется до первой вставки: внутренний `Err` транзакцию не отменяет.
fn record(
    c: &Connection,
    who: &Actor,
    spec: &Spec,
    target: Target,
    online: &std::collections::HashSet<i64>,
    limits: crate::storage::Limits,
) -> rusqlite::Result<Result<Vec<Created>, ApiError>> {
    let (group, machines) = match target {
        Target::Machine(id) if machines::active(c, id)? => (false, vec![id]),
        Target::Machine(_) => (false, vec![]),
        Target::Group(name) => (true, machines::in_group(c, &name.unwrap_or_default())?),
    };
    if machines.is_empty() {
        return Ok(Err(ApiError::not_found()));
    }
    let wake = spec.module == "core" && spec.action == "wol";
    let mut plan = Vec::new();
    for machine in machines {
        let kind = modules::action(c, machine, &spec.module, &spec.action)?;
        let how = match resolve(spec, kind, group) {
            Ok(how) => how,
            Err(e) => return Ok(Err(e)),
        };
        if !wake {
            plan.push((machine, spec.args.clone(), how, None));
            continue;
        }
        let conflict = |code, text| Ok(Err(ApiError::new(StatusCode::CONFLICT, code, text)));
        if online.contains(&machine) {
            if group {
                continue;
            }
            return conflict("already_online", "машина уже на связи");
        }
        match wol::plan(c, machine, online)? {
            Some(p) => plan.push((p.helper, p.args, how, Some(machine))),
            None if group => {}
            None => {
                return conflict(
                    "no_neighbour",
                    "будить некому: в той же сети никого на связи",
                )
            }
        }
    }
    if let Some(input) = &spec.input {
        if quota_left(c, "inputs", limits)? < input.size {
            return Ok(Err(ApiError::new(
                StatusCode::INSUFFICIENT_STORAGE,
                "quota",
                "место для входных файлов на сервере кончилось",
            )));
        }
    }

    let at = now();
    let run_as = run_as_name(spec.run_as);
    let state = if spec.input.is_some() {
        "awaiting_input"
    } else {
        "queued"
    };
    let mut out = Vec::new();
    for (machine, args, how, wakes) in plan {
        let text = args.to_string();
        c.execute(
            "INSERT INTO tasks (machine_id, module, action, args, run_as, timeout_ms,
                                state, created_by, created_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
            params![
                machine,
                spec.module,
                spec.action,
                text,
                run_as,
                how.timeout_ms.map(|t| t as i64),
                state,
                who.name,
                at
            ],
        )?;
        let id = c.last_insert_rowid();
        if let Some(input) = &spec.input {
            c.execute(
                "INSERT INTO inputs (task_id, size, sha256, touched_at) VALUES (?, ?, ?, ?)",
                params![id, input.size as i64, input.sha256, at],
            )?;
        }
        let audit = Audit {
            machine: Some(machine),
            task: Some(id),
            detail: json!({"module": spec.module, "action": spec.action, "run_as": run_as,
                           "args": db::audit_args(&text), "wakes": wakes}),
            ..who.audit("task.create")
        };
        db::audit(c, at, audit)?;
        out.push(Created {
            id,
            machine,
            args,
            how,
        });
    }
    Ok(Ok(out))
}

async fn send(
    app: &Shared,
    machine: i64,
    msg: TaskMsg,
    input: Option<Input>,
    terminal: Option<Arc<Terminal>>,
) -> &'static str {
    let id = msg.id as i64;
    match app.hub.dispatch(machine, msg, input, terminal.clone()) {
        Dispatch::Sent => {
            // `accepted` и даже `done` могли успеть раньше, поэтому только из `queued`.
            // Ошибка базы уже в логе: задача у агента, и её итог всё равно запишется.
            let _ = app
                .db
                .call(move |c| {
                    c.execute(
                        "UPDATE tasks SET state = 'sent' WHERE id = ? AND state = 'queued'",
                        [id],
                    )
                })
                .await;
            app.events.task(id, "sent");
            if let Some(terminal) = terminal {
                close_if_abandoned(app.clone(), id as u64, terminal);
            }
            "sent"
        }
        Dispatch::Offline => {
            expire(app, id).await;
            "expired"
        }
        Dispatch::Busy => {
            fail(app, id, "too_many_tasks", "у машины слишком много задач").await;
            "error"
        }
    }
}

/// Входной файл готов: задача уходит вместе с его размером и хешем.
pub async fn send_with_input(
    app: &Shared,
    id: i64,
    input: Input,
) -> Result<&'static str, ApiError> {
    let (machine, mut msg) = app
        .db
        .call(move |c| {
            c.query_row(
                "SELECT machine_id, module, action, args, run_as, timeout_ms FROM tasks WHERE id = ?",
                [id],
                |r| {
                    let run_as: String = r.get(4)?;
                    Ok((
                        r.get(0)?,
                        TaskMsg {
                            id: id as u64,
                            module: r.get(1)?,
                            action: r.get(2)?,
                            args: stored_json(&r.get::<_, String>(3)?),
                            run_as: if run_as == "system" {
                                RunAsWire::System
                            } else {
                                RunAsWire::User
                            },
                            timeout_ms: r.get::<_, Option<i64>>(5)?.map(|t| t as u64),
                        },
                    ))
                },
            )
        })
        .await?;
    if let Some(args) = msg.args.as_object_mut() {
        args.insert("size".into(), input.size.into());
        args.insert("sha256".into(), input.sha256.clone().into());
    }
    Ok(send(app, machine, msg, Some(input), None).await)
}

#[derive(Clone)]
struct Outcome {
    state: &'static str,
    exit_code: Option<i32>,
    result: Option<String>,
    error: Option<(String, String)>,
}

impl Outcome {
    fn state(state: &'static str) -> Self {
        Self {
            state,
            exit_code: None,
            result: None,
            error: None,
        }
    }

    fn error(code: &str, message: &str) -> Self {
        Self {
            error: Some((code.into(), message.into())),
            ..Self::state("error")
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

async fn fail(app: &App, id: i64, code: &str, message: &str) {
    finish(app, id, Outcome::error(code, message), Arc::default()).await;
}

/// Завершает задачу, которая ещё ждёт файл, и освобождает его место.
/// `false`: она уже не ждёт.
async fn end_waiting(app: &App, id: i64, outcome: Outcome) -> Result<bool, ApiError> {
    let state = outcome.state;
    let ended = app
        .db
        .call(move |c| {
            let waits: bool = c.query_row(
                "SELECT EXISTS (SELECT 1 FROM tasks WHERE id = ? AND state = 'awaiting_input')",
                [id],
                |r| r.get(0),
            )?;
            if waits {
                store(c, id, &outcome, &Output::default(), now())?;
                c.execute("DELETE FROM inputs WHERE task_id = ?", [id])?;
            }
            Ok(waits)
        })
        .await?;
    if ended {
        storage::remove(&app.storage.input(id));
        app.events.task(id, state);
    }
    Ok(ended)
}

pub async fn refuse_input(app: &App, id: i64, code: &str, message: &str) {
    let _ = end_waiting(app, id, Outcome::error(code, message)).await;
}

pub async fn expire_input(app: &App, id: i64) {
    let _ = end_waiting(app, id, Outcome::state("expired")).await;
}

async fn expire(app: &App, id: i64) {
    finish(app, id, Outcome::state("expired"), Arc::default()).await;
}

/// Итоги, которые база не приняла: без них задача навсегда осталась бы выполняющейся.
#[derive(Default)]
pub struct Unsaved(Mutex<Vec<(i64, Outcome)>>);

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

pub async fn save_again(app: &App) {
    let waiting = std::mem::take(&mut *lock(&app.unsaved.0));
    for (id, outcome) in waiting {
        if save_short(app, id, outcome.clone()).await {
            log!("задача {id}: итог записан с повторной попытки");
            app.events.task(id, outcome.state);
        } else {
            lock(&app.unsaved.0).push((id, outcome));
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
    let machine: Option<i64> = c
        .query_row(
            &format!(
                "UPDATE tasks SET state = ?, finished_at = ?, exit_code = ?, result = ?,
                                  error_code = ?, error_message = ?
                 WHERE id = ? AND state NOT IN {FINAL} RETURNING machine_id"
            ),
            params![
                outcome.state,
                at,
                outcome.exit_code,
                outcome.result,
                code,
                message,
                id
            ],
            |r| r.get(0),
        )
        .optional()?;
    let Some(machine) = machine else {
        return Ok(());
    };
    for (stream, buf) in [(1, &output.stdout), (2, &output.stderr)] {
        if !buf.data.is_empty() {
            c.execute(
                "INSERT INTO task_output (task_id, stream, data, truncated) VALUES (?, ?, ?, ?)",
                params![id, stream, buf.data, buf.truncated],
            )?;
        }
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

pub fn lose_all_unfinished(c: &Connection, at: i64) -> rusqlite::Result<()> {
    let ids: Vec<i64> = c
        .prepare(
            "SELECT id FROM tasks WHERE state IN ('queued','sent','running')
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
    Ok(())
}

pub async fn show(State(app): State<Shared>, Path(id): IdPath) -> Result<Json, ApiError> {
    let id = parse_id(&id)?;
    // Сначала живое: если задачи здесь уже нет, её итог точно в базе.
    let live = app.hub.peek(id as u64);
    let found = app.db.call(move |c| load(c, id)).await?;
    let (mut task, stored) = found.ok_or_else(ApiError::not_found)?;
    let out = live.unwrap_or_else(|| Arc::new(stored));
    task["stdout"] = String::from_utf8_lossy(&out.stdout.data).into();
    task["stderr"] = String::from_utf8_lossy(&out.stderr.data).into();
    task["truncated"] = json!({"stdout": out.stdout.truncated, "stderr": out.stderr.truncated});
    Ok(Json(StatusCode::OK, task))
}

fn load(c: &Connection, id: i64) -> rusqlite::Result<Option<(Value, Output)>> {
    let task = c
        .query_row(
            "SELECT machine_id, module, action, args, run_as, state, created_at, exit_code,
                    result, error_code, error_message
             FROM tasks WHERE id = ?",
            [id],
            |r| {
                let error = r.get::<_, Option<String>>(9)?.map(
                    |code| json!({"code": code, "message": r.get::<_, String>(10).unwrap_or_default()}),
                );
                Ok(json!({
                    "id": id,
                    "machine": r.get::<_, i64>(0)?,
                    "module": r.get::<_, String>(1)?,
                    "action": r.get::<_, String>(2)?,
                    "args": stored_json(&r.get::<_, String>(3)?),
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
    filter: Result<Query<Filter>, QueryRejection>,
) -> Result<Json, ApiError> {
    let Query(f) =
        filter.map_err(|_| ApiError::bad_request("параметры: machine, state, before, limit"))?;
    let tasks = app
        .db
        .call(move |c| {
            c.prepare(
                "SELECT id, machine_id, module, action, iif(length(args) <= 4096, args, 'null'),
                        run_as, state, created_at, exit_code, error_code, error_message
                 FROM tasks
                 WHERE id < ?1 AND (?2 IS NULL OR machine_id = ?2) AND (?3 IS NULL OR state = ?3)
                 ORDER BY id DESC LIMIT ?4",
            )?
            .query_map(
                params![
                    f.before.unwrap_or(i64::MAX),
                    f.machine,
                    f.state,
                    f.limit.unwrap_or(50).clamp(1, 100)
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
                        "run_as": r.get::<_, String>(5)?,
                        "state": r.get::<_, String>(6)?,
                        "created_at": r.get::<_, i64>(7)?,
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

async fn state_of(app: &App, id: i64) -> Result<Option<(i64, String)>, ApiError> {
    Ok(app
        .db
        .call(move |c| {
            c.query_row(
                "SELECT machine_id, state FROM tasks WHERE id = ?",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
        })
        .await?)
}

pub async fn exists(app: &App, id: i64) -> Result<bool, ApiError> {
    Ok(state_of(app, id).await?.is_some())
}

pub async fn cancel(
    State(app): State<Shared>,
    Extension(actor): Extension<Actor>,
    Path(id): IdPath,
) -> Result<Json, ApiError> {
    let id = parse_id(&id)?;
    detached(async move { cancel_now(&app, actor, id).await }).await
}

/// Отмена живой задачи только просит агента: итог придёт обычным `done`.
async fn cancel_now(app: &App, actor: Actor, id: i64) -> Result<Json, ApiError> {
    let answer = |status, state: &str| Ok(Json(status, json!({"id": id, "state": state})));
    // Задача между «файл принят» и «у машины» неуловима доли секунды: повторяем.
    for _ in 0..20 {
        let asked = app.hub.cancel(id as u64);
        let (machine, state) = state_of(app, id).await?.ok_or_else(ApiError::not_found)?;
        let who = actor.clone();
        let note = move |c: &Connection| {
            let audit = Audit {
                machine: Some(machine),
                task: Some(id),
                ..who.audit("task.cancel")
            };
            db::audit(c, now(), audit)
        };
        match (asked, state.as_str()) {
            (Some(true), _) => {
                app.db.call(move |c| note(c)).await?;
                return answer(StatusCode::ACCEPTED, &state);
            }
            (Some(false), _) => break,
            (None, "awaiting_input") => {
                if end_waiting(app, id, Outcome::state("cancelled")).await? {
                    app.db.call(move |c| note(c)).await?;
                    return answer(StatusCode::OK, "cancelled");
                }
            }
            (None, "queued") => tokio::time::sleep(Duration::from_millis(50)).await,
            _ => return answer(StatusCode::OK, &state),
        }
    }
    Err(ApiError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "busy",
        "машина не принимает сообщения, повторите",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn body(v: Value) -> Result<Spec, ApiError> {
        check(serde_json::from_value(v).unwrap())
    }

    #[test]
    fn request_checks() {
        let ok = body(json!({"module": "exec", "action": "run"})).unwrap();
        assert_eq!((ok.timeout_ms, ok.run_as), (None, RunAsWire::User));
        for bad in [
            json!({"module": "exec"}),
            json!({"module": "../x", "action": "run"}),
            json!({"module": "core", "action": "module_install"}),
            json!({"module": "core", "action": "wol", "args": {"mac": "x"}}),
            json!({"module": "exec", "action": "run", "timeout_ms": 0}),
            json!({"module": "exec", "action": "run", "timeout_ms": 86_400_001}),
            json!({"module": "exec", "action": "run", "ttl_s": 5}),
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
        assert!(resolve(&spec(file), kind(true, false), true).is_err());
        assert!(resolve(&spec(shell), None, true).is_err());
    }

    #[test]
    fn biggest_task_fits_one_frame() {
        let msg = homectl_proto::Control::Task(TaskMsg {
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
        let (task, _) = load(&c, 1).unwrap().unwrap();
        assert_eq!(task["state"], "lost");
        purge(&c, 5 + KEEP_S).unwrap();
        assert!(load(&c, 1).unwrap().is_some());
        purge(&c, 6 + KEEP_S).unwrap();
        assert!(load(&c, 1).unwrap().is_none());
    }
}
