//! Путь задачи до машины: права, очередь, отправка, отмена.
//!
//! Всё это выполняется в потоке базы, и отправка агенту тоже. Поэтому «Стоп», подтверждение,
//! удаление токена и отправка идут строго по одному: право не может исчезнуть между проверкой
//! и отправкой.
//!
//! Отметка `sent` фиксируется раньше, чем задача уходит агенту. Если сервер упадёт между ними,
//! задача станет `lost`, но не выполнится дважды.

use crate::{
    api::stored_json,
    auth::Actor,
    db::{self, Audit, DbError},
    hub::Dispatch,
    inputs::Input,
    llm::{self, Verdict},
    machines, provision,
    tasks::{self, Outcome},
    terminal::Terminal,
    util::{lock, log, now},
    App, Shared,
};
use axum::http::StatusCode;
use homectl_proto::msg::{RunAsWire, TaskMsg};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::json;
use std::sync::Arc;

/// Запрос подтверждения без ответа сгорает.
pub const APPROVAL_S: i64 = 600;
/// Задача без `ttl_s` отправляется сразу. Если этого не случилось, помешала ошибка.
const STALE_S: i64 = 5;

/// Задача с уже записанной отметкой `sent`: уйдёт агенту после фиксации транзакции.
pub struct Ready {
    id: i64,
    machine: i64,
    message: TaskMsg,
    input: Option<Input>,
    terminal: Option<Arc<Terminal>>,
    waits: bool,
    llm: bool,
}

/// Единственный способ отправить задачи: сначала `work` одной транзакцией, затем, если она
/// записалась, отправка того, что `work` положила в список. Всё без перерыва в потоке базы.
/// Вместе с ответом возвращает состояния отправленных задач.
pub async fn call<T: Send + 'static>(
    app: &Shared,
    work: impl FnOnce(&App, &Connection, i64, &mut Vec<Ready>) -> rusqlite::Result<T> + Send + 'static,
) -> Result<(T, Vec<(i64, String)>), DbError> {
    let a = app.clone();
    app.db
        .run(move |conn| {
            let at = now();
            let mut ready = Vec::new();
            let value = db::with_tx(conn, |c| work(&a, c, at, &mut ready))?;
            Ok((value, deliver(&a, conn, ready, at)))
        })
        .await
}

fn deliver(app: &App, conn: &mut Connection, ready: Vec<Ready>, at: i64) -> Vec<(i64, String)> {
    let mut states = Vec::new();
    let mut noted = Vec::new();
    // Не ушли: `None` вернётся в очередь.
    let mut back: Vec<(i64, Option<Outcome>)> = Vec::new();
    for r in ready {
        let Ready { id, machine, .. } = r;
        let sent = app
            .hub
            .dispatch(machine, r.message, r.input, r.terminal, r.llm);
        app.secrets.forget(id);
        let state = match sent {
            Dispatch::Sent => {
                app.events.task(id, "sent");
                if r.waits || r.llm {
                    noted.push((id, machine));
                }
                "sent"
            }
            _ if r.waits => {
                back.push((id, None));
                "queued"
            }
            no => {
                let end = refused(no);
                let state = end.state;
                back.push((id, Some(end)));
                state
            }
        };
        states.push((id, state.to_owned()));
    }
    if noted.is_empty() && back.is_empty() {
        return states;
    }
    let saved = db::with_tx(conn, |c| {
        for (id, end) in &back {
            match end {
                Some(end) => tasks::close(app, c, *id, end.clone(), at)?,
                None => {
                    c.execute("UPDATE tasks SET state = 'queued' WHERE id = ?", [id])?;
                }
            }
        }
        for (id, machine) in noted {
            let audit = Audit {
                actor: "server",
                action: "task.send",
                machine: Some(machine),
                task: Some(id),
                ..Default::default()
            };
            db::audit(c, at, audit)?;
        }
        Ok(())
    });
    if let Err(e) = saved {
        log!("после отправки задач: ошибка базы: {e}");
        // В базе они отправлены, хотя агент их не видел: закроет повторная запись итога.
        let ends = back
            .into_iter()
            .map(|(id, end)| (id, end.unwrap_or_else(offline)));
        lock(&app.unsaved.0).extend(ends);
    }
    states
}

/// Почему задача без очереди не ушла.
fn refused(no: Dispatch) -> Outcome {
    match no {
        Dispatch::Busy => Outcome::error("too_many_tasks", "у машины слишком много задач"),
        _ => offline(),
    }
}

