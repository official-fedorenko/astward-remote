//! Приложение для Android: файл на диске сервера, настройки подключения вписываются при отдаче.

use crate::{api::ApiError, artifacts, util::log, App};
use axum::{body::Body, http::StatusCode, response::Response};
use homectl_proto::{apk, setup::Setup};

pub const TARGET: &str = "aarch64-linux-android";
const NAME: &str = "astward-remote.apk";
/// Телефон открывает файл установщиком приложений по этому виду.
const KIND: &str = "application/vnd.android.package-archive";
/// Файл читается в память целиком.
const MAX: u64 = 8 << 20;

/// Есть ли что отдавать.
pub async fn shown(app: &App) -> bool {
    match &app.android_apk {
        Some(path) => tokio::fs::metadata(path).await.is_ok_and(|m| m.is_file()),
        None => false,
    }
}

pub async fn open(app: &App) -> Result<Vec<u8>, ApiError> {
    let conflict = |code, text| ApiError::new(StatusCode::CONFLICT, code, text);
    if app.node_url.is_none() {
        return Err(conflict("no_node_url", super::NO_URL));
    }
    let missing = || {
        ApiError::new(
            StatusCode::NOT_FOUND,
            "no_build",
            "приложения для Android на сервере нет",
        )
    };
    let path = app.android_apk.as_ref().ok_or_else(missing)?;
    let size = tokio::fs::metadata(path)
        .await
        .map_err(|_| missing())?
        .len();
    if size > MAX {
        log!("{}: файл больше {} МБ", path.display(), MAX >> 20);
        return Err(ApiError::internal());
    }
    tokio::fs::read(path).await.map_err(|e| {
        log!("{}: {e}", path.display());
        ApiError::internal()
    })
}

pub fn stamped(apk: &[u8], setup: &Setup) -> Result<Response, ApiError> {
    let file = apk::stamp(apk, setup).ok_or_else(|| {
        log!("приложение для Android не разобрано: нужен APK с подписью v2 или v3");
        ApiError::internal()
    })?;
    let size = file.len() as u64;
    artifacts::headed(Body::from(file), size, NAME, KIND)
}
