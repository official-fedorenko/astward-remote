//! Задачи: создание, отправка, итоги, просмотр и отмена.

use crate::{
    api::{parse_id, stored_json, ApiError, IdPath, Json, Parsed},
    auth::Actor,
    db::{self, Audit},
    hub::{Buf, Dispatch, Output},
    machines,
    util::{clip, now, valid_label},
    App, Shared,
};
use axum::{
    extract::{Path, State},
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

const DEFAULT_TIMEOUT_MS: u64 = 60_000;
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
    input: Option<Value>,
    script_id: Option<Value>,
}

/// Отличает `"timeout_ms": null` от отсутствующего поля.
fn present<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Option<u64>>, D::Error> {
    Option::deserialize(d).map(Some)
}

struct Spec {
    module: String,
    action: String,
    args: Value,
    run_as: RunAsWire,
    timeout_ms: u64,
}

fn check(body: NewTask) -> Result<Spec, ApiError> {
    if body.script_id.is_some() {
        return Err(ApiError::not_supported("script_id"));
    }
    if body.input.is_some() {
        return Err(ApiError::not_supported("input"));
    }
    if body.ttl_s > 0 {
        return Err(ApiError::not_supported("ttl_s больше 0"));
    }
    let (Some(module), Some(action)) = (body.module, body.action) else {
        return Err(ApiError::bad_request("нужны module и action"));
    };
    if module == "core" {
        // Установка модулей и `uninstall` с подтверждением будут отдельными операциями панели.
        if action != "wol" {
            return Err(ApiError::not_supported("core, кроме wol"));
        }
    } else if !valid_module_name(&module) {
        return Err(ApiError::bad_request("module: неверное имя"));
    }
    if !valid_label(&action) || action.len() > 64 {
        return Err(ApiError::bad_request("action: неверное имя"));
    }
    if module == "exec" && action == "shell" {
        return Err(ApiError::not_supported("exec.shell"));
    }
    let timeout_ms = match body.timeout_ms {
        None => DEFAULT_TIMEOUT_MS,
        Some(Some(ms @ 1..=MAX_TIMEOUT_MS)) => ms,
        Some(Some(_)) => return Err(ApiError::bad_request("timeout_ms: от 1 до суток")),
        Some(None) => {
            return Err(ApiError::bad_request(
                "timeout_ms: null только у интерактивных действий",
            ))
        }
    };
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
    let single = machine.is_some();
    let spec = check(body)?;
    // Отдельная задача tokio: если клиент отключится, созданное всё равно будет отправлено.
    let work = tokio::spawn(async move { launch(&app, &actor, spec, machine, group).await });
    let made = work.await.map_err(|_| ApiError::internal())??;
    match made.first() {
        None => Err(ApiError::not_found()),
        Some((id, state)) if single => {
            Ok(Json(StatusCode::CREATED, json!({"id": id, "state": state})))
        }
        Some(_) => {
            let ids: Vec<i64> = made.iter().map(|(id, _)| *id).collect();
            Ok(Json(StatusCode::CREATED, json!({"tasks": ids})))
        }
    }
}

