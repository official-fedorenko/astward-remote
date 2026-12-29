//! `GET /events`: краткие уведомления панели. Подробности она дочитывает сама.

use crate::{
    api::ApiError,
    auth::{session_alive, Actor},
    Shared,
};
use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        State,
    },
    http::HeaderMap,
    response::Response,
    Extension,
};
use futures_util::{SinkExt, StreamExt};
use serde_json::json;
use std::time::Duration;
use tokio::{sync::broadcast, time::timeout};

/// Браузер сам отвечает на ping. Без ответа вкладка считается закрытой, а телефон уснувшим.
pub const SILENCE: Duration = Duration::from_secs(70);
pub const SEND_LIMIT: Duration = Duration::from_secs(30);

#[derive(Clone)]
enum Event {
    Text(String),
    /// Сессия закрыта: её вкладки больше ничего не получают.
    Logout(Vec<u8>),
    Stop,
}

pub struct Events(broadcast::Sender<Event>);

impl Default for Events {
    fn default() -> Self {
        Self(broadcast::channel(256).0)
    }
}

impl Events {
    fn send(&self, event: Event) {
        // Ошибка значит только, что панель никто не смотрит.
        let _ = self.0.send(event);
    }

    fn changed(&self, what: &str, id: i64) {
        self.send(Event::Text(json!({"t": what, "id": id}).to_string()));
    }

    pub fn machine(&self, id: i64) {
        self.changed("machine", id);
    }

    pub fn approval(&self, id: i64) {
        self.changed("approval", id);
    }

    pub fn token(&self, id: i64) {
        self.changed("token", id);
    }

    pub fn script(&self, id: i64) {
        self.changed("script", id);
    }

    pub fn pairing(&self) {
        self.send(Event::Text(json!({"t": "pairing"}).to_string()));
    }

    pub fn installer(&self) {
        self.send(Event::Text(json!({"t": "installer"}).to_string()));
    }

    pub fn module(&self, name: &str) {
        self.send(Event::Text(json!({"t": "module", "id": name}).to_string()));
    }

    pub fn task(&self, id: i64, state: &str) {
        let text = json!({"t": "task", "id": id, "state": state}).to_string();
        self.send(Event::Text(text));
    }

    pub fn logout(&self, session: &[u8]) {
        self.send(Event::Logout(session.to_vec()));
    }

    pub fn stop(&self) {
        self.send(Event::Stop);
    }
}

pub async fn stream(
    State(app): State<Shared>,
    Extension(actor): Extension<Actor>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Result<Response, ApiError> {
    if !app.origin.matches(&headers) {
        return Err(ApiError::bad_origin());
    }
    let events = app.events.0.subscribe();
    Ok(ws
        .max_message_size(1024)
        .on_upgrade(move |socket| run(app, socket, events, actor)))
}

async fn run(app: Shared, socket: WebSocket, mut events: broadcast::Receiver<Event>, actor: Actor) {
    let (mut sink, mut stream) = socket.split();
    let output = async {
        let mut ping = tokio::time::interval(app.timing.ping_every);
        loop {
            let message = tokio::select! {
                _ = ping.tick() => {
                    // Срок сессии мог выйти при открытой вкладке.
                    if !session_alive(&app, &actor.session).await {
                        break;
                    }
                    Message::Ping(Default::default())
                }
                event = events.recv() => match event {
                    Ok(Event::Text(text)) => Message::Text(text.into()),
                    Ok(Event::Logout(session)) if session != actor.session => continue,
                    // Отстал: после переподключения панель перечитает всё сама.
                    Ok(Event::Logout(_) | Event::Stop) | Err(_) => break,
                },
            };
            if !matches!(timeout(SEND_LIMIT, sink.send(message)).await, Ok(Ok(()))) {
                return;
            }
        }
        let _ = timeout(SEND_LIMIT, sink.close()).await;
    };
    let input = async {
        while let Ok(Some(Ok(message))) = timeout(SILENCE, stream.next()).await {
            if matches!(message, Message::Close(_)) {
                return;
            }
        }
    };
    tokio::select! {
        _ = output => {}
        _ = input => {}
    }
}
