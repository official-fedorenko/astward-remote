//! Входные файлы задач: загрузка частями, проверка, подача модулю с докачкой.

use crate::{
    api::{detached, parse_id, ApiError, IdPath, Json},
    auth::Actor,
    db::{self, Audit},
    flow::{feed, Down, DownTx, Feed, Window},
    queue,
    storage::{hash_prefix, valid_sha256, Limits},
    tasks,
    util::{lock, log, now},
    App, Shared,
};
use axum::{
    body::Bytes,
    extract::{rejection::BytesRejection, Path, State},
    http::{header, HeaderMap, StatusCode},
    Extension,
};
use homectl_proto::{
    frame::STREAM_STDIN,
    msg::{Eof, Event},
    Control,
};
use rusqlite::{params, OptionalExtension};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::HashSet,
    io::{self, Seek, SeekFrom, Write},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

pub const MAX_PART: usize = 4 * 1024 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Declared {
    pub size: u64,
    pub sha256: Option<String>,
}

impl Declared {
    pub fn check(&self, limits: Limits) -> Result<(), ApiError> {
        if self.size > limits.file {
            return Err(ApiError::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                "too_large",
                format!("файл больше {} МиБ", limits.file >> 20),
            ));
        }
        if self.sha256.as_deref().is_some_and(|s| !valid_sha256(s)) {
            return Err(ApiError::bad_request(
                "input.sha256: 64 знака в нижнем регистре",
            ));
        }
        Ok(())
    }
}

/// Задачи, куда прямо сейчас пишется кусок: второй такой же запрос испортил бы файл.
#[derive(Default)]
pub struct Uploads(Arc<Mutex<HashSet<i64>>>);

struct Writing(Arc<Mutex<HashSet<i64>>>, i64);

impl Uploads {
    fn enter(&self, task: i64) -> Option<Writing> {
        lock(&self.0)
            .insert(task)
            .then(|| Writing(self.0.clone(), task))
    }
}

impl Drop for Writing {
    fn drop(&mut self) {
        lock(&self.0).remove(&self.1);
    }
}

struct Progress {
    size: u64,
    sha256: Option<String>,
    received: u64,
    waiting: bool,
}

async fn progress(app: &App, task: i64) -> Result<Progress, ApiError> {
    let found = app
        .db
        .call(move |c| {
            c.query_row(
                "SELECT i.size, i.sha256, i.received, t.state = 'awaiting_input'
                 FROM inputs i JOIN tasks t ON t.id = i.task_id WHERE i.task_id = ?",
                [task],
                |r| {
                    Ok(Progress {
                        size: r.get::<_, i64>(0)? as u64,
                        sha256: r.get(1)?,
                        received: r.get::<_, i64>(2)? as u64,
                        waiting: r.get(3)?,
                    })
                },
            )
            .optional()
        })
        .await?;
    match found {
        Some(p) => Ok(p),
        // Файл законченной задачи уже удалён, а сама она ещё видна.
        None if tasks::exists(app, task).await? => Err(not_waiting()),
        None => Err(ApiError::not_found()),
    }
}

pub async fn offset(
    State(app): State<Shared>,
    Extension(actor): Extension<Actor>,
    Path(id): IdPath,
) -> Result<Json, ApiError> {
    let id = parse_id(&id)?;
    tasks::own(&app, &actor, id).await?;
    let p = progress(&app, id).await?;
    Ok(Json(
        StatusCode::OK,
        json!({"offset": p.received, "size": p.size}),
    ))
}

/// `bytes a-b/n`
fn content_range(headers: &HeaderMap) -> Option<(u64, u64, u64)> {
    let text = headers.get(header::CONTENT_RANGE)?.to_str().ok()?;
    let (range, total) = text.strip_prefix("bytes ")?.split_once('/')?;
    let (from, to) = range.split_once('-')?;
    let from: u64 = from.parse().ok()?;
    let to: u64 = to.parse().ok()?;
    let total: u64 = total.parse().ok()?;
    (from <= to && to < total).then_some((from, to, total))
}

