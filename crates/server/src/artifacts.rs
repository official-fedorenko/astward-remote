//! Файлы-результаты задач.

use crate::{
    api::{parse_id, ApiError},
    auth::Actor,
    storage::{self, quota_left},
    tasks,
    util::{log, now},
    App, Shared,
};
use axum::{
    body::{Body, Bytes},
    extract::{Path, State},
    http::{header, HeaderValue},
    response::Response,
    Extension,
};
use homectl_proto::frame::STREAM_RESULT;
use rusqlite::{params, Connection, OptionalExtension};
use serde::Deserialize;
use serde_json::{json, Value};
use std::path::Path as FilePath;
use tokio::{
    fs::File,
    io::{AsyncReadExt, AsyncWriteExt},
};

const MAX_PER_TASK: i64 = 256;

/// Код ошибки, с которым закончится задача.
pub type Fail = &'static str;
pub const BAD: Fail = "bad_artifact";
const QUOTA: Fail = "artifact_quota";

#[derive(Deserialize)]
struct Declared {
    stream: u8,
    name: String,
    size: u64,
}

pub struct Receiving {
    id: i64,
    left: u64,
    file: File,
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && name != "."
        && !name.contains("..")
        && !name
            .chars()
            .any(|c| c.is_control() || matches!(c, '/' | '\\'))
}

pub async fn begin(app: &App, task: u64, data: Value) -> Result<Receiving, Fail> {
    let d: Declared = serde_json::from_value(data).map_err(|_| BAD)?;
    if d.stream != STREAM_RESULT || !valid_name(&d.name) {
        return Err(BAD);
    }
    let limits = app.limits;
    let size = d.size;
    if size > limits.file {
        return Err(QUOTA);
    }
    let id = app
        .db
        .call(move |c| {
            let count: i64 = c.query_row(
                "SELECT count(*) FROM artifacts WHERE task_id = ?",
                [task as i64],
                |r| r.get(0),
            )?;
            let llm = c.query_row(
                "SELECT token_id IS NOT NULL FROM tasks WHERE id = ?",
                [task as i64],
                |r| r.get(0),
            )?;
            if count >= MAX_PER_TASK || quota_left(c, "artifacts", limits, llm)? < size {
                return Ok(Err(QUOTA));
            }
            let new = c.execute(
                "INSERT OR IGNORE INTO artifacts (task_id, name, size, complete, created_at)
                 VALUES (?, ?, ?, 0, ?)",
                params![task as i64, d.name, size as i64, now()],
            )? == 1;
            Ok(if new {
                Ok(c.last_insert_rowid())
            } else {
                Err(BAD)
            })
        })
        .await
        .map_err(|_| "internal")??;
    match File::create(app.storage.artifact(id)).await {
        Ok(file) => Ok(Receiving {
            id,
            left: size,
            file,
        }),
        Err(_) => {
            forget(app, id).await;
            Err("internal")
        }
    }
}

impl Receiving {
    /// Байты сверх объявленного размера отбрасываются.
    pub async fn write(&mut self, bytes: &[u8]) -> Result<(), Fail> {
        let n = (bytes.len() as u64).min(self.left) as usize;
        self.left -= n as u64;
        self.file
            .write_all(&bytes[..n])
            .await
            .map_err(|_| "internal")
    }

    pub async fn finish(mut self, app: &App) -> Result<(), Fail> {
        if self.left > 0 {
            self.abandon(app).await;
            return Err(BAD);
        }
        let id = self.id;
        let saved = self.file.flush().await.is_ok()
            && app
                .db
                .call(move |c| c.execute("UPDATE artifacts SET complete = 1 WHERE id = ?", [id]))
                .await
                .is_ok();
        if saved {
            return Ok(());
        }
        self.abandon(app).await;
        Err("internal")
    }

    pub async fn abandon(mut self, app: &App) {
        // Незавершённая запись держит файл, и Windows его не удалит.
        let _ = self.file.flush().await;
        drop(self.file.into_std().await);
        forget(app, self.id).await;
    }
}

