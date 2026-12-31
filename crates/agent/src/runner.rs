//! Внешний цикл: выбор адреса, регистрация, переподключение.

use crate::{
    embed::{Embedded, Host},
    endpoint::{self, Endpoint},
    link::{Greeting, Link},
    log,
    modules::{After, Leaver, Registry},
    net::{self, Notifier},
    place::Place,
    session::{self, random_up_to, Work},
    state::{Config, Data, Status},
    sysinfo,
    transfer::Transfers,
    update::{self, Updater},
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

pub(crate) const HANDSHAKE: Duration = Duration::from_secs(10);
const BACKOFF_MAX: Duration = Duration::from_secs(60);
/// Сколько ждать `welcome` по новым адресам.
const TRIAL: Duration = Duration::from_secs(120);
const HOUR: Duration = Duration::from_secs(3600);
/// Соединение короче этого не сбрасывает паузу: сервер может рвать сразу после `welcome`.
const STABLE: Duration = Duration::from_secs(10);
/// Сколько ждать ответа сервера на ping после смены сети.
const PROBE: Duration = Duration::from_secs(10);

pub type OnStatus = Box<dyn Fn(&Status) + Send>;

pub struct Agent {
    data: Data,
    config: Config,
    key: [u8; 32],
    registry: Registry,
    notifier: Arc<Notifier>,
    transfers: Arc<Transfers>,
    stop: Stopper,
    updater: Option<Arc<Updater>>,
    nudge: Nudge,
    /// Есть у агента внутри другой программы.
    host: Option<Host>,
    last_state: String,
    /// Новые адреса на испытании до этого срока.
    trial: Option<Instant>,
    /// Первая пауза переподключения; тесты её уменьшают.
    pub backoff_min: Duration,
    /// Интерактивная задача без ввода и вывода; тесты уменьшают.
    pub idle_limit: Duration,
    pub trial_limit: Duration,
    /// `online`, `pong`, `offline`: о чём испытуемый сообщает прежней программе.
    pub on_link: Option<fn(&str)>,
    /// Каждое изменение состояния связи, то же, что пишется в `status.json`.
    pub on_status: Option<OnStatus>,
    pub probe_limit: Duration,
}

/// Почему агент закончил работу.
#[derive(Debug, PartialEq)]
pub enum Exit {
    Stopped,
    Uninstall,
    /// Задач нет, программу можно сменить.
    Leave,
}

/// Останавливает агента из другого потока.
#[derive(Clone)]
pub struct Stopper(Arc<AtomicBool>, Arc<Notifier>);

impl Stopper {
    pub fn new() -> io::Result<Self> {
        Ok(Self(Arc::default(), Arc::new(Notifier::new()?)))
    }

    pub fn is_set(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }

    pub(crate) fn notifier(&self) -> Arc<Notifier> {
        self.1.clone()
    }

    pub fn stop(&self) {
        self.0.store(true, Ordering::Relaxed);
        self.1.wake();
    }
}

/// Сообщает агенту, что сеть сменилась или машина проснулась.
#[derive(Clone)]
pub struct Nudge(Arc<AtomicBool>, Arc<Notifier>);

impl Nudge {
    /// Пауза переподключения обрывается, а живое соединение проверяется сразу: о смерти
    /// старого после смены сети иначе стало бы известно только через 70 с.
    pub fn network_changed(&self) {
        self.0.store(true, Ordering::Release);
        self.1.wake();
    }

    pub(crate) fn take(&self) -> bool {
        self.0.swap(false, Ordering::AcqRel)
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
        Self::with_stopper(data, Stopper::new()?)
    }

    pub fn with_stopper(data: Data, stop: Stopper) -> io::Result<Self> {
        Self::build(data, stop, None)
    }

    /// Агент внутри другой программы: внешние модули не запускаются и не ставятся.
    pub fn embedded(data: Data, stop: Stopper, app: Embedded) -> io::Result<Self> {
        Self::build(data, stop, Some(app))
    }

    fn build(data: Data, stop: Stopper, app: Option<Embedded>) -> io::Result<Self> {
        let mut config = data.config()?;
        endpoint::check(&config.endpoints)?;
        config.endpoints.sort_by_key(|e| e.priority);
        let key = data.key()?;
        let notifier = stop.1.clone();
        let transfers = Arc::new(Transfers::new(notifier.clone()));
        let (host, builtin) = app.map(|a| (a.host, a.modules)).unzip();
        let registry = Registry::load(&data, &config, &notifier, &transfers, builtin);
        let nudge = Nudge(Arc::default(), notifier.clone());
        Ok(Self {
            data,
            config,
            key,
            registry,
            notifier,
            transfers,
            stop,
            updater: None,
            nudge,
            host,
            last_state: String::new(),
            trial: None,
            backoff_min: Duration::from_secs(1),
            idle_limit: Duration::from_secs(30 * 60),
            trial_limit: TRIAL,
            on_link: None,
            on_status: None,
            probe_limit: PROBE,
        })
    }

    /// `updates`: где стоит программа, если ей можно обновляться.
    pub fn set_installed(&mut self, updates: Option<&Place>) {
        self.registry.set_installed();
        self.updater = updates.map(|place| {
            let (data, transfers) = (self.data.clone(), self.transfers.clone());
            Arc::new(Updater::new(place.clone(), data, transfers, self.leaver()))
        });
    }

    pub fn stopper(&self) -> Stopper {
        self.stop.clone()
    }

    pub fn nudge(&self) -> Nudge {
        self.nudge.clone()
    }

    pub fn leaver(&self) -> Leaver {
        self.registry.leaver()
    }

    fn stopped(&self) -> bool {
        self.stop.is_set()
    }

    /// Работает, пока не остановят.
    pub fn run(&mut self) -> Exit {
        let exit = self.work();
        self.registry.finish();
        exit
    }

    fn work(&mut self) -> Exit {
        let mut backoff = self.backoff_min;
        if self.config.previous_endpoints.is_some() {
            self.trial = Some(Instant::now() + self.trial_limit);
        }
        loop {
            match self.registry.take_after() {
                Some(After::Uninstall) => return Exit::Uninstall,
                Some(After::Leave) => return Exit::Leave,
                Some(After::Reconfigure) => {
                    self.reload();
                    self.trial = Some(Instant::now() + self.trial_limit);
                    backoff = self.backoff_min;
                }
                None => {}
            }
            if self.stopped() {
                return Exit::Stopped;
            }
            if self.trial.is_some_and(|t| Instant::now() >= t) {
                self.end_trial(false);
                backoff = self.backoff_min;
            }
            let attempt = self.round();
            if self.registry.after().is_some() {
                continue;
            }
            let pause = match attempt {
                Some(Attempt::Closed(lasted, _)) if lasted >= STABLE => {
                    backoff = self.backoff_min;
                    None
                }
                Some(Attempt::Rejected(r)) => reject_pause(&r),
                _ => None,
            };
            // О сроке просил сервер: смена сети его не отменяет.
            let may_hurry = pause.is_none();
            let pause = pause.unwrap_or_else(|| {
                let p = random_up_to(backoff);
                backoff = (backoff * 2).min(BACKOFF_MAX);
                p
            });
            let left = self
                .trial
                .map(|t| t.saturating_duration_since(Instant::now()));
            if self.sleep(left.map_or(pause, |l| pause.min(l)), may_hurry) {
                backoff = self.backoff_min;
            }
        }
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
        let mut replaced = false;
        let r = self.data.edit_config(|c| {
            c.endpoints.sort_by_key(|e| e.priority);
            // Уже сохранены следующие адреса, их испытание впереди.
            replaced = c.endpoints != self.config.endpoints;
            if replaced {
                return;
            }
            let previous = c.previous_endpoints.take();
            if let Some(list) = previous.filter(|_| !ok) {
                c.endpoints = list;
            }
        });
        if replaced {
            return;
        }
        match r {
            Ok(()) if ok => log!("новые адреса сервера приняты"),
            Ok(()) => log!("по новым адресам связи нет, возвращены прежние"),
            Err(e) => log!("адреса не сохранены: {e}"),
        }
        self.reload();
    }

    /// `true`: паузу оборвала смена сети.
    fn sleep(&self, pause: Duration, may_hurry: bool) -> bool {
        let until = Instant::now() + pause;
        while !self.stopped() && self.registry.after().is_none() {
            if may_hurry && self.nudge.take() {
                return true;
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            self.notifier.sleep(left);
        }
        false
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
                self.settle(false);
                if r.update && self.updater.is_some() {
                    log!("{}: сервер впустил только ради обновления", ep.url);
                    let end = self.session(link, false);
                    if let Some(e) = end.err() {
                        log!("{}: {e}", ep.url);
                    }
                } else {
                    link.close();
                }
                return Attempt::Rejected(r);
            }
            Ok(Greeting::Pair(_)) => {
                return Attempt::Failed(crate::invalid(
                    "сервер ждёт подтверждения, о котором не просили",
                ));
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
        self.settle(true);
        if let Some(f) = self.on_link {
            f("online");
        }
        let since = Instant::now();
        let end = self.session(link, true);
        if let Some(f) = self.on_link {
            f("offline");
        }
        let reason = end
            .err()
            .unwrap_or_else(|| io::Error::other("агент остановлен"));
        Attempt::Closed(since.elapsed(), reason)
    }

    fn settle(&self, welcome: bool) {
        if let Some(u) = &self.updater {
            u.settle(welcome);
        }
    }

    fn session(&self, link: Link, full: bool) -> io::Result<()> {
        let work = Work {
            registry: &self.registry,
            transfers: &self.transfers,
            updater: self.updater.as_ref(),
            idle_limit: self.idle_limit,
            on_link: self.on_link,
            nudge: &self.nudge,
            probe_limit: self.probe_limit,
            full,
        };
        session::run(link, work, &self.stop)
    }

    fn dial(&self, ep: &Endpoint) -> io::Result<Link> {
        let server = ep.server_key()?;
        let ws = net::connect(ep, self.notifier.clone(), HANDSHAKE)?;
        Link::handshake(Box::new(ws), &self.key, &server, HANDSHAKE)
    }

    fn hello(&self) -> Hello {
        let config = self.data.config_sha256();
        let base = match &self.host {
            Some(h) => h.hello(config),
            None => Hello {
                meta: sysinfo::meta(config),
                ..hello()
            },
        };
        Hello {
            user_session: self.registry.has_user(),
            modules: self.registry.infos(),
            enroll_token: self.config.enroll_token.clone(),
            ..base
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
        if let Some(f) = &self.on_status {
            f(&s);
        }
    }
}

/// Сведения о машине, для которых установка не нужна.
pub(crate) fn hello() -> Hello {
    Hello {
        agent_version: update::rules().version.clone(),
        hostname: sysinfo::hostname(),
        os: std::env::consts::OS.into(),
        net: sysinfo::net(),
        meta: sysinfo::meta(String::new()),
        ..common_hello()
    }
}

/// Без того, что агент внутри приложения узнаёт иначе.
pub(crate) fn common_hello() -> Hello {
    Hello {
        proto_min: PROTO_MIN,
        proto_max: PROTO_MAX,
        agent_version: String::new(),
        hostname: String::new(),
        os: String::new(),
        arch: std::env::consts::ARCH.into(),
        privileged: sysinfo::privileged(),
        user_session: false,
        net: Vec::new(),
        modules: Vec::new(),
        meta: Default::default(),
        enroll_token: None,
        pair: false,
        temporary: false,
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