fn not_waiting() -> ApiError {
    ApiError::new(
        StatusCode::CONFLICT,
        "not_awaiting_input",
        "задача больше не ждёт файл",
    )
}

pub async fn upload(
    State(app): State<Shared>,
    Extension(actor): Extension<Actor>,
    Path(id): IdPath,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Result<Json, ApiError> {
    let id = parse_id(&id)?;
    tasks::own(&app, &actor, id).await?;
    let part = body.map_err(|e| {
        if e.status() == StatusCode::PAYLOAD_TOO_LARGE {
            ApiError::new(e.status(), "too_large", "кусок больше 4 МиБ")
        } else {
            ApiError::bad_request("тело запроса не прочитано")
        }
    })?;
    let (from, _, total) = content_range(&headers)
        .filter(|(from, to, _)| part.len() as u64 == to - from + 1)
        .ok_or_else(|| ApiError::bad_request("Content-Range: bytes a-b/n по длине тела"))?;
    detached(async move { store_part(app, actor, id, part, from, total).await }).await
}

async fn store_part(
    app: Shared,
    actor: Actor,
    id: i64,
    part: Bytes,
    from: u64,
    total: u64,
) -> Result<Json, ApiError> {
    let Some(_writing) = app.uploads.enter(id) else {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "busy",
            "другой кусок ещё пишется",
        ));
    };
    let p = progress(&app, id).await?;
    if !p.waiting {
        return Err(not_waiting());
    }
    if total != p.size {
        return Err(ApiError::bad_request("размер не тот, что в input.size"));
    }
    if from != p.received {
        return Ok(Json(
            StatusCode::CONFLICT,
            json!({"offset": p.received,
                   "error": {"code": "bad_offset", "message": "продолжайте с offset"}}),
        ));
    }
    let received = from + part.len() as u64;
    let path = app.storage.input(id);
    let written = tokio::task::spawn_blocking(move || append(path, from, &part)).await;
    if !matches!(written, Ok(Ok(()))) {
        log!("задача {id}: входной файл не записан");
        return Err(ApiError::internal());
    }
    app.db
        .call(move |c| {
            c.execute(
                "UPDATE inputs SET received = ?, touched_at = ? WHERE task_id = ?",
                params![received as i64, now(), id],
            )
        })
        .await?;
    let state = if received == p.size {
        complete(&app, &actor, id).await?
    } else {
        "awaiting_input".into()
    };
    Ok(Json(
        StatusCode::OK,
        json!({"offset": received, "state": state}),
    ))
}

fn append(path: PathBuf, at: u64, part: &[u8]) -> io::Result<()> {
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)?;
    // Хвост мог остаться от куска, о котором база не узнала; короче файл быть не может.
    if file.metadata()?.len() < at {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    file.set_len(at)?;
    file.seek(SeekFrom::Start(at))?;
    file.write_all(part)?;
    file.sync_data()
}

/// Файл принят целиком: сверка и отправка задачи. После ошибки сервера задача заканчивается:
/// новых кусков не будет, и ждать ей больше нечего.
pub async fn complete(app: &Shared, actor: &Actor, id: i64) -> Result<String, ApiError> {
    let done = check_and_send(app, actor, id).await;
    if done.is_err() {
        tasks::refuse_input(app, id, "internal", "входной файл не принят").await;
    }
    done
}

