//! Внешний цикл: выбор адреса, регистрация, переподключение.

use crate::{
    endpoint::{self, Endpoint},
    link::{Greeting, Link},
    log,
    modules::{After, Registry},
    net::{self, Notifier},
    session::{self, random_up_to},
    state::{Config, Data, Status},
    sysinfo,
    transfer::Transfers,
    VERSION,
};
use homectl_proto::{
    msg::{Hello, Reject},
    PROTO_MAX, PROTO_MIN,
};
use std::{
    io,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const HANDSHAKE: Duration = Duration::from_secs(10);
const BACKOFF_MAX: Duration = Duration::from_secs(60);
/// Сколько ждать `welcome` по новым адресам.
const TRIAL: Duration = Duration::from_secs(120);
const HOUR: Duration = Duration::from_secs(3600);
/// Соединение короче этого не сбрасывает паузу: сервер может рвать сразу после `welcome`.
const STABLE: Duration = Duration::from_secs(10);

pub struct Agent {
    data: Data,
    config: Config,
    key: [u8; 32],
    registry: Registry,
    notifier: Arc<Notifier>,
    transfers: Arc<Transfers>,
    stop: Arc<AtomicBool>,
    last_state: String,
    /// Новые адреса на испытании до этого срока.
    trial: Option<Instant>,
    /// Первая пауза переподключения; тесты её уменьшают.
    pub backoff_min: Duration,
    /// Интерактивная задача без ввода и вывода; тесты уменьшают.
    pub idle_limit: Duration,
    pub trial_limit: Duration,
}

/// Почему агент закончил работу.
#[derive(Debug, PartialEq)]
pub enum Exit {
    Stopped,
    Uninstall,
}

/// Останавливает агента из другого потока.
#[derive(Clone)]
pub struct Stopper(Arc<AtomicBool>, Arc<Notifier>);

impl Stopper {
    pub fn stop(&self) {
        self.0.store(true, Ordering::Relaxed);
        self.1.wake();
    }
}

enum Attempt {
    /// Соединение работало столько времени.
    Closed(Duration, io::Error),
    Rejected(Reject),
    Failed(io::Error),
}

impl Agent {
    pub fn new(data: Data) -> io::Result<Self> {
        let mut config = data.config()?;
        endpoint::check(&config.endpoints)?;
        config.endpoints.sort_by_key(|e| e.priority);
        let key = data.key()?;
        let notifier = Arc::new(Notifier::new()?);
        let transfers = Arc::new(Transfers::new(notifier.clone()));
        let registry = Registry::load(&data, &config, &notifier, &transfers);
        Ok(Self {
            data,
            config,
            key,
            registry,
            notifier,
            transfers,
            stop: Arc::default(),
            last_state: String::new(),
            trial: None,
            backoff_min: Duration::from_secs(1),
            idle_limit: Duration::from_secs(30 * 60),
            trial_limit: TRIAL,
        })
    }

    pub fn set_installed(&self) {
        self.registry.set_installed();
    }

    pub fn stopper(&self) -> Stopper {
        Stopper(self.stop.clone(), self.notifier.clone())
    }

    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    /// Работает, пока не остановят.
    pub fn run(&mut self) -> Exit {
        let mut backoff = self.backoff_min;
        if self.config.previous_endpoints.is_some() {
            self.trial = Some(Instant::now() + self.trial_limit);
        }
        while !self.stopped() {
            if self.trial.is_some_and(|t| Instant::now() >= t) {
                self.end_trial(false);
                backoff = self.backoff_min;
            }
            let attempt = self.round();
            match self.registry.take_after() {
                Some(After::Uninstall) => return Exit::Uninstall,
                Some(After::Reconfigure) => {
                    self.reload();
                    self.trial = Some(Instant::now() + self.trial_limit);
                    backoff = self.backoff_min;
                    continue;
                }
                None => {}
            }
            let pause = match attempt {
                Some(Attempt::Closed(lasted, _)) if lasted >= STABLE => {
                    backoff = self.backoff_min;
                    None
                }
                Some(Attempt::Rejected(r)) => reject_pause(&r),
                _ => None,
            };
            let pause = pause.unwrap_or_else(|| {
                let p = random_up_to(backoff);
                backoff = (backoff * 2).min(BACKOFF_MAX);
                p
            });
            let left = self
                .trial
                .map(|t| t.saturating_duration_since(Instant::now()));
            self.sleep(left.map_or(pause, |l| pause.min(l)));
        }
        Exit::Stopped
    }

    fn reload(&mut self) {
        match self.data.config() {
            Ok(mut c) => {
                c.endpoints.sort_by_key(|e| e.priority);
                self.config.endpoints = c.endpoints;
            }
            Err(e) => log!("новые адреса не прочитаны: {e}"),
        }
    }

    /// Прежние адреса забываются или, если новые не подошли, возвращаются.
    fn end_trial(&mut self, ok: bool) {
        self.trial = None;
        let r = self.data.config().and_then(|mut c| {
            let previous = c.previous_endpoints.take();
            if let Some(list) = previous.filter(|_| !ok) {
                c.endpoints = list;
            }
            self.data.save_config(&c)
        });
        match r {
            Ok(()) if ok => log!("новые адреса сервера приняты"),
            Ok(()) => log!("по новым адресам связи нет, возвращены прежние"),
            Err(e) => log!("адреса не сохранены: {e}"),
        }
        self.reload();
    }

    fn sleep(&self, pause: Duration) {
        let until = Instant::now() + pause;
        while !self.stopped() {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return;
            }
            self.notifier.sleep(left);
        }
    }

    /// Адреса по приоритету до первого ответившего. Все они ведут к одному серверу,
    /// поэтому после отказа остальные не пробуются.
    fn round(&mut self) -> Option<Attempt> {
        for ep in self.config.endpoints.clone() {
            let late = self.trial.is_some_and(|t| Instant::now() >= t);
            if self.stopped() || late {
                return None;
            }
            // Без связи `connecting` чередовался бы с `offline` в каждом круге.
            if self.last_state != "offline" {
                self.status("connecting", &ep, String::new());
            }
            let attempt = self.attempt(&ep);
            match &attempt {
                Attempt::Closed(_, e) => {
                    log!("{}: связь прервана: {e}", ep.url);
                    self.status("offline", &ep, e.to_string());
                }
                Attempt::Rejected(r) => {
                    let code = log::clean(&r.code, 64);
                    let hint = match r.code.as_str() {
                        "unknown_device" | "bad_token" => ", нужна повторная регистрация",
                        "proto_unsupported" => ", нужно обновить агент",
                        _ => "",
                    };
                    log!("{}: сервер отказал: {code}{hint}", ep.url);
                    self.status("rejected", &ep, format!("{code}{hint}"));
                }
                Attempt::Failed(e) => {
                    log!("{}: {e}", ep.url);
                    self.status("offline", &ep, e.to_string());
                    continue;
                }
            }
            return Some(attempt);
        }
        None
    }

    fn attempt(&mut self, ep: &Endpoint) -> Attempt {
        let mut link = match self.dial(ep) {
            Ok(l) => l,
            Err(e) => return Attempt::Failed(e),
        };
        // На просьбы прошлого соединения ответа не будет. Убирать их до `hello`:
        // изменение списка модулей после него должно дойти отдельным `modules`.
        self.transfers.take();
        match link.greet(self.hello(), HANDSHAKE) {
            Ok(Greeting::Welcome(_)) => {}
            Ok(Greeting::Reject(r)) => {
                link.close();
                return Attempt::Rejected(r);
            }
            Err(e) => return Attempt::Failed(e),
        }
        if self.config.enroll_token.take().is_some() {
            if let Err(e) = self.data.forget_token() {
                log!("токен регистрации не стёрт: {e}");
            }
        }
        if self.trial.is_some() {
            self.end_trial(true);
        }
        log!("{}: на связи", ep.url);
        self.status("online", ep, String::new());
        let since = Instant::now();
        let end = session::run(
            link,
            &self.registry,
            &self.transfers,
            self.idle_limit,
            &self.stop,
        );
        let reason = end
            .err()
            .unwrap_or_else(|| io::Error::other("агент остановлен"));
        Attempt::Closed(since.elapsed(), reason)
    }

    fn dial(&self, ep: &Endpoint) -> io::Result<Link> {
        let server = ep.server_key()?;
        let ws = net::connect(ep, self.notifier.clone(), HANDSHAKE)?;
        Link::handshake(Box::new(ws), &self.key, &server, HANDSHAKE)
    }

    fn hello(&self) -> Hello {
        Hello {
            proto_min: PROTO_MIN,
            proto_max: PROTO_MAX,
            agent_version: VERSION.into(),
            hostname: sysinfo::hostname(),
            os: std::env::consts::OS.into(),
            arch: std::env::consts::ARCH.into(),
            privileged: sysinfo::privileged(),
            user_session: self.registry.has_user(),
            net: sysinfo::net(),
            modules: self.registry.infos(),
            meta: sysinfo::meta(self.data.config_sha256()),
            enroll_token: self.config.enroll_token.clone(),
        }
    }

    fn status(&mut self, state: &str, ep: &Endpoint, detail: String) {
        self.last_state = state.into();
        let since = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let s = Status {
            state: state.into(),
            endpoint: ep.url.clone(),
            detail,
            since,
        };
        if let Err(e) = self.data.save_status(&s) {
            log!("status.json не записан: {e}");
        }
    }
}

/// `None`: обычная пауза с удвоением.
fn reject_pause(r: &Reject) -> Option<Duration> {
    let asked = Duration::from_secs(r.retry_after_s.min(24 * 3600));
    let min = match r.code.as_str() {
        "revoked" | "unknown_device" | "bad_token" => HOUR,
        "proto_unsupported" => Duration::from_secs(60),
        _ if asked.is_zero() => return None,
        _ => Duration::ZERO,
    };
    let pause = asked.max(min);
    // Прибавка, а не полный jitter: раньше срока приходить нельзя.
    Some(pause + random_up_to(pause / 10))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reject_pauses() {
        let r = |code: &str, retry_after_s| Reject {
            code: code.into(),
            server_min: 1,
            server_max: 1,
            update: false,
            retry_after_s,
        };
        for code in ["revoked", "unknown_device", "bad_token"] {
            assert!(reject_pause(&r(code, 5)).unwrap() >= HOUR);
        }
        assert!(reject_pause(&r("proto_unsupported", 7200)).unwrap() >= HOUR * 2);
        assert!(reject_pause(&r("x", u64::MAX)).unwrap() <= HOUR * 27);
        assert!(reject_pause(&r("x", 0)).is_none());
    }
}
