//! HTTP API панели.

use crate::{
    artifacts,
    auth::{self, Actor},
    db::DbError,
    enroll, events, inputs, machines, modules, net, panel, tasks, terminal,
    util::{now, random_token, valid_label},
    Shared,
};
use axum::{
    extract::{
        rejection::QueryRejection, DefaultBodyLimit, FromRequest, Path, Query, Request, State,
    },
    http::{header, HeaderValue, StatusCode},
    middleware,
    response::{IntoResponse, Response},
    routing::{delete, get, patch, post},
    Extension, Router,
};
use serde::{de::DeserializeOwned, Deserialize};
use serde_json::{json, Value};
use std::{future::Future, time::Duration};

const MAX_BODY: usize = 128 * 1024;
const BODY_LIMIT: Duration = Duration::from_secs(30);
const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self' 'unsafe-inline'; \
    img-src 'self' blob:; connect-src 'self'; manifest-src 'self'; form-action 'none'; base-uri 'none'; \
    frame-ancestors 'none'";

pub fn router(app: Shared) -> Router {
    // Всё, что добавлено до route_layer, закрыто сессией.
    let v1 = Router::new()
        .route("/logout", post(auth::logout))
        .route("/enroll", post(create_enroll))
        .route("/machines", get(machines::list))
        .route(
            "/machines/{id}",
            patch(machines::update).delete(machines::revoke),
        )
        .route("/machines/{id}/modules", post(modules::install))
        .route("/machines/{id}/modules/{name}", delete(modules::uninstall))
        .route(
            "/modules",
            get(modules::list)
                .post(modules::upload)
                .layer(DefaultBodyLimit::max(modules::MAX_UPLOAD)),
        )
        .route("/tasks", get(tasks::list).post(tasks::create))
        .route("/tasks/{id}", get(tasks::show).delete(tasks::cancel))
        .route(
            "/tasks/{id}/input",
            get(inputs::offset)
                .put(inputs::upload)
                .layer(DefaultBodyLimit::max(inputs::MAX_PART)),
        )
        .route("/tasks/{id}/artifacts/{name}", get(artifacts::download))
        .route("/tasks/{id}/stream", get(terminal::stream))
        .route("/events", get(events::stream))
        .route("/audit", get(audit_log))
        .route_layer(middleware::from_fn_with_state(
            app.clone(),
            auth::require_session,
        ))
        .route("/login", post(auth::login));
    Router::new()
        .nest("/api/v1", v1)
        .merge(panel::routes())
        .fallback(|| async { ApiError::not_found() })
        .layer(DefaultBodyLimit::max(MAX_BODY))
        .layer(middleware::map_response(harden))
        .with_state(app)
}

async fn harden(mut response: Response) -> Response {
    let headers = response.headers_mut();
    for (name, value) in [
        (header::CONTENT_SECURITY_POLICY, CSP),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::REFERRER_POLICY, "no-referrer"),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
    headers
        .entry(header::CACHE_CONTROL)
        .or_insert(HeaderValue::from_static("no-store"));
    response
}

#[derive(Debug)]
pub struct ApiError {
    status: StatusCode,
    code: &'static str,
    message: String,
}

impl ApiError {
    pub fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
        }
    }

    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "bad_request", message)
    }

    /// Часть протокола, которая появится на следующих этапах.
    pub fn not_supported(what: &str) -> Self {
        Self::new(
            StatusCode::NOT_IMPLEMENTED,
            "not_supported",
            format!("{what}: ещё не поддерживается"),
        )
    }

    pub fn not_found() -> Self {
        Self::new(StatusCode::NOT_FOUND, "not_found", "не найдено")
    }

    pub fn unauthorized() -> Self {
        Self::new(StatusCode::UNAUTHORIZED, "unauthorized", "нужен вход")
    }

    pub fn bad_origin() -> Self {
        Self::new(StatusCode::FORBIDDEN, "bad_origin", "чужой Origin")
    }

    pub fn internal() -> Self {
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "внутренняя ошибка",
        )
    }
}

impl From<DbError> for ApiError {
    fn from(_: DbError) -> Self {
        Self::internal()
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        Json(
            self.status,
            json!({"error": {"code": self.code, "message": self.message}}),
        )
        .into_response()
    }
}

pub struct Json(pub StatusCode, pub Value);