async fn check_and_send(app: &Shared, actor: &Actor, id: i64) -> Result<String, ApiError> {
    let p = progress(app, id).await?;
    let size = p.size;
    let path = app.storage.input(id);
    let hashed = tokio::task::spawn_blocking(move || {
        if size == 0 {
            std::fs::File::create(&path)?;
        }
        hash_prefix(&path, size)
    });
    let Ok(Ok(sha256)) = hashed.await else {
        tasks::refuse_input(app, id, "internal", "входной файл не прочитан").await;
        return Ok("error".into());
    };
    if p.sha256.is_some_and(|want| want != sha256) {
        tasks::refuse_input(
            app,
            id,
            "bad_sha256",
            "SHA-256 файла не совпал с заявленным",
        )
        .await;
        return Ok("error".into());
    }
    let (who, a) = (actor.clone(), app.clone());
    app.db
        .call(move |c| {
            c.execute(
                "UPDATE inputs SET sha256 = ? WHERE task_id = ?",
                params![sha256, id],
            )?;
            let at = now();
            let state = queue::input_ready(&a, c, id, at)?;
            if state.is_some() {
                let audit = Audit {
                    task: Some(id),
                    detail: json!({"size": size, "sha256": sha256}),
                    ..who.audit("task.input")
                };
                db::audit(c, at, audit)?;
            }
            Ok(state)
        })
        .await?
        .ok_or_else(not_waiting)
}

/// Готовый входной файл отправленной задачи.
pub struct Input {
    pub path: PathBuf,
    pub size: u64,
    pub sha256: String,
}

#[derive(Deserialize)]
struct Resume {
    offset: u64,
    #[serde(default)]
    sha256_prefix: String,
}

/// Ответ на событие `resume`: сверяет начатое на машине и подаёт остальное.
pub async fn resume(input: Input, id: u64, data: Value, window: Arc<Window>, down: DownTx) {
    let Input { path, size, .. } = input;
    let from = match serde_json::from_value::<Resume>(data) {
        Ok(r) if r.offset == 0 => Some(0),
        Ok(r) if r.offset <= size => {
            let path = path.clone();
            let ours = tokio::task::spawn_blocking(move || hash_prefix(&path, r.offset)).await;
            matches!(ours, Ok(Ok(h)) if h.eq_ignore_ascii_case(&r.sha256_prefix))
                .then_some(r.offset)
        }
        _ => None,
    };
    if from.is_none() {
        let reset = Control::Event(Event {
            id,
            name: "resume_reset".into(),
            data: json!({}),
        });
        if down.send(Down::Control(reset)).await.is_err() {
            return;
        }
    }
    let job = Feed {
        path: &path,
        id,
        stream: STREAM_STDIN,
        from: from.unwrap_or(0),
        size,
        // Сколько ждать медленный модуль, решает таймаут задачи.
        idle: Duration::from_secs(24 * 3600),
    };
    if let Err(e) = feed(job, &window, &down).await {
        if e.kind() == io::ErrorKind::BrokenPipe {
            return;
        }
        log!("задача {id}: входной файл не читается: {e}");
    }
    // Неполный файл модуль отвергнет сам: ему известен размер.
    let eof = Control::Eof(Eof {
        id,
        stream: STREAM_STDIN,
    });
    let _ = down.send(Down::Control(eof)).await;
}

/// Брошенные загрузки: сутки без новых кусков.
pub async fn expire_stale(app: &Shared, at: i64) {
    let border = at - app.limits.keep_s;
    let stale = app
        .db
        .call(move |c| {
            c.prepare(
                "SELECT id FROM tasks JOIN inputs ON task_id = id
                 WHERE state = 'awaiting_input' AND touched_at < ?",
            )?
            .query_map([border], |r| r.get(0))?
            .collect::<rusqlite::Result<Vec<i64>>>()
        })
        .await;
    for id in stale.unwrap_or_default() {
        tasks::expire_input(app, id).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_ranges() {
        let of = |v: &str| {
            let mut h = HeaderMap::new();
            h.insert(header::CONTENT_RANGE, v.parse().unwrap());
            content_range(&h)
        };
        assert_eq!(of("bytes 0-9/10"), Some((0, 9, 10)));
        for bad in [
            "bytes 0-10/10",
            "bytes 5-4/10",
            "bytes */10",
            "bytes -1-4/10",
            "0-9/10",
            "bytes 0-9/*",
        ] {
            assert_eq!(of(bad), None, "{bad}");
        }
    }
}
