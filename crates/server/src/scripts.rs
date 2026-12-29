//! Сценарии: сохранённые действия с готовыми параметрами.

use crate::{
    api::{parse_id, stored_json, ApiError, IdPath, Json, Parsed},
    auth::Actor,
    db::{self, Audit},
    llm::{canonical, Request},
    machines, modules, secret, tasks,
    util::{now, valid_label},
    Shared,
};
use axum::{
    extract::{Path, State},
    http::StatusCode,
    Extension,
};
use homectl_proto::msg::RunAsWire;
use rusqlite::{params, Connection, OptionalExtension};
use serde::Deserialize;
use serde_json::{json, Map, Value};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Script {
    pub name: String,
    pub module: String,
    pub action: String,
    #[serde(default)]
    pub args: Map<String, Value>,
    #[serde(default = "user")]
    pub run_as: RunAsWire,
    pub machines: Vec<i64>,
}

fn user() -> RunAsWire {
    RunAsWire::User
}

/// Сценарий с тех пор не изменили, и машина в нём осталась.
pub fn still_same(c: &Connection, id: i64, q: &Request) -> rusqlite::Result<bool> {
    c.query_row(
        "SELECT EXISTS (SELECT 1 FROM scripts WHERE id = ? AND module = ? AND action = ?
            AND args = ? AND run_as = ?
            AND EXISTS (SELECT 1 FROM json_each(machines) WHERE value = ?))",
        params![id, q.module, q.action, q.args, q.run_as, q.machine],
        |r| r.get(0),
    )
}

pub fn load(c: &Connection, id: i64) -> rusqlite::Result<Option<Script>> {
    c.query_row(
        "SELECT name, module, action, args, run_as, machines FROM scripts WHERE id = ?",
        [id],
        |r| {
            let run_as: String = r.get(4)?;
            Ok(Script {
                name: r.get(0)?,
                module: r.get(1)?,
                action: r.get(2)?,
                args: serde_json::from_str(&r.get::<_, String>(3)?).unwrap_or_default(),
                run_as: if run_as == "system" {
                    RunAsWire::System
                } else {
                    RunAsWire::User
                },
                machines: serde_json::from_str(&r.get::<_, String>(5)?).unwrap_or_default(),
            })
        },
    )
    .optional()
}

pub async fn list(State(app): State<Shared>) -> Result<Json, ApiError> {
    let scripts = app
        .db
        .call(|c| {
            c.prepare(
                "SELECT id, name, module, action, args, run_as, machines FROM scripts ORDER BY id",
            )?
            .query_map([], |r| {
                Ok(json!({
                    "id": r.get::<_, i64>(0)?,
                    "name": r.get::<_, String>(1)?,
                    "module": r.get::<_, String>(2)?,
                    "action": r.get::<_, String>(3)?,
                    "args": stored_json(&r.get::<_, String>(4)?),
                    "run_as": r.get::<_, String>(5)?,
                    "machines": stored_json(&r.get::<_, String>(6)?),
                }))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()
        })
        .await?;
    Ok(Json(StatusCode::OK, json!({"scripts": scripts})))
}

pub async fn create(
    State(app): State<Shared>,
    Extension(actor): Extension<Actor>,
    Parsed(body): Parsed<Script>,
) -> Result<Json, ApiError> {
    save(app, actor, None, body).await
}

pub async fn update(
    State(app): State<Shared>,
    Extension(actor): Extension<Actor>,
    Path(id): IdPath,
    Parsed(body): Parsed<Script>,
) -> Result<Json, ApiError> {
    let id = parse_id(&id)?;
    save(app, actor, Some(id), body).await
}

async fn save(app: Shared, actor: Actor, id: Option<i64>, s: Script) -> Result<Json, ApiError> {
    if !valid_label(&s.name) {
        return Err(ApiError::bad_request("name: 1-128 байт"));
    }
    if s.machines.len() > 1000 {
        return Err(ApiError::bad_request("machines: не больше 1000"));
    }
    if modules::always_live(&s.module, &s.action).is_some() {
        return Err(ApiError::bad_request(
            "терминал и экран не могут быть сценарием",
        ));
    }
    let args = Value::Object(s.args);
    tasks::check_action(&s.module, &s.action, &args)?;
    let created = id.is_none();
    let saved = app
        .db
        .call(move |c| {
            for m in &s.machines {
                if !machines::active(c, *m)? {
                    return Ok(Err(ApiError::bad_request("machines: такой машины нет")));
                }
            }
            // Без машин правило берётся по любому известному манифесту.
            let any = s.machines.is_empty().then_some(None);
            for machine in s.machines.iter().map(|m| Some(*m)).chain(any) {
                let rule = secret::rule(c, machine, &s.module, &s.action)?;
                if rule.hide(&args).is_some() {
                    return Ok(Err(secret::refused(
                        "такое действие нельзя сохранить сценарием",
                    )));
                }
            }
            let (args, machines) = (canonical(&args), json!(s.machines).to_string());
            let run_as = tasks::run_as_name(s.run_as);
            let id = match id {
                None => {
                    c.execute(
                        "INSERT INTO scripts (name, module, action, args, run_as, machines)
                         VALUES (?, ?, ?, ?, ?, ?)",
                        params![s.name, s.module, s.action, args, run_as, machines],
                    )?;
                    c.last_insert_rowid()
                }
                Some(id) => {
                    let n = c.execute(
                        "UPDATE scripts SET name = ?, module = ?, action = ?, args = ?, run_as = ?,
                                            machines = ? WHERE id = ?",
                        params![s.name, s.module, s.action, args, run_as, machines, id],
                    )?;
                    if n == 0 {
                        return Ok(Err(ApiError::not_found()));
                    }
                    id
                }
            };
            let audit = Audit {
                detail: json!({"script": id, "name": s.name, "module": s.module,
                               "action": s.action, "run_as": run_as,
                               "args": db::audit_args(&args, false), "machines": s.machines}),
                ..actor.audit(if created {
                    "script.create"
                } else {
                    "script.update"
                })
            };
            db::audit(c, now(), audit)?;
            Ok(Ok(id))
        })
        .await?;
    let id = saved?;
    app.events.script(id);
    let status = if created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok(Json(status, json!({"id": id})))
}

pub async fn delete(
    State(app): State<Shared>,
    Extension(actor): Extension<Actor>,
    Path(id): IdPath,
) -> Result<Json, ApiError> {
    let id = parse_id(&id)?;
    let found = app
        .db
        .call(move |c| {
            let found = c.execute("DELETE FROM scripts WHERE id = ?", [id])? == 1;
            if found {
                let audit = Audit {
                    detail: json!({"script": id}),
                    ..actor.audit("script.delete")
                };
                db::audit(c, now(), audit)?;
            }
            Ok(found)
        })
        .await?;
    if !found {
        return Err(ApiError::not_found());
    }
    app.events.script(id);
    Ok(Json(StatusCode::OK, json!({"ok": true})))
}