async fn launch(
    app: &App,
    actor: &Actor,
    spec: Spec,
    machine: Option<i64>,
    group: Option<String>,
) -> Result<Vec<(i64, &'static str)>, ApiError> {
    let (who, module, action) = (actor.clone(), spec.module.clone(), spec.action.clone());
    let (args, timeout_ms) = (spec.args.to_string(), spec.timeout_ms as i64);
    let run_as = run_as_name(spec.run_as);
    let created: Vec<(i64, i64)> = app
        .db
        .call(move |c| {
            let machines = match (machine, group) {
                (Some(id), _) if machines::active(c, id)? => vec![id],
                (None, Some(group)) => machines::in_group(c, &group)?,
                _ => vec![],
            };
            let at = now();
            let mut out = Vec::new();
            for machine in machines {
                c.execute(
                    "INSERT INTO tasks (machine_id, module, action, args, run_as, timeout_ms,
                                        state, created_by, created_at)
                     VALUES (?, ?, ?, ?, ?, ?, 'queued', ?, ?)",
                    params![machine, module, action, args, run_as, timeout_ms, who.name, at],
                )?;
                let id = c.last_insert_rowid();
                db::audit(
                    c,
                    at,
                    Audit {
                        machine: Some(machine),
                        task: Some(id),
                        detail: json!({"module": module, "action": action, "run_as": run_as,
                                       "args": db::audit_args(&args)}),
                        ..who.audit("task.create")
                    },
                )?;
                out.push((id, machine));
            }
            Ok(out)
        })
        .await?;

    let mut out = Vec::new();
    for (id, machine) in created {
        let sent = app.hub.dispatch(
            machine,
            TaskMsg {
                id: id as u64,
                module: spec.module.clone(),
                action: spec.action.clone(),
                args: spec.args.clone(),
                timeout_ms: Some(spec.timeout_ms),
                run_as: spec.run_as,
            },
        );
        let state = match sent {
            Dispatch::Sent => {
                // `accepted` и даже `done` могли успеть раньше, поэтому только из `queued`.
                app.db
                    .call(move |c| {
                        c.execute(
                            "UPDATE tasks SET state = 'sent' WHERE id = ? AND state = 'queued'",
                            [id],
                        )
                    })
                    .await?;
                "sent"
            }
            Dispatch::Offline => {
                finish(app, id, Outcome::state("expired"), Output::default()).await;
                "expired"
            }
            Dispatch::Busy => {
                let outcome = Outcome::error("too_many_tasks", "у машины слишком много задач");
                finish(app, id, outcome, Output::default()).await;
                "error"
            }
        };
        out.push((id, state));
    }
    Ok(out)
}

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
                return Self::error("bad_result", "результат больше 1 МиБ");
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
}

pub async fn done(app: &App, conn: u64, done: Done) {
    let id = done.id;
    if let Some(output) = app.hub.finishing(conn, id) {
        let outcome = Outcome::from_done(done, &output.large);
        finish(app, id as i64, outcome, output).await;
        app.hub.forget(id);
    }
}

/// Связь оборвалась: повторять эти задачи сервер сам не будет.
pub async fn lose(app: &App, tasks: Vec<(u64, Output)>) {
    for (id, output) in tasks {
        finish(app, id as i64, Outcome::state("lost"), output).await;
        app.hub.forget(id);
    }
}

async fn finish(app: &App, id: i64, outcome: Outcome, output: Output) {
    let _ = app
        .db
        .call(move |c| store(c, id, &outcome, &output, now()))
        .await;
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
        .prepare("SELECT id FROM tasks WHERE state IN ('queued','sent','running')")?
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
    let out = live.unwrap_or(stored);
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
                    "artifacts": [],
                }))
            },
        )
        .optional()?;
    let Some(task) = task else {
        return Ok(None);
    };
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

/// Отмена живой задачи только просит агента: итог придёт обычным `done`.
pub async fn cancel(
    State(app): State<Shared>,
    Extension(actor): Extension<Actor>,
    Path(id): IdPath,
) -> Result<Json, ApiError> {
    let id = parse_id(&id)?;
    let asked = app.hub.cancel(id as u64);
    if asked == Some(false) {
        return Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "busy",
            "машина не принимает сообщения, повторите",
        ));
    }
    let row: Option<(i64, String)> = app
        .db
        .call(move |c| {
            let row = c
                .query_row(
                    "SELECT machine_id, state FROM tasks WHERE id = ?",
                    [id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            if let (Some((machine, _)), Some(_)) = (&row, asked) {
                db::audit(
                    c,
                    now(),
                    Audit {
                        machine: Some(*machine),
                        task: Some(id),
                        ..actor.audit("task.cancel")
                    },
                )?;
            }
            Ok(row)
        })
        .await?;
    let (_, state) = row.ok_or_else(ApiError::not_found)?;
    let status = if asked.is_some() {
        StatusCode::ACCEPTED
    } else {
        StatusCode::OK
    };
    Ok(Json(status, json!({"id": id, "state": state})))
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
        assert_eq!((ok.timeout_ms, ok.run_as), (60_000, RunAsWire::User));
        for bad in [
            json!({"module": "exec"}),
            json!({"module": "../x", "action": "run"}),
            json!({"module": "core", "action": "uninstall"}),
            json!({"module": "exec", "action": "shell"}),
            json!({"module": "exec", "action": "run", "timeout_ms": null}),
            json!({"module": "exec", "action": "run", "timeout_ms": 0}),
            json!({"module": "exec", "action": "run", "timeout_ms": 86_400_001}),
            json!({"module": "exec", "action": "run", "ttl_s": 5}),
            json!({"module": "exec", "action": "run", "input": {"size": 1}}),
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