struct Row {
    machine: i64,
    /// Для пробуждения это спящая машина: права проверяются на неё, а не на соседа.
    target: i64,
    module: String,
    action: String,
    args: String,
    run_as: String,
    timeout_ms: Option<i64>,
    state: String,
    ttl_s: i64,
    expires_at: i64,
    token: Option<i64>,
    script: Option<i64>,
    approved: bool,
    input: Option<(i64, String)>,
    /// В `args` скрытый вид.
    secret: bool,
}

fn load(c: &Connection, id: i64) -> rusqlite::Result<Option<Row>> {
    c.query_row(
        "SELECT machine_id, coalesce(wakes, machine_id), module, action, args, run_as, timeout_ms,
                state, ttl_s, expires_at, token_id, script_id, approved, size,
                coalesce(sha256, ''), secret
         FROM tasks LEFT JOIN inputs ON task_id = id WHERE id = ?",
        [id],
        |r| {
            let size: Option<i64> = r.get(13)?;
            Ok(Row {
                machine: r.get(0)?,
                target: r.get(1)?,
                module: r.get(2)?,
                action: r.get(3)?,
                args: r.get(4)?,
                run_as: r.get(5)?,
                timeout_ms: r.get(6)?,
                state: r.get(7)?,
                ttl_s: r.get(8)?,
                expires_at: r.get(9)?,
                token: r.get(10)?,
                script: r.get(11)?,
                approved: r.get(12)?,
                input: size.map(|s| r.get(14).map(|sha| (s, sha))).transpose()?,
                secret: r.get(15)?,
            })
        },
    )
    .optional()
}

impl Row {
    fn verdict(&self, c: &Connection, at: i64) -> rusqlite::Result<Verdict> {
        let Some(token) = self.token else {
            return Ok(Verdict::Run);
        };
        let request = llm::Request {
            token,
            machine: self.target,
            module: &self.module,
            action: &self.action,
            args: &self.args,
            run_as: &self.run_as,
            sha256: self.input.as_ref().map_or("", |(_, sha)| sha),
            script: self.script,
            secret: self.secret,
        };
        llm::verdict(c, &request, at)
    }
}

fn denied(why: &str) -> Outcome {
    Outcome::refused("denied", "denied", why)
}

fn offline() -> Outcome {
    Outcome::refused("expired", "offline", "машина не вышла на связь вовремя")
}

/// Срок очереди идёт с этого момента. `approved`: владелец разрешил именно эту задачу.
fn enqueue(c: &Connection, id: i64, approved: bool, at: i64) -> rusqlite::Result<()> {
    c.execute(
        "UPDATE tasks SET state = 'queued', approved = max(approved, ?), expires_at = ? + ttl_s
         WHERE id = ?",
        params![approved, at, id],
    )?;
    Ok(())
}

fn ask(app: &App, c: &Connection, id: i64, at: i64) -> rusqlite::Result<()> {
    c.execute(
        "UPDATE tasks SET state = 'pending_approval', approval_until = ? WHERE id = ?",
        [at + APPROVAL_S, id],
    )?;
    app.events.approval(id);
    app.events.task(id, "pending_approval");
    Ok(())
}

/// Входной файл принят: теперь содержимое задачи известно целиком.
/// `None`: задача его уже не ждала.
pub fn input_ready(
    app: &App,
    c: &Connection,
    id: i64,
    at: i64,
    out: &mut Vec<Ready>,
) -> rusqlite::Result<Option<String>> {
    let Some(task) = load(c, id)?.filter(|t| t.state == "awaiting_input") else {
        return Ok(None);
    };
    match task.verdict(c, at)? {
        Verdict::Run => enqueue(c, id, false, at)?,
        Verdict::Ask => ask(app, c, id, at)?,
        Verdict::Deny(why) => tasks::close(app, c, id, denied(why), at)?,
    }
    send(app, c, id, None, at, out).map(Some)
}