impl IntoResponse for Json {
    fn into_response(self) -> Response {
        (
            self.0,
            [(header::CONTENT_TYPE, "application/json")],
            self.1.to_string(),
        )
            .into_response()
    }
}

/// Тело JSON с ошибками в общем формате API.
pub struct Parsed<T>(pub T);

impl<T: DeserializeOwned> FromRequest<Shared> for Parsed<T> {
    type Rejection = ApiError;

    async fn from_request(request: Request, state: &Shared) -> Result<Self, ApiError> {
        let read = axum::body::Bytes::from_request(request, state);
        let bytes = tokio::time::timeout(BODY_LIMIT, read)
            .await
            .map_err(|_| ApiError::bad_request("тело запроса идёт слишком долго"))?
            .map_err(|e| {
                if e.status() == StatusCode::PAYLOAD_TOO_LARGE {
                    ApiError::new(e.status(), "too_large", "слишком большой запрос")
                } else {
                    ApiError::bad_request("тело запроса не прочитано")
                }
            })?;
        serde_json::from_slice(&bytes)
            .map(Parsed)
            .map_err(|e| ApiError::bad_request(format!("JSON: {e}")))
    }
}

/// Доводит работу до конца, даже если клиент отключился: axum бросает обработчик на первом
/// же `await`, и начатое изменение осталось бы половинчатым.
pub async fn detached<T: Send + 'static>(
    work: impl Future<Output = Result<T, ApiError>> + Send + 'static,
) -> Result<T, ApiError> {
    tokio::spawn(work).await.map_err(|_| ApiError::internal())?
}

pub type IdPath = Path<String>;

pub fn parse_id(id: &str) -> Result<i64, ApiError> {
    id.parse().map_err(|_| ApiError::not_found())
}

/// JSON, который сервер сам записал в базу.
pub fn stored_json(text: &str) -> Value {
    serde_json::from_str(text).unwrap_or(Value::Null)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EnrollBody {
    name: String,
}

async fn create_enroll(
    State(app): State<Shared>,
    Extension(actor): Extension<Actor>,
    Parsed(body): Parsed<EnrollBody>,
) -> Result<Json, ApiError> {
    if !valid_label(&body.name) {
        return Err(ApiError::bad_request("name: 1-128 байт"));
    }
    let Some(url) = &app.node_url else {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "no_node_url",
            "сервер запущен без --public-node-url",
        ));
    };
    let token = random_token().map_err(|_| ApiError::internal())?;
    let connect = enroll::connect_string(url, &app.key.public, &token);
    let at = now();
    app.db
        .call(move |c| {
            enroll::add_token(
                c,
                &token,
                &body.name,
                at,
                enroll::TTL,
                actor.audit("enroll.create"),
            )
        })
        .await?;
    Ok(Json(
        StatusCode::CREATED,
        json!({"connect": connect, "expires_at": at + enroll::TTL.as_secs() as i64,
               "warning": net::is_loopback_url(url).then_some(
                   "адрес в строке локальный, она подойдёт только этому компьютеру")}),
    ))
}

#[derive(Deserialize)]
struct Page {
    before: Option<i64>,
    limit: Option<i64>,
}

async fn audit_log(
    State(app): State<Shared>,
    page: Result<Query<Page>, QueryRejection>,
) -> Result<Json, ApiError> {
    let Query(page) = page.map_err(|_| ApiError::bad_request("before и limit: целые числа"))?;
    let limit = page.limit.unwrap_or(100).clamp(1, 500);
    let before = page.before.unwrap_or(i64::MAX);
    let rows = app
        .db
        .call(move |c| {
            c.prepare(
                "SELECT id, at, actor, ip, action, machine_id, task_id, detail FROM audit
                 WHERE id < ? ORDER BY id DESC LIMIT ?",
            )?
            .query_map([before, limit], |r| {
                Ok(json!({
                    "id": r.get::<_, i64>(0)?,
                    "at": r.get::<_, i64>(1)?,
                    "actor": r.get::<_, String>(2)?,
                    "ip": r.get::<_, Option<String>>(3)?,
                    "action": r.get::<_, String>(4)?,
                    "machine": r.get::<_, Option<i64>>(5)?,
                    "task": r.get::<_, Option<i64>>(6)?,
                    "detail": stored_json(&r.get::<_, String>(7)?),
                }))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()
        })
        .await?;
    Ok(Json(StatusCode::OK, json!({"entries": rows})))
}
