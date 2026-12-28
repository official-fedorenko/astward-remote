//! Сервер homectl: панель и API на одном порту, агенты на другом.

mod agent_conn;
mod api;
mod auth;
mod db;
mod enroll;
mod hub;
mod init;
mod machines;
mod net;
mod tasks;
mod totp;
mod util;

use axum::serve::ListenerExt;
use base64::{engine::general_purpose::STANDARD, Engine};
use homectl_noise::Keypair;
use std::{
    error::Error,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};
use tokio::{net::TcpListener, sync::watch, task::JoinHandle};
use util::{log, now};

pub use enroll::{enroll, Enrolled};
pub use init::{init, Admin, KdfParams, MIN_PASSWORD};

pub type Res<T> = Result<T, Box<dyn Error + Send + Sync>>;

const HOUR: Duration = Duration::from_secs(3600);

/// Сроки вынесены сюда, чтобы тесты не ждали минутами.
#[derive(Clone, Copy)]
pub struct Timing {
    /// На Noise и `hello` вместе.
    pub handshake: Duration,
    /// Тишина, после которой агент считается пропавшим.
    pub dead_after: Duration,
    /// Задержка ответа на вход, когда общее число неудач выше порога.
    pub login_delay: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            handshake: Duration::from_secs(10),
            dead_after: Duration::from_secs(homectl_proto::DEAD_AFTER_S),
            login_delay: Duration::from_secs(2),
        }
    }
}

pub struct Config {
    pub data: PathBuf,
    pub panel: SocketAddr,
    pub agents: SocketAddr,
    /// Адрес для строк подключения, целиком с `/agent`. По умолчанию адрес порта агентов.
    pub public_node_url: Option<String>,
    /// С ним сравнивается `Origin`. По умолчанию адрес порта панели.
    pub public_panel_url: Option<String>,
    pub timing: Timing,
}

impl Config {
    pub fn new(data: impl Into<PathBuf>) -> Self {
        let local = |port| SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
        Self {
            data: data.into(),
            panel: local(7080),
            agents: local(7081),
            public_node_url: None,
            public_panel_url: None,
            timing: Timing::default(),
        }
    }
}

pub(crate) struct App {
    db: db::Db,
    key: Keypair,
    hub: hub::Hub,
    logins: auth::Logins,
    pending: net::PendingLimit,
    timing: Timing,
    node_url: Option<String>,
    origin: net::Origin,
}

pub(crate) type Shared = Arc<App>;

pub struct Running {
    pub panel_addr: SocketAddr,
    pub agents_addr: SocketAddr,
    /// base64, как в строке подключения.
    pub server_key: String,
    app: Shared,
    stop: watch::Sender<bool>,
    serving: Vec<JoinHandle<()>>,
}

pub async fn start(config: Config) -> Res<Running> {
    let key = init::load_key(&config.data)?;
    let conn = init::open_db(&config.data)?;
    let panel = bind(config.panel).await?;
    let agents = bind(config.agents).await?;
    let (panel_addr, agents_addr) = (panel.local_addr()?, agents.local_addr()?);

    let node_url = match config.public_node_url {
        Some(url) => {
            net::check_node_url(&url)?;
            Some(url)
        }
        None if agents_addr.ip().is_unspecified() => None,
        None => Some(format!("ws://{agents_addr}/agent")),
    };
    let panel_url = config
        .public_panel_url
        .unwrap_or_else(|| format!("http://{panel_addr}"));
    let origin = net::Origin::parse(&panel_url)?;
    if origin.secure_cookie && !origin.text.starts_with("https:") {
        log!("внимание: панель по http не на loopback, браузер не примет cookie");
    }

    let app = Arc::new(App {
        db: db::Db::spawn(conn)?,
        key,
        hub: hub::Hub::default(),
        logins: auth::Logins::default(),
        pending: net::PendingLimit::default(),
        timing: config.timing,
        node_url: node_url.clone(),
        origin,
    });
    app.db
        .call(move |c| {
            if let Some(url) = &node_url {
                enroll::remember_url(c, url)?;
            }
            // Процесс, который вёл эти задачи, уже не существует.
            tasks::lose_all_unfinished(c, now())
        })
        .await?;

    let (stop, stopped) = watch::channel(false);
    let serving = vec![
        serve(panel, api::router(app.clone()), stopped.clone()),
        serve(agents, agent_conn::router(app.clone()), stopped.clone()),
        tokio::spawn(housekeeping(app.clone(), stopped)),
    ];
    Ok(Running {
        panel_addr,
        agents_addr,
        server_key: STANDARD.encode(app.key.public),
        app,
        stop,
        serving,
    })
}

impl Running {
    /// Закрывает соединения; незавершённые задачи становятся `lost`.
    pub async fn stop(self) {
        let _ = self.stop.send(true);
        self.app.hub.close();
        let work = async {
            for handle in self.serving {
                let _ = handle.await;
            }
            while !self.app.hub.is_idle() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        if tokio::time::timeout(Duration::from_secs(5), work)
            .await
            .is_err()
        {
            log!("остановка: не все соединения закрылись вовремя");
        }
    }
}

async fn bind(addr: SocketAddr) -> Res<TcpListener> {
    Ok(TcpListener::bind(addr)
        .await
        .map_err(|e| format!("{addr}: {e}"))?)
}

fn serve(
    listener: TcpListener,
    router: axum::Router,
    stopped: watch::Receiver<bool>,
) -> JoinHandle<()> {
    let listener = listener.tap_io(|tcp| {
        let _ = tcp.set_nodelay(true);
    });
    let service = router.into_make_service_with_connect_info::<SocketAddr>();
    tokio::spawn(async move {
        let result = axum::serve(listener, service)
            .with_graceful_shutdown(wait_stop(stopped))
            .await;
        if let Err(e) = result {
            log!("листенер остановился: {e}");
        }
    })
}

async fn wait_stop(mut stopped: watch::Receiver<bool>) {
    let _ = stopped.wait_for(|s| *s).await;
}

async fn housekeeping(app: Shared, stopped: watch::Receiver<bool>) {
    let stop = wait_stop(stopped);
    tokio::pin!(stop);
    loop {
        let _ = app
            .db
            .call(|c| {
                let at = now();
                c.execute("DELETE FROM sessions WHERE expires_at <= ?", [at])?;
                // Использованные остаются: по ним отклоняется повторная выдача того же токена.
                c.execute(
                    "DELETE FROM enroll_tokens WHERE used_at IS NULL AND expires_at <= ?",
                    [at],
                )?;
                tasks::purge(c, at)
            })
            .await;
        tokio::select! {
            _ = &mut stop => return,
            _ = tokio::time::sleep(HOUR) => {}
        }
    }
}
