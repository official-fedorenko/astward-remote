//! Сервер homectl: панель и API на одном порту, агенты на другом.

mod agent_conn;
mod api;
mod artifacts;
mod assistants;
mod auth;
mod db;
mod enroll;
mod events;
mod flow;
mod http;
mod hub;
mod init;
mod inputs;
mod installer;
mod llm;
mod machines;
mod modules;
mod net;
mod pair;
mod panel;
mod provision;
mod queue;
mod scripts;
mod secret;
mod storage;
mod tasks;
mod terminal;
mod totp;
mod updates;
mod util;
mod wol;

use base64::{engine::general_purpose::STANDARD, Engine};
use homectl_noise::Keypair;
use std::{
    collections::HashMap,
    error::Error,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{net::TcpListener, sync::watch, task::JoinHandle};
use util::{log, now};

pub use api::{route_list, Route};
pub use enroll::{enroll, Enrolled};
pub use init::{init, reset_admin, Admin, KdfParams, MIN_PASSWORD};
pub use storage::Limits;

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
    /// На чтение заголовков HTTP у панели. Столько же живёт простаивающее соединение, поэтому
    /// срок больше, чем у прокси (Caddy 120 с): иначе тот писал бы в уже закрытое.
    pub headers: Duration,
    /// Сколько сервер ждёт `done` после срока задачи или после отмены.
    pub task_grace: Duration,
    /// Сколько терминал живёт без открытой вкладки.
    pub terminal_grace: Duration,
    /// Ping панели; вместе с ним проверяется срок её сессии.
    pub ping_every: Duration,
    /// Сколько заявка на подключение ждёт владельца.
    pub pair: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            handshake: Duration::from_secs(10),
            dead_after: Duration::from_secs(homectl_proto::DEAD_AFTER_S),
            login_delay: Duration::from_secs(2),
            headers: Duration::from_secs(150),
            task_grace: Duration::from_secs(60),
            terminal_grace: Duration::from_secs(60),
            ping_every: Duration::from_secs(25),
            pair: Duration::from_secs(15 * 60),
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
    /// Адреса ссылок на установщик для показа владельцу: система (`windows`, `linux`, `android`)
    /// и URL. По умолчанию адрес панели и `/get`.
    pub public_links: HashMap<String, String>,
    /// Приложение для Android, которое раздаёт сервер.
    pub android_apk: Option<PathBuf>,
    pub timing: Timing,
    pub limits: Limits,
    /// Открытый ключ подписи модулей. По умолчанию вшитый при сборке.
    pub sign_key: Option<[u8; 32]>,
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
            public_links: HashMap::new(),
            android_apk: None,
            timing: Timing::default(),
            limits: Limits::default(),
            sign_key: homectl_manifest::embedded_key(),
        }
    }
}

pub(crate) struct App {
    db: db::Db,
    key: Keypair,
    hub: hub::Hub,
    logins: auth::Logins,
    claims: std::sync::Mutex<auth::Attempts>,
    pending: net::PendingLimit,
    pairings: pair::Pairings,
    timing: Timing,
    node_url: Option<String>,
    origin: net::Origin,
    links: installer::link::Links,
    android_apk: Option<PathBuf>,
    events: events::Events,
    storage: storage::Storage,
    limits: Limits,
    uploads: inputs::Uploads,
    sign_key: Option<[u8; 32]>,
    unsaved: tasks::Unsaved,
    rates: llm::Rates,
    secrets: secret::Secrets,
    /// Загрузка бинарника держит на чтение, уборка лишних на запись.
    packages: tokio::sync::RwLock<()>,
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
        key,
        hub: hub::Hub::new(config.timing.task_grace),
        logins: auth::Logins::new(auth::known_addresses(&conn, now())?),
        claims: Default::default(),
        pending: net::PendingLimit::default(),
        pairings: pair::Pairings::new(tokio::runtime::Handle::current()),
        timing: config.timing,
        node_url: node_url.clone(),
        links: installer::link::Links::new(&origin.text, config.public_links)?,
        android_apk: config.android_apk,
        origin,
        events: events::Events::default(),
        storage: storage::Storage::open(&config.data)?,
        limits: config.limits,
        uploads: inputs::Uploads::default(),
        sign_key: config.sign_key,
        unsaved: tasks::Unsaved::default(),
        rates: llm::Rates::default(),
        secrets: secret::Secrets::new()?,
        packages: tokio::sync::RwLock::default(),
        db: db::Db::spawn(conn)?,
    });
    let sign_key = config.sign_key;
    app.db
        .call(move |c| {
            if let Some(url) = &node_url {
                enroll::remember_url(c, url)?;
            }
            modules::recheck_signatures(c, sign_key)?;
            c.execute("DELETE FROM artifacts WHERE complete = 0", [])?;
            // Процесс, который вёл эти задачи, уже не существует.
            tasks::lose_all_unfinished(c, now())?;
            assistants::interrupted(c, now())
        })
        .await?;

    let (stop, stopped) = watch::channel(false);
    let serving = vec![
        http::serve(
            panel,
            api::router(app.clone()),
            config.timing.headers,
            stopped.clone(),
        ),
        http::serve(
            agents,
            agent_conn::router(app.clone()),
            config.timing.handshake,
            stopped.clone(),
        ),
        tokio::spawn(housekeeping(app.clone(), stopped.clone())),
        tokio::spawn(watchdog(app.clone(), stopped)),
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
    /// Для тестов: у скольких задач настоящие скрытые аргументы ещё в памяти.
    #[doc(hidden)]
    pub fn secrets_held(&self) -> usize {
        self.app.secrets.count()
    }

    /// Закрывает соединения; незавершённые задачи становятся `lost`.
    pub async fn stop(self) {
        let _ = self.stop.send(true);
        self.app.hub.close();
        self.app.pairings.close();
        self.app.events.stop();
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
                c.execute("DELETE FROM grants WHERE expires_at <= ?", [at])?;
                llm::end_full(c, Some(at))?;
                tasks::purge(c, at)
            })
            .await;
        inputs::expire_stale(&app, now()).await;
        storage::sweep(&app, now()).await;
        storage::sweep_packages(&app).await;
        tokio::select! {
            _ = &mut stop => return,
            _ = tokio::time::sleep(HOUR) => {}
        }
    }
}

/// Задачи, о которых агент молчит, итоги, которые не удалось записать, и сроки очереди.
async fn watchdog(app: Shared, stopped: watch::Receiver<bool>) {
    let every = (app.timing.task_grace / 10).clamp(Duration::from_millis(20), HOUR);
    let stop = wait_stop(stopped);
    tokio::pin!(stop);
    loop {
        tokio::select! {
            _ = &mut stop => return,
            _ = tokio::time::sleep(every) => {}
        }
        tasks::lose(&app, app.hub.overdue(Instant::now())).await;
        tasks::save_again(&app).await;
        if app.pairings.purge() {
            app.events.pairing();
        }
        let _ = queue::call(&app, queue::tick).await;
    }
}