async fn forget(app: &App, id: i64) {
    let _ = app
        .db
        .call(move |c| c.execute("DELETE FROM artifacts WHERE id = ?", [id]))
        .await;
    storage::remove(&app.storage.artifact(id));
}

pub fn of_task(c: &Connection, task: i64) -> rusqlite::Result<Vec<Value>> {
    c.prepare("SELECT name, size FROM artifacts WHERE task_id = ? AND complete = 1 ORDER BY id")?
        .query_map([task], |r| {
            Ok(json!({"name": r.get::<_, String>(0)?, "size": r.get::<_, i64>(1)?}))
        })?
        .collect()
}

pub async fn download(
    State(app): State<Shared>,
    Extension(actor): Extension<Actor>,
    Path((task, name)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    let task = parse_id(&task)?;
    tasks::own(&app, &actor, task).await?;
    let wanted = name.clone();
    let found: Option<(i64, i64)> = app
        .db
        .call(move |c| {
            c.query_row(
                "SELECT id, size FROM artifacts WHERE task_id = ? AND name = ? AND complete = 1",
                params![task, wanted],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
        })
        .await?;
    let (id, size) = found.ok_or_else(ApiError::not_found)?;
    file_response(&app.storage.artifact(id), size as u64, &name).await
}

pub async fn file_response(path: &FilePath, size: u64, name: &str) -> Result<Response, ApiError> {
    let file = File::open(path).await.map_err(|_| ApiError::not_found())?;
    attachment(file, Vec::new(), size, name)
}

/// Файл именно этого размера: к концу другого дописывать нельзя.
pub async fn open_exact(path: &FilePath, size: u64) -> Result<File, ApiError> {
    let file = File::open(path).await.map_err(|_| ApiError::internal())?;
    let found = file.metadata().await.map_err(|_| ApiError::internal())?;
    if found.len() != size {
        log!("{}: размер не тот, что в манифесте", path.display());
        return Err(ApiError::internal());
    }
    Ok(file)
}

/// Ответ вложением: `size` байт файла и за ними `tail`.
pub fn attachment(file: File, tail: Vec<u8>, size: u64, name: &str) -> Result<Response, ApiError> {
    let size = size + tail.len() as u64;
    let chunks = futures_util::stream::try_unfold((file, tail), |(mut file, tail)| async move {
        let mut buf = vec![0; 64 * 1024];
        let n = file.read(&mut buf).await?;
        if n == 0 {
            let end = (!tail.is_empty()).then(|| (Bytes::from(tail), (file, Vec::new())));
            return Ok::<_, std::io::Error>(end);
        }
        buf.truncate(n);
        Ok(Some((Bytes::from(buf), (file, tail))))
    });
    let kind = "application/octet-stream";
    headed(Body::from_stream(chunks), size, name, kind)
}

/// Ответ-вложение с готовым телом в `size` байт.
pub fn headed(body: Body, size: u64, name: &str, kind: &'static str) -> Result<Response, ApiError> {
    let mut response = Response::new(body);
    // nosniff и CSP добавляет общий слой API.
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(kind));
    headers.insert(header::CONTENT_LENGTH, HeaderValue::from(size));
    headers.insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_str(&disposition(name)).map_err(|_| ApiError::internal())?,
    );
    Ok(response)
}

fn disposition(name: &str) -> String {
    let mut out = String::from("attachment; filename=\"file\"; filename*=UTF-8''");
    for b in name.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_') {
            out.push(b as char);
        } else {
            out += &format!("%{b:02X}");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert!(valid_name("отчёт 1.zip"));
        let long = "x".repeat(256);
        for bad in ["", ".", "..", "a/b", "a\\b", "a..b", "a\nb", &long] {
            assert!(!valid_name(bad), "{bad:?}");
        }
        assert_eq!(
            disposition("a\"; я.html"),
            "attachment; filename=\"file\"; filename*=UTF-8''a%22%3B%20%D1%8F.html"
        );
    }
}
