//! Открытая ссылка: установщик «без кода» скачивается без входа. У ссылки одно приглашение,
//! его создаёт включение, а не скачивание.

use super::{add_invite, android, revoke_in, Program, NO_URL};
use crate::{
    api::{detached, ApiError, Json, Parsed},
    auth::Actor,
    db::{self, Audit},
    util::{now, random_token, sha256},
    App, Res, Shared,
};
use axum::{
    body::Body,
    extract::State,
    http::{header, HeaderName, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
    Extension, Router,
};
use futures_util::StreamExt;
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

const SETTING: &str = "installer_link";
const NAME: &str = "Ссылка";
/// Вместо системы у приглашения: файл по ссылке бывает для любой.
const ANY: &str = "any";
/// Новых машин за `WINDOW_S`.
const LIMIT: i64 = 10;
const WINDOW_S: i64 = 3600;
/// Каждое скачивание держит открытый файл и соединение, а просить их может кто угодно.
const MAX_DOWNLOADS: usize = 32;

struct System {
    key: &'static str,
    name: &'static str,
    path: &'static str,
    target: &'static str,
}

/// Новая система это строка здесь и параметр `--public-link-…` в `main.rs`.
const SYSTEMS: [System; 3] = [
    System {
        key: "windows",
        name: "Windows",
        path: "/get",
        target: "x86_64-pc-windows-gnu",
    },
    System {
        key: "linux",
        name: "Linux",
        path: "/get/linux",
        target: "x86_64-unknown-linux-musl",
    },
    System {
        key: ANDROID,
        name: "Android",
        path: "/get/android",
        target: android::TARGET,
    },
];

const ANDROID: &str = "android";
/// Приложение «с кодом»: приглашения в нём нет, поэтому выключатель его не касается.
const ANDROID_CODE: &str = "/get/android/code";

/// Запись в `settings`. Токен лежит открыто: он и так в файле, который отдают всем.
/// Без `Debug`, чтобы не попал в журнал.
#[derive(Serialize, Deserialize)]
pub struct Link {
    on: bool,
    pub invite: i64,
    token: String,
}

pub fn load(c: &Connection) -> rusqlite::Result<Option<Link>> {
    let text: Option<String> = c
        .query_row(
            "SELECT value FROM settings WHERE name = ?",
            [SETTING],
            |r| r.get(0),
        )
        .optional()?;
    // Текст ошибки разбора не показываем: в нём может быть токен.
    Ok(text.and_then(|t| serde_json::from_str(&t).ok()))
}

fn save(c: &Connection, link: &Link) -> rusqlite::Result<()> {
    c.execute(
        "INSERT INTO settings (name, value) VALUES (?1, ?2)
         ON CONFLICT (name) DO UPDATE SET value = ?2",
        [SETTING, &json!(link).to_string()],
    )?;
    Ok(())
}

fn forget(c: &Connection) -> rusqlite::Result<()> {
    c.execute("DELETE FROM settings WHERE name = ?", [SETTING])?;
    Ok(())
}

/// `Some`: за последний час подключилось `LIMIT` машин, место освободится через столько секунд.
/// Отозванные машины из базы не удаляются и тоже считаются.
pub fn wait(c: &Connection, invite: i64, at: i64) -> rusqlite::Result<Option<u64>> {
    let first: Option<i64> = c
        .query_row(
            "SELECT created_at FROM machines WHERE invite_id = ?1 AND created_at > ?2
             ORDER BY created_at DESC LIMIT 1 OFFSET ?3",
            [invite, at - WINDOW_S, LIMIT - 1],
            |r| r.get(0),
        )
        .optional()?;
    Ok(first.map(|t| (t + WINDOW_S - at).clamp(1, WINDOW_S) as u64))
}

pub struct Links {
    panel: String,
    urls: BTreeMap<&'static str, String>,
    downloads: Arc<Semaphore>,
}

impl Links {
    /// `own`: адреса, которые задал владелец; у остальных систем адрес панели.
    pub fn new(panel: &str, mut own: HashMap<String, String>) -> Res<Self> {
        let mut urls = BTreeMap::new();
        for s in &SYSTEMS {
            let url = match own.remove(s.key) {
                Some(url) => check_url(url)?,
                None => format!("{panel}{}", s.path),
            };
            urls.insert(s.key, url);
        }
        if let Some(key) = own.keys().next() {
            return Err(format!("ссылка на установщик: незнакомая система {key}").into());
        }
        Ok(Self {
            panel: panel.into(),
            urls,
            downloads: Arc::new(Semaphore::new(MAX_DOWNLOADS)),
        })
    }
}

fn check_url(url: String) -> Res<String> {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"));
    let bad = |c: char| c.is_whitespace() || c.is_control();
    match rest {
        Some(r) if !r.is_empty() && !r.starts_with('/') && !r.contains(bad) => Ok(url),
        _ => Err(format!("ссылка на установщик {url}: ожидается http(s)://узел/путь").into()),
    }
}

/// Для панели, без токена.
pub fn shown(app: &App, link: Option<&Link>) -> Value {
    json!({
        "enabled": link.is_some_and(|l| l.on),
        "urls": app.links.urls,
        "android_code": format!("{}{ANDROID_CODE}", app.links.panel),
        "invite": link.map(|l| l.invite),
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Switch {
    enabled: bool,
    revoke: Option<bool>,
}

pub async fn switch(
    State(app): State<Shared>,
    Extension(actor): Extension<Actor>,
    Parsed(body): Parsed<Switch>,
) -> Result<Json, ApiError> {
    let revoke = match (body.enabled, body.revoke) {
        (true, None) => None,
        (false, Some(revoke)) => Some(revoke),
        _ => {
            return Err(ApiError::bad_request(
                "revoke: нужен при выключении и только при нём",
            ))
        }
    };
    if body.enabled && app.node_url.is_none() {
        return Err(ApiError::new(StatusCode::CONFLICT, "no_node_url", NO_URL));
    }
    let token = random_token().map_err(|_| ApiError::internal())?;
    detached(async move {
        let changed = app
            .db
            .call(move |c| match revoke {
                None => enable(c, &actor, token),
                Some(revoke) => disable(c, &actor, revoke),
            })
            .await?;
        if changed {
            app.events.installer();
        }
        Ok(Json(StatusCode::OK, json!({"ok": true})))
    })
    .await
}

fn enable(c: &Connection, actor: &Actor, token: String) -> rusqlite::Result<bool> {
    let link = match load(c)? {
        Some(link) if link.on => return Ok(false),
        Some(link) => Link { on: true, ..link },
        None => Link {
            on: true,
            invite: add_invite(c, &sha256(token.as_bytes()), NAME, ANY)?,
            token,
        },
    };
    save(c, &link)?;
    record(c, actor, true, link.invite)?;
    Ok(true)
}

fn disable(c: &Connection, actor: &Actor, revoke: bool) -> rusqlite::Result<bool> {
    let Some(link) = load(c)? else {
        return Ok(false);
    };
    let (was_on, invite) = (link.on, link.invite);
    if revoke {
        forget(c)?;
        revoke_in(c, actor, invite)?;
    } else if was_on {
        save(c, &Link { on: false, ..link })?;
    }
    if was_on {
        record(c, actor, false, invite)?;
    }
    Ok(was_on || revoke)
}

/// Приглашение `id` отозвали: если оно от ссылки, она выключается, а следующая получит новое.
pub fn revoked(c: &Connection, actor: &Actor, id: i64) -> rusqlite::Result<()> {
    let Some(link) = load(c)?.filter(|l| l.invite == id) else {
        return Ok(());
    };
    forget(c)?;
    if link.on {
        record(c, actor, false, id)?;
    }
    Ok(())
}

fn record(c: &Connection, actor: &Actor, enabled: bool, invite: i64) -> rusqlite::Result<()> {
    let audit = Audit {
        detail: json!({"enabled": enabled, "invite": invite}),
        ..actor.audit("installer.link")
    };
    db::audit(c, now(), audit)
}

/// Маршруты без входа.
pub fn routes() -> Router<Shared> {
    let route = |router: Router<Shared>, path: &str, system: &'static System, open: bool| {
        let handler = move |State(app): State<Shared>| async move {
            let mut response = match download(&app, system, open).await {
                Ok(response) => response,
                Err(e) => e.page(system),
            };
            response.headers_mut().insert(
                HeaderName::from_static("x-robots-tag"),
                HeaderValue::from_static("noindex"),
            );
            response
        };
        router.route(path, get(handler))
    };
    SYSTEMS.iter().fold(Router::new(), |router, s| {
        let router = route(router, s.path, s, true);
        if s.key != ANDROID {
            return router;
        }
        route(router, ANDROID_CODE, s, false)
    })
}

enum Refusal {
    Off,
    Busy,
    Failed(ApiError),
}

impl<E: Into<ApiError>> From<E> for Refusal {
    fn from(e: E) -> Self {
        Self::Failed(e.into())
    }
}

/// Ничего не записывает: адрес открыт всем, в том числе роботам.
/// `open`: с приглашением, пока ссылки включены.
async fn download(app: &App, system: &System, open: bool) -> Result<Response, Refusal> {
    let token = if open {
        let link = app.db.call(|c| load(c)).await?;
        link.filter(|l| l.on).map(|l| l.token)
    } else {
        None
    };
    // Приложение отдаётся и при выключенных ссылках: оно попросит подтвердить его кодом.
    if token.is_none() && system.key != ANDROID {
        return Err(Refusal::Off);
    }
    let place = app.links.downloads.clone().try_acquire_owned();
    let place = place.map_err(|_| Refusal::Busy)?;
    let program = Program::open(app, system.target).await?;
    let response = program.with_setup(app, token)?;
    Ok(hold(response, place))
}

/// Место занято, пока ответ не отдан или соединение не закрылось.
fn hold(response: Response, place: OwnedSemaphorePermit) -> Response {
    let (parts, body) = response.into_parts();
    let chunks = body.into_data_stream().map(move |chunk| {
        let _place = &place;
        chunk
    });
    Response::from_parts(parts, Body::from_stream(chunks))
}

impl Refusal {
    fn page(self, system: &System) -> Response {
        let (status, title, text) = match self {
            Self::Off => (
                StatusCode::NOT_FOUND,
                "Ссылка выключена".into(),
                "Попросите владельца включить её: в панели, раздел «Установщик».",
            ),
            Self::Busy => (
                StatusCode::SERVICE_UNAVAILABLE,
                "Сейчас скачивают слишком много".into(),
                "Подождите минуту и обновите страницу.",
            ),
            Self::Failed(e) => match e.parts().0 {
                "no_build" | "agent_too_old" => (
                    StatusCode::NOT_FOUND,
                    format!("Файла для {} пока нет", system.name),
                    "Владелец ещё не загрузил на сервер подходящую программу.",
                ),
                "no_node_url" => (
                    StatusCode::NOT_FOUND,
                    "Файла пока нет".into(),
                    "На сервере не указан адрес, по которому подключаются компьютеры.",
                ),
                _ => (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Не получилось".into(),
                    "На сервере ошибка. Попробуйте позже.",
                ),
            },
        };
        let html = PAGE.replace("{title}", &title).replace("{text}", text);
        let kind = (header::CONTENT_TYPE, "text/html; charset=utf-8");
        (status, [kind], html).into_response()
    }
}

/// Стили внутри: страницу могут отдать и с другого адреса, где файлов панели нет.
const PAGE: &str = include_str!("link.html");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hourly_limit() {
        let c = db::memory();
        let add = |key: u8, invite: i64, at: i64| {
            c.execute(
                "INSERT INTO machines (name, public_key, created_at, last_seen, last_ip, hello,
                 invite_id) VALUES ('pc', ?, ?, 0, '', '', ?)",
                rusqlite::params![[key; 32], at, invite],
            )
            .unwrap();
        };
        for i in 0..9 {
            add(i, 1, 1000 + i64::from(i));
            add(100 + i, 2, 1000);
        }
        assert_eq!(wait(&c, 1, 1010).unwrap(), None);
        add(9, 1, 1009);
        assert_eq!(wait(&c, 1, 1010).unwrap(), Some(3590));
        assert_eq!(wait(&c, 1, 4599).unwrap(), Some(1));
        assert_eq!(wait(&c, 1, 4600).unwrap(), None);
        assert_eq!(wait(&c, 2, 1010).unwrap(), None);
        // Часы сервера перевели назад.
        assert_eq!(wait(&c, 1, 10).unwrap(), Some(3600));
    }

    #[test]
    fn urls() {
        let own = |key: &str, url: &str| HashMap::from([(key.to_owned(), url.to_owned())]);
        let l = Links::new(
            "https://panel.example.com",
            own("windows", "https://example.com/pc"),
        )
        .unwrap();
        assert_eq!(l.urls["windows"], "https://example.com/pc");
        assert_eq!(l.urls["linux"], "https://panel.example.com/get/linux");
        for bad in ["example.com/pc", "javascript:x", "https://", "https://a b"] {
            assert!(Links::new("http://x", own("linux", bad)).is_err(), "{bad}");
        }
        assert_eq!(l.urls["android"], "https://panel.example.com/get/android");
        let l = Links::new("http://x", own("android", "https://example.com/android")).unwrap();
        assert_eq!(l.urls["android"], "https://example.com/android");
        assert!(Links::new("http://x", own("android", "javascript:x")).is_err());
        assert!(Links::new("http://x", own("beos", "https://example.com/x")).is_err());
    }
}
