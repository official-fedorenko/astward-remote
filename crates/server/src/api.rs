//! HTTP API панели и LLM.

use crate::{
    artifacts, assistants,
    auth::{self, Actor},
    db::DbError,
    enroll, events, inputs, installer, llm, machines, modules, net, pair, panel, scripts, tasks,
    terminal, updates,
    util::{now, random_token, valid_label},
    Shared,
};
use axum::{
    extract::{
        rejection::QueryRejection, DefaultBodyLimit, FromRequest, Path, Query, Request, State,
    },
    handler::Handler,
    http::{header, HeaderValue, Method, StatusCode},
    middleware,
    response::{IntoResponse, Response},
    routing::{on, post, MethodFilter, MethodRouter},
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

/// Маршруты `/api/v1`. Обычный открыт только панели; токенам LLM доступны те, что добавлены
/// через `shared`.
#[derive(Default)]
struct Routes {
    panel: Router<Shared>,
    shared: Router<Shared>,
    all: Vec<Route>,
}

/// Метод, путь и доступность токену.
pub type Route = (Method, &'static str, bool);

impl Routes {
    fn panel<H, T>(self, method: Method, path: &'static str, handler: H) -> Self
    where
        H: Handler<T, Shared>,
        T: 'static,
    {
        self.panel_large(method, path, handler, MAX_BODY)
    }

    fn panel_large<H, T>(
        mut self,
        method: Method,
        path: &'static str,
        handler: H,
        max: usize,
    ) -> Self
    where
        H: Handler<T, Shared>,
        T: 'static,
    {
        self.panel = self.panel.route(path, route(&method, handler, max));
        self.all.push((method, path, false));
        self
    }

    fn shared<H, T>(mut self, method: Method, path: &'static str, handler: H, max: usize) -> Self
    where
        H: Handler<T, Shared>,
        T: 'static,
    {
        self.shared = self.shared.route(path, route(&method, handler, max));
        self.all.push((method, path, true));
        self
    }
}

fn route<H, T>(method: &Method, handler: H, max: usize) -> MethodRouter<Shared>
where
    H: Handler<T, Shared>,
    T: 'static,
{
    let filter = match *method {
        Method::GET => MethodFilter::GET,
        Method::PUT => MethodFilter::PUT,
        Method::PATCH => MethodFilter::PATCH,
        Method::DELETE => MethodFilter::DELETE,
        _ => MethodFilter::POST,
    };
    on(filter, handler).layer(DefaultBodyLimit::max(max))
}

fn routes() -> Routes {
    const GET: Method = Method::GET;
    const POST: Method = Method::POST;
    const PUT: Method = Method::PUT;
    const DELETE: Method = Method::DELETE;
    const UPLOAD: usize = modules::MAX_UPLOAD;
    Routes::default()
        .shared(GET, "/machines", machines::list, MAX_BODY)
        .shared(GET, "/modules", modules::list, MAX_BODY)
        .shared(GET, "/tasks", tasks::list, MAX_BODY)
        .shared(POST, "/tasks", tasks::create, MAX_BODY)
        .shared(GET, "/tasks/{id}", tasks::show, MAX_BODY)
        .shared(DELETE, "/tasks/{id}", tasks::cancel, MAX_BODY)
        .shared(GET, "/tasks/{id}/input", inputs::offset, MAX_BODY)
        .shared(PUT, "/tasks/{id}/input", inputs::upload, inputs::MAX_PART)
        .shared(
            GET,
            "/tasks/{id}/artifacts/{name}",
            artifacts::download,
            MAX_BODY,
        )
        .panel(POST, "/logout", auth::logout)
        .panel(POST, "/enroll", create_enroll)
        .panel(Method::PATCH, "/machines/{id}", machines::update)
        .panel(DELETE, "/machines/{id}", machines::revoke)
        .panel(POST, "/machines/{id}/update", updates::update)
        .panel(POST, "/machines/{id}/modules", modules::install)
        .panel(DELETE, "/machines/{id}/modules/{name}", modules::uninstall)
        .panel_large(POST, "/modules", modules::upload, UPLOAD)
        .panel(GET, "/agent-updates", updates::list)
        .panel_large(POST, "/agent-updates", updates::upload, UPLOAD)
        .panel(GET, "/agent-updates/{target}/download", updates::download)
        .panel(GET, "/installers", installer::list)
        .panel(POST, "/installers/download", installer::download)
        .panel(PUT, "/installers/pairing", installer::set_pairing)
        .panel(PUT, "/installers/link", installer::link::switch)
        .panel(DELETE, "/installers/{id}", installer::revoke)
        .panel(GET, "/pairings", pair::list)
        .panel(POST, "/pairings/{id}", pair::decide)
        .panel(GET, "/tasks/{id}/stream", terminal::stream)
        .panel(GET, "/tokens", llm::tokens)
        .panel(POST, "/tokens", llm::create_token)
        .panel(DELETE, "/tokens/{id}", llm::delete_token)
        .panel(POST, "/assistants", assistants::create)
        .panel(POST, "/assistants/{id}/repeat", assistants::repeat)
        .panel(POST, "/assistants/{id}/file", assistants::file)
        .panel(PUT, "/tokens/{id}/modes/{machine}", llm::set_mode)
        .panel(POST, "/llm/stop", llm::stop)
        .panel(GET, "/approvals", llm::approvals)
        .panel(POST, "/approvals/{id}", llm::decide)
        .panel(DELETE, "/approvals/rules/{id}", llm::delete_rule)
        .panel(
            DELETE,
            "/approvals/grants/{token}/{machine}",
            llm::delete_grant,
        )
        .panel(GET, "/scripts", scripts::list)
        .panel(POST, "/scripts", scripts::create)
        .panel(PUT, "/scripts/{id}", scripts::update)
        .panel(DELETE, "/scripts/{id}", scripts::delete)
        .panel(GET, "/events", events::stream)
        .panel(GET, "/audit", audit_log)
}

/// Все маршруты, закрытые входом.
pub fn route_list() -> Vec<Route> {
    routes().all
}

pub fn router(app: Shared) -> Router {
    let Routes { panel, shared, .. } = routes();
    let v1 = panel
        .route_layer(middleware::from_fn_with_state(
            app.clone(),
            auth::require_session,
        ))
        .merge(shared.route_layer(middleware::from_fn_with_state(
            app.clone(),
            auth::session_or_token,
        )))
        .route("/login", post(auth::login))
        .route("/assistants/claim", post(assistants::claim));
    Router::new()
        .nest("/api/v1", v1)
        .merge(panel::routes())
        .merge(installer::link::routes())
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

    pub fn parts(&self) -> (&'static str, &str) {
        (self.code, &self.message)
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