/// Готовит задачу из очереди к отправке, если права целы и машина на связи. Возвращает
/// состояние; `sent` уточнит `call`.
pub fn send(
    app: &App,
    c: &Connection,
    id: i64,
    terminal: Option<Arc<Terminal>>,
    at: i64,
    out: &mut Vec<Ready>,
) -> rusqlite::Result<String> {
    let Some(task) = load(c, id)? else {
        return Ok("lost".into());
    };
    if task.state != "queued" {
        return Ok(task.state);
    }
    // База могла не принять `sent` или итог, тогда по ней задача всё ещё в очереди.
    if app.hub.has(id as u64) || app.unsaved.has(id) {
        return Ok("sent".into());
    }
    let end = |outcome: Outcome| {
        let state = outcome.state;
        tasks::close(app, c, id, outcome, at)?;
        Ok(state.to_owned())
    };
    if !machines::active(c, task.machine)? {
        return end(Outcome::state("cancelled"));
    }
    let args = if task.secret {
        match app.secrets.get(id) {
            Some(held) => held.args,
            // Обычно такие закрывает уже запуск сервера.
            None => return end(Outcome::state("lost")),
        }
    } else {
        stored_json(&task.args)
    };
    let waits = task.ttl_s > 0;
    if waits && at >= task.expires_at {
        return end(offline());
    }
    let llm = task.token.is_some();
    let same = || out.iter().filter(|r| r.machine == task.machine);
    let more = (same().count(), same().filter(|r| r.llm).count());
    let room = app.hub.room(task.machine, llm, more.0, more.1);
    if room == Dispatch::Offline {
        return if waits {
            Ok(task.state)
        } else {
            end(offline())
        };
    }
    match task.verdict(c, at)? {
        Verdict::Run => {}
        Verdict::Ask if task.approved => {}
        // Например, пока задача ждала машину, истёк `full`.
        Verdict::Ask => {
            ask(app, c, id, at)?;
            return Ok("pending_approval".into());
        }
        Verdict::Deny(why) => return end(denied(why)),
    }

    if room == Dispatch::Busy {
        return if waits {
            Ok(task.state)
        } else {
            end(refused(room))
        };
    }

    // Без отметки задача из очереди после перезапуска ушла бы второй раз. Задачу без очереди
    // отправляем и так: перезапуск её не повторит.
    if let Err(e) = c.execute("UPDATE tasks SET state = 'sent' WHERE id = ?", [id]) {
        log!("задача {id}: отметка об отправке не записана: {e}");
        if waits {
            return Ok(task.state);
        }
    }
    let mut args = args;
    let input = task.input.map(|(size, sha256)| Input {
        path: app.storage.input(id),
        size: size as u64,
        sha256,
    });
    if let (Some(args), Some(input)) = (args.as_object_mut(), &input) {
        args.insert("size".into(), input.size.into());
        args.insert("sha256".into(), input.sha256.clone().into());
    }
    let message = TaskMsg {
        id: id as u64,
        module: task.module,
        action: task.action,
        args,
        timeout_ms: task.timeout_ms.map(|t| t as u64),
        run_as: if task.run_as == "system" {
            RunAsWire::System
        } else {
            RunAsWire::User
        },
    };
    out.push(Ready {
        id,
        machine: task.machine,
        message,
        input,
        terminal,
        waits,
        llm,
    });
    Ok("sent".into())
}

fn ids(
    c: &Connection,
    filter: &str,
    values: impl rusqlite::Params,
) -> rusqlite::Result<Vec<(i64, String)>> {
    c.prepare(&format!(
        "SELECT id, state FROM tasks WHERE {filter} ORDER BY id"
    ))?
    .query_map(values, |r| Ok((r.get(0)?, r.get(1)?)))?
    .collect()
}

/// Машина вышла на связь.
pub fn pump(
    app: &App,
    c: &Connection,
    machine: i64,
    at: i64,
    out: &mut Vec<Ready>,
) -> rusqlite::Result<()> {
    let waiting = "state = 'queued' AND ttl_s > 0 AND machine_id = ?";
    for (id, _) in ids(c, waiting, [machine])? {
        send(app, c, id, None, at, out)?;
    }
    Ok(())
}

/// Сроки очереди и подтверждений. Заодно уходят задачи, которым не хватило места у машины,
/// и модули для новых машин.
pub fn tick(app: &App, c: &Connection, at: i64, out: &mut Vec<Ready>) -> rusqlite::Result<()> {
    let silent = "state = 'pending_approval' AND approval_until <= ?";
    for (id, _) in ids(c, silent, [at])? {
        let end = Outcome::refused("expired", "not_approved", "владелец не ответил вовремя");
        tasks::close(app, c, id, end, at)?;
        app.events.approval(id);
    }
    for (id, _) in ids(c, "state = 'queued' AND ttl_s > 0", [])? {
        send(app, c, id, None, at, out)?;
    }
    let stale = "state = 'queued' AND ttl_s = 0 AND expires_at < ?";
    for (id, _) in ids(c, stale, [at - STALE_S])? {
        if !app.hub.has(id as u64) && !app.unsaved.has(id) {
            let end = Outcome::error("internal", "задача не отправлена из-за ошибки сервера");
            tasks::close(app, c, id, end, at)?;
        }
    }
    provision::pump(app, c, at, out)
}

