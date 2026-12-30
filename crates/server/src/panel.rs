//! Файлы панели, вшитые в бинарник.

use crate::{api::ApiError, util::sha256};
use axum::{
    body::Bytes,
    extract::Path,
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
    Router,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use std::sync::LazyLock;

struct File {
    name: &'static str,
    kind: &'static str,
    bytes: &'static [u8],
    etag: String,
}

macro_rules! files {
    ($($(#[$cfg:meta])* $name:literal = $kind:literal),* $(,)?) => {
        static FILES: LazyLock<Vec<File>> = LazyLock::new(|| vec![$($(#[$cfg])* File {
            name: $name,
            kind: $kind,
            bytes: include_bytes!(concat!("../panel/", $name)),
            etag: etag(include_bytes!(concat!("../panel/", $name))),
        }),*]);
    };
}

files! {
    "index.html" = "text/html; charset=utf-8",
    "app.js" = "text/javascript; charset=utf-8",
    "theme.js" = "text/javascript; charset=utf-8",
    "screen.js" = "text/javascript; charset=utf-8",
    "style.css" = "text/css; charset=utf-8",
    "manifest.webmanifest" = "application/manifest+json",
    "icon.svg" = "image/svg+xml",
    #[cfg(feature = "xterm")]
    "vendor/xterm.js" = "text/javascript; charset=utf-8",
    #[cfg(feature = "xterm")]
    "vendor/xterm.css" = "text/css; charset=utf-8",
    #[cfg(feature = "xterm")]
    "vendor/addon-fit.js" = "text/javascript; charset=utf-8",
}

fn etag(bytes: &[u8]) -> String {
    format!("\"{}\"", URL_SAFE_NO_PAD.encode(&sha256(bytes)[..12]))
}

pub fn routes<S: Clone + Send + Sync + 'static>() -> Router<S> {
    Router::new()
        .route(
            "/",
            get(|h: HeaderMap| async move { file("index.html", &h) }),
        )
        .route(
            "/manifest.webmanifest",
            get(|h: HeaderMap| async move { file("manifest.webmanifest", &h) }),
        )
        .route(
            "/assets/{*name}",
            get(|Path(name): Path<String>, h: HeaderMap| async move { file(&name, &h) }),
        )
}

fn file(name: &str, headers: &HeaderMap) -> Response {
    let Some(f) = FILES.iter().find(|f| f.name == name) else {
        return ApiError::not_found().into_response();
    };
    let known = headers
        .get(header::IF_NONE_MATCH)
        .is_some_and(|v| v.as_bytes() == f.etag.as_bytes());
    let mut response = if known {
        StatusCode::NOT_MODIFIED.into_response()
    } else {
        Bytes::from_static(f.bytes).into_response()
    };
    let out = response.headers_mut();
    out.insert(header::CONTENT_TYPE, HeaderValue::from_static(f.kind));
    // Хранить можно, но каждый раз сверять: после обновления сервера панель сразу новая.
    out.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    if let Ok(tag) = HeaderValue::from_str(&f.etag) {
        out.insert(header::ETAG, tag);
    }
    response
}