/// Запрос ещё ждёт решения.
pub fn pending(c: &Connection, id: i64, at: i64) -> rusqlite::Result<bool> {
    c.query_row(
        "SELECT EXISTS (SELECT 1 FROM tasks
                        WHERE id = ? AND state = 'pending_approval' AND approval_until > ?)",
        [id, at],
        |r| r.get(0),
    )
}

/// Решение владельца по запросу, который ещё ждёт.
pub fn decide(
    app: &App,
    c: &Connection,
    id: i64,
    allow: bool,
    at: i64,
    out: &mut Vec<Ready>,
) -> rusqlite::Result<()> {
    if allow {
        enqueue(c, id, true, at)?;
        send(app, c, id, None, at, out)?;
    } else {
        tasks::close(app, c, id, denied("владелец отклонил запрос"), at)?;
    }
    app.events.approval(id);
    Ok(())
}

/// Права токена изменились: ждать должно только то, о чём ещё надо спрашивать.
pub fn review(
    app: &App,
    c: &Connection,
    token: i64,
    at: i64,
    out: &mut Vec<Ready>,
) -> rusqlite::Result<()> {
    let waiting = "token_id = ? AND state IN ('awaiting_input','pending_approval','queued')";
    for (id, state) in ids(c, waiting, [token])? {
        let Some(task) = load(c, id)? else { continue };
        if app.hub.has(id as u64) {
            continue;
        }
        match task.verdict(c, at)? {
            Verdict::Deny(why) => tasks::close(app, c, id, denied(why), at)?,
            Verdict::Run if state == "pending_approval" => {
                enqueue(c, id, false, at)?;
                send(app, c, id, None, at, out)?;
            }
            _ => continue,
        }
        app.events.approval(id);
    }
    Ok(())
}

/// Отменяет незаконченные задачи токена, а без него всех токенов. Возвращает их число.
pub fn halt(app: &App, c: &Connection, token: Option<i64>, at: i64) -> rusqlite::Result<usize> {
    let open = format!(
        "token_id IS NOT NULL AND (?1 IS NULL OR token_id = ?1) AND state NOT IN {}",
        tasks::FINAL
    );
    let open = ids(c, &open, [token])?;
    for (id, state) in &open {
        match app.hub.cancel(*id as u64) {
            Some(true) => {}
            Some(false) => {
                // Отмена не поместилась в очередь: надёжно остаётся только разорвать связь.
                if let Some(task) = load(c, *id)? {
                    app.hub.kick(task.machine);
                }
            }
            None if matches!(state.as_str(), "sent" | "running") => {}
            None => tasks::close(app, c, *id, Outcome::state("cancelled"), at)?,
        }
    }
    Ok(open.len())
}

/// Отзыв машины: ждать её больше незачем.
pub fn machine_gone(app: &App, c: &Connection, machine: i64, at: i64) -> rusqlite::Result<()> {
    let waiting = "machine_id = ? AND state IN ('awaiting_input','pending_approval','queued')";
    for (id, _) in ids(c, waiting, [machine])? {
        if !app.hub.has(id as u64) {
            tasks::close(app, c, id, Outcome::state("cancelled"), at)?;
        }
    }
    Ok(())
}

/// Отмена одной задачи. Живую только просит отменить: итог придёт обычным `done`.
/// `None`: такой задачи нет.
pub fn cancel(
    app: &App,
    c: &Connection,
    id: i64,
    who: &Actor,
    at: i64,
) -> rusqlite::Result<Option<(StatusCode, String)>> {
    let Some(task) = load(c, id)? else {
        return Ok(None);
    };
    let again = app.hub.cancelled(id as u64);
    let (status, state) = match app.hub.cancel(id as u64) {
        // Повторами токен мог бы раздувать журнал без конца.
        Some(true) if again && who.token.is_some() => {
            return Ok(Some((StatusCode::ACCEPTED, task.state)))
        }
        Some(true) => (StatusCode::ACCEPTED, task.state),
        Some(false) => return Ok(Some((StatusCode::SERVICE_UNAVAILABLE, task.state))),
        None => match task.state.as_str() {
            "awaiting_input" | "pending_approval" | "queued" => {
                tasks::close(app, c, id, Outcome::state("cancelled"), at)?;
                if task.state == "pending_approval" {
                    app.events.approval(id);
                }
                (StatusCode::OK, "cancelled".into())
            }
            _ => return Ok(Some((StatusCode::OK, task.state))),
        },
    };
    db::audit(
        c,
        at,
        Audit {
            machine: Some(task.machine),
            task: Some(id),
            detail: json!({"state": state}),
            ..who.audit("task.cancel")
        },
    )?;
    Ok(Some((status, state)))
}
