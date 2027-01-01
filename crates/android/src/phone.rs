//! Агент внутри приложения: запуск, остановка, встроенные модули и состояние для экрана.

use crate::{
    gate::Gate,
    live::Screen,
    lock,
    report::{summary, Event, Report, Summary, What},
};
use homectl_agent::{
    embed::{Builtin, Embedded, Host, Run},
    endpoint::{self, Endpoint},
    installer::{enroll_as, Ui},
    log,
    runner::{Agent, Nudge, Stopper},
    state::{write_file, Data, Status, KEY},
    sysinfo::boottime,
};
use homectl_module_sdk::{Done, Fail, Inputs, Out, Task};
use homectl_proto::apk;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    io,
    path::{Component, Path, PathBuf},
    sync::{Arc, Condvar, Mutex},
    thread::{Builder, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// Агент не смог даже начать работу.
const FAILED: &str = "failed";
/// Раз в столько поток отмечается живым и ищет провалы.
const TICK: Duration = Duration::from_secs(60);
const BATTERY_EVERY: Duration = Duration::from_secs(15 * 60);
/// Сколько ждать остановки: дольше приложение владельца не задерживает.
const STOP: Duration = Duration::from_secs(2);
/// Новой строке нужен закончившийся агент: прежний мог бы стереть её токен. Дольше всего
/// он занят попыткой соединения.
const HALT: Duration = Duration::from_secs(15);
/// Пауза между попытками подключиться в первый раз, дальше она растёт.
const RETRY: Duration = Duration::from_secs(1);
/// Событий для экрана приложения.
const LAST_EVENTS: usize = 50;
/// Весь `result` задачи не больше 32 КиБ.
const MAX_EVENTS_JSON: usize = 24 * 1024;
/// Сколько ждать ответа телефона.
const ASK: Duration = Duration::from_secs(15);
const ASK_MORE: Duration = Duration::from_secs(3);

fn now() -> u64 {
    let d = SystemTime::now().duration_since(UNIX_EPOCH);
    d.map_or(0, |d| d.as_secs())
}

/// О телефоне и приложении; сообщает Java при запуске.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Info {
    /// Имя машины в панели.
    pub name: String,
    /// Версия Android.
    pub android: String,
    /// Версия приложения.
    pub app: String,
    /// Манифесты встроенных модулей из APK по именам.
    pub modules: BTreeMap<String, Described>,
    /// Где лежат файлы пользователя: выше модуль `files` не пускает.
    pub storage: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Described {
    /// Байт в байт, как подписан.
    pub manifest: String,
    pub signature: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Facts {
    /// Проценты.
    pub battery: Option<u8>,
    /// Градусы Цельсия.
    pub temperature: Option<f64>,
    pub charging: Option<bool>,
    /// `wifi`, `cell`, `ethernet`, `other`, `none`.
    pub network: Option<String>,
}

/// Первое подключение по настройкам, которые сервер вписал в APK.
#[derive(Debug, Clone, Default, Serialize)]
struct Join {
    busy: bool,
    /// Код, который владелец сверяет в панели.
    code: String,
    /// Что мешает прямо сейчас или чем закончилось.
    detail: String,
}

/// Человек видит состояние на экране приложения, вопросов ему не задают.
struct Window(Arc<Mutex<Join>>);

impl Ui for Window {
    fn is_window(&self) -> bool {
        true
    }
    fn say(&mut self, _: &str) {}
    fn confirm(&mut self, _: &str) -> bool {
        false
    }
    fn again(&mut self, error: &str) -> bool {
        lock(&self.0).detail = error.into();
        false
    }
    fn status(&mut self, _: &str, detail: &str, _: bool) {
        lock(&self.0).detail = detail.into();
    }
    fn code(&mut self, code: &str, _: &str, _: u64) {
        let mut j = lock(&self.0);
        j.code = code.into();
        j.detail.clear();
    }
}

#[derive(Default)]
struct Told {
    facts: Facts,
    /// `boottime` последних сведений и последней записи заряда.
    at: Option<Duration>,
    logged: Option<Duration>,
}

struct Shared {
    gate: Arc<Gate>,
    /// Общий для всех запусков агента: номера сеансов не повторяются.
    screen: Screen,
    report: Mutex<Report>,
    link: Mutex<Status>,
    told: Mutex<Told>,
    nudge: Mutex<Option<Nudge>>,
}

/// Остановлен ли поток наблюдения.
#[derive(Default)]
struct Bell(Mutex<bool>, Condvar);

struct Worker {
    stopper: Stopper,
    bell: Arc<Bell>,
    thread: JoinHandle<()>,
}

pub struct App {
    dir: PathBuf,
    shared: Arc<Shared>,
    worker: Mutex<Option<Worker>>,
    /// Начатое подключение. Другое или `None` значит, что прежнее больше не нужно.
    join: Mutex<Option<Joining>>,
}

struct Joining {
    seen: Arc<Mutex<Join>>,
    stop: Stopper,
}

/// Сколько процессу не давали работать, если это заметно: ждал он минуту.
fn gap(before: Duration, after: Duration) -> Option<Duration> {
    let passed = after.saturating_sub(before);
    (passed > TICK * 2).then(|| passed - TICK)
}

impl App {
    /// `files`: закрытый каталог приложения. Его самого Android открывает группе, поэтому
    /// агенту нужен свой, внутри.
    pub fn open(files: &Path) -> io::Result<Self> {
        let dir = files.join("agent");
        Data::open(dir.clone())?;
        let shared = Shared {
            gate: Arc::default(),
            screen: Screen::default(),
            report: Mutex::new(Report::open(&dir)),
            link: Mutex::default(),
            told: Mutex::default(),
            nudge: Mutex::default(),
        };
        Ok(Self {
            dir,
            shared: Arc::new(shared),
            worker: Mutex::default(),
            join: Mutex::default(),
        })
    }

    /// Подключается по настройкам из APK: сам или показав код. Ответ только о том, началось ли
    /// это, остальное в `state`. `false`: настроек в файле нет.
    pub fn join(self: &Arc<Self>, info: Info, file: &Path) -> io::Result<bool> {
        let Some(setup) = apk::read(&std::fs::read(file)?).map_err(io::Error::other)? else {
            return Ok(false);
        };
        let endpoints: Vec<Endpoint> = setup.e.iter().map(Into::into).collect();
        endpoint::check(&endpoints)?;
        let mut current = lock(&self.join);
        if current.as_ref().is_some_and(|j| lock(&j.seen).busy) {
            return Ok(true);
        }
        let join = Arc::new(Mutex::new(Join {
            busy: true,
            ..Join::default()
        }));
        let stop = Stopper::new()?;
        let (app, mine, stopping) = (self.clone(), join.clone(), stop.clone());
        Builder::new().name("join".into()).spawn(move || {
            let mut ui = Window(mine.clone());
            let token = setup.t.as_deref();
            let host = host(&info);
            let machine = enroll_as(Some(&host), stopping, endpoints, token, RETRY, &mut ui);
            // Под этим замком строка подключения не вклинится: чья регистрация раньше, та и есть.
            let current = lock(&app.join);
            if !current
                .as_ref()
                .is_some_and(|j| Arc::ptr_eq(&j.seen, &mine))
            {
                return;
            }
            let result = machine.and_then(|m| {
                lock(&mine).detail.clear();
                app.adopt(info, &m.key, &m.endpoints)
            });
            let mut j = lock(&mine);
            j.busy = false;
            j.code.clear();
            match result {
                Ok(()) => j.detail.clear(),
                Err(e) => {
                    log!("телефон не подключён: {e}");
                    let text = e.to_string();
                    // Причина в первой строке; одна строка значит, что её уже показал `again`.
                    let reason = text.split_once('\n').map(|(first, _)| first);
                    match reason {
                        Some(reason) => j.detail = reason.into(),
                        None if j.detail.is_empty() => j.detail = text,
                        None => {}
                    }
                }
            }
        })?;
        *current = Some(Joining { seen: join, stop });
        Ok(true)
    }

    /// Начатое подключение больше не нужно: иначе сервер принял бы лишний ключ.
    fn cancel_join(&self) {
        if let Some(j) = lock(&self.join).take() {
            j.stop.stop();
        }
    }

    /// Сервер принял новый ключ: дальше работает он.
    fn adopt(&self, info: Info, key: &[u8; 32], endpoints: &[Endpoint]) -> io::Result<()> {
        self.replace(info, || Data::open(self.dir.clone())?.adopt(key, endpoints))
    }

    /// Останавливает агента, меняет подключение и запускает снова. При неудаче дальше работает
    /// прежнее.
    fn replace(&self, info: Info, change: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
        let was_running = self.is_running();
        let result = if self.halt(HALT) {
            self.or_old_key(change)
        } else {
            let text = "прежнее соединение ещё закрывается, попробуйте через минуту";
            Err(io::Error::other(text))
        };
        if result.is_ok() || was_running {
            let started = self.start(info);
            return result.and(started);
        }
        result
    }

    /// Просьбы модулей к телефону.
    pub fn gate(&self) -> &Arc<Gate> {
        &self.shared.gate
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn is_paired(&self) -> bool {
        let config = Data::peek(&self.dir, &self.dir).config();
        config.is_ok_and(|c| !c.endpoints.is_empty())
    }

    /// Повторный вызов ничего не меняет.
    pub fn start(&self, info: Info) -> io::Result<()> {
        self.start_with(info, |_| {})
    }

    pub fn start_with(
        &self,
        info: Info,
        tune: impl FnOnce(&mut Agent) + Send + 'static,
    ) -> io::Result<()> {
        if !self.is_paired() {
            return Err(io::Error::other("телефон ещё не подключён"));
        }
        let mut worker = lock(&self.worker);
        if let Some(w) = &*worker {
            if !w.stopper.is_set() && !w.thread.is_finished() {
                return Ok(());
            }
        }
        // Прежний ещё может закрывать соединение: новый начнёт после него.
        let previous = worker.take().map(|w| w.thread);
        let stopper = Stopper::new()?;
        let bell = Arc::<Bell>::default();
        // Приложение повторяет неудачный запуск каждую минуту, а запуск был один.
        let has_failed = lock(&self.shared.link).state == FAILED;
        let mut report = lock(&self.shared.report);
        if !(has_failed && report.is_started()) {
            report.start(now(), boottime().as_secs());
        }
        drop(report);
        let (dir, shared) = (self.dir.clone(), self.shared.clone());
        let (stop, ring) = (stopper.clone(), bell.clone());
        let thread = Builder::new().name("agent".into()).spawn(move || {
            if let Some(p) = previous {
                let _ = p.join();
            }
            if let Err(e) = work(&dir, info, &shared, stop, ring, tune) {
                log!("агент не запущен: {e}");
                *lock(&shared.link) = Status {
                    state: FAILED.into(),
                    detail: e.to_string(),
                    since: now(),
                    ..Status::default()
                };
            }
        })?;
        *worker = Some(Worker {
            stopper,
            bell,
            thread,
        });
        Ok(())
    }

    /// Новая строка подключения это новая регистрация, как `-install --connect`.
    pub fn connect(&self, info: Info, text: &str) -> io::Result<()> {
        // До остановки: из-за опечатки работающий агент прерываться не должен.
        endpoint::parse_connect(text)?;
        self.cancel_join();
        self.replace(info, || {
            Data::open(self.dir.clone())?.register(text).map(drop)
        })
    }

    /// При неудаче остаются прежние ключ и адреса.
    fn or_old_key(&self, change: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
        let key = std::fs::read(self.dir.join(KEY)).ok();
        change().inspect_err(|_| {
            // Ключ записывается раньше адресов и мог уже смениться.
            if let Some(Err(e)) = key.map(|k| write_file(&self.dir, KEY, &k, true)) {
                log!("прежний ключ не возвращён: {e}");
            }
        })
    }

    fn is_running(&self) -> bool {
        let worker = lock(&self.worker);
        let runs = |w: &Worker| !w.stopper.is_set() && !w.thread.is_finished();
        worker.as_ref().is_some_and(runs)
    }

    pub fn stop(&self) {
        self.cancel_join();
        self.halt(STOP);
    }

    /// `false`: не успел, закончит сам.
    fn halt(&self, limit: Duration) -> bool {
        lock(&self.shared.report).stop(now());
        let worker = lock(&self.worker);
        let Some(w) = &*worker else {
            return true;
        };
        w.stopper.stop();
        *lock(&w.bell.0) = true;
        w.bell.1.notify_all();
        let until = Instant::now() + limit;
        while !w.thread.is_finished() {
            if Instant::now() >= until {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        true
    }

    pub fn facts(&self, facts: Facts) {
        let at = boottime();
        let mut told = lock(&self.shared.told);
        let is_due = told
            .logged
            .is_none_or(|t| at.saturating_sub(t) >= BATTERY_EVERY);
        if let (Some(pct), true) = (facts.battery, is_due) {
            told.logged = Some(at);
            let what = What::Battery {
                pct,
                charging: facts.charging.unwrap_or(false),
                temp: facts.temperature,
            };
            lock(&self.shared.report).add(now(), what);
        }
        told.facts = facts;
        told.at = Some(at);
    }

    pub fn network(&self) {
        self.shared.nudge();
    }

    pub fn state(&self) -> Value {
        let is_running = self.is_running();
        let join = lock(&self.join).as_ref().map(|j| lock(&j.seen).clone());
        let link = lock(&self.shared.link).clone();
        let report = lock(&self.shared.report);
        let events = report.events();
        json!({
            "paired": self.is_paired(),
            "running": is_running,
            "join": join,
            "link": {"state": link.state, "detail": link.detail, "since": link.since},
            "summary": summarize(&report, is_running),
            "events": events[events.len().saturating_sub(LAST_EVENTS)..],
        })
    }
}

fn summarize(report: &Report, is_running: bool) -> Summary {
    let now = now();
    let alive = if is_running { now } else { report.last_alive() };
    summary(report.events(), now, alive)
}

impl Shared {
    fn nudge(&self) {
        if let Some(n) = &*lock(&self.nudge) {
            n.network_changed();
        }
    }

    /// В отчёт попадают только перемены: неудачные попытки идут одна за другой.
    fn linked(&self, s: &Status) {
        let before = std::mem::replace(&mut *lock(&self.link), s.clone()).state;
        let what = match s.state.as_str() {
            state if state == before => return,
            "online" => What::Online,
            "offline" => What::Offline {
                why: log::clean(&s.detail, 200),
            },
            "rejected" => What::Offline {
                why: log::clean(&format!("сервер отказал: {}", s.detail), 200),
            },
            _ => return,
        };
        let mut report = lock(&self.report);
        // Соединение закрылось, потому что владелец остановил приложение.
        if report.is_started() {
            report.add(now(), what);
        }
    }

    fn watch(&self, bell: &Bell) {
        let mut before = boottime();
        lock(&self.report).alive(now());
        let mut stopped = lock(&bell.0);
        while !*stopped {
            let waited = bell.1.wait_timeout(stopped, TICK);
            stopped = waited.unwrap_or_else(|e| e.into_inner()).0;
            if *stopped {
                return;
            }
            let after = boottime();
            let report = &mut *lock(&self.report);
            if let Some(g) = gap(before, after) {
                report.add(now(), What::Gap { s: g.as_secs() });
                // Соединение за это время могло умереть.
                self.nudge();
            }
            report.alive(now());
            before = after;
        }
    }

    fn status(&self, info: &Info) -> Value {
        let told = lock(&self.told);
        let f = &told.facts;
        json!({
            "battery": f.battery,
            "temperature": f.temperature,
            "charging": f.charging,
            "network": f.network,
            // Сколько секунд назад телефон это сообщил.
            "age_s": told.at.map(|t| boottime().saturating_sub(t).as_secs()),
            "model": info.name,
            "android": info.android,
            "app": info.app,
            "uptime_s": boottime().as_secs(),
        })
    }

    fn phone(&self, info: &Info, task: &Task) -> Result<Value, Fail> {
        let ask = |limit| {
            let reply = self.gate.call(&task.action, &task.args, limit);
            Ok(reply?.value)
        };
        match task.action.as_str() {
            "status" => {
                let mut all = self.status(info);
                // Заряд полезен и тогда, когда остальное узнать не вышло.
                let more = self.gate.call("more", &json!({}), ASK_MORE);
                if let (Some(all), Ok(more)) = (all.as_object_mut(), more) {
                    all.extend(more.value.as_object().cloned().unwrap_or_default());
                }
                Ok(all)
            }
            "report" => Ok(self.report()),
            // Спутники ищут место дольше всего остального.
            "locate" => ask(Duration::from_secs(45)),
            _ => ask(ASK),
        }
    }

    /// Сводка и последние события, сколько поместится в ответ.
    fn report(&self) -> Value {
        let report = lock(&self.report);
        let mut size = 0;
        let fits = |e: &&Event| {
            size += serde_json::to_vec(e).map_or(MAX_EVENTS_JSON, |v| v.len() + 1);
            size <= MAX_EVENTS_JSON
        };
        let mut events: Vec<&Event> = report.events().iter().rev().take_while(fits).collect();
        events.reverse();
        json!({"summary": summarize(&report, true), "events": events})
    }
}

fn work(
    dir: &Path,
    info: Info,
    shared: &Arc<Shared>,
    stopper: Stopper,
    bell: Arc<Bell>,
    tune: impl FnOnce(&mut Agent),
) -> io::Result<()> {
    let data = Data::open(dir.into())?;
    let Some(_lock) = data.lock()? else {
        return Err(io::Error::other("агент уже запущен другим процессом"));
    };
    let mut modules = Vec::new();
    for (name, about) in &info.modules {
        let module = run(name, &info, shared)
            .and_then(|r| Builtin::new(name, &about.manifest, Some(&about.signature), r));
        match module {
            Ok(m) => modules.push(m),
            // Без модуля телефон всё равно виден в панели.
            Err(e) => log!("модуль {name} пропущен: {e}"),
        }
    }
    let app = Embedded {
        host: host(&info),
        modules,
    };
    let mut agent = Agent::embedded(data, stopper, app)?;
    *lock(&shared.link) = Status::default();
    let to = shared.clone();
    agent.on_status = Some(Box::new(move |s| to.linked(s)));
    *lock(&shared.nudge) = Some(agent.nudge());
    tune(&mut agent);
    let (watcher, ring) = (shared.clone(), bell.clone());
    let watch = Builder::new().name("report".into());
    let watch = watch.spawn(move || watcher.watch(&ring))?;
    let exit = agent.run();
    log!("агент закончил работу: {exit:?}");
    *lock(&bell.0) = true;
    bell.1.notify_all();
    let _ = watch.join();
    *lock(&shared.nudge) = None;
    Ok(())
}

fn host(info: &Info) -> Host {
    let clean = |t: &str| log::clean(t.trim(), 64);
    let or = |t: String, other: &str| if t.is_empty() { other.into() } else { t };
    let meta = [("android", &info.android), ("app_version", &info.app)];
    Host {
        hostname: or(clean(&info.name), "Android"),
        os: "android".into(),
        version: or(clean(&info.app), homectl_agent::VERSION),
        meta: meta
            .into_iter()
            .map(|(k, v)| (k.to_owned(), clean(v)))
            .filter(|(_, v)| !v.is_empty())
            .collect(),
    }
}

/// Что делает встроенный модуль с этим именем.
fn run(name: &str, info: &Info, shared: &Arc<Shared>) -> io::Result<Arc<Run>> {
    let (info, shared) = (info.clone(), shared.clone());
    Ok(match name {
        "phone" => Arc::new(move |task: Task, _: Inputs, _: &Out| {
            shared.phone(&info, &task).map(Done::result)
        }),
        "files" => Arc::new(move |task: Task, inputs: Inputs, out: &Out| {
            let whole = matches!(task.action.as_str(), "delete" | "rename");
            check_paths(Path::new(&info.storage), &task.args, whole)?;
            // Без разрешения Android не отказывает, а показывает каталоги пустыми.
            let allowed = shared.gate.call("files", &json!({}), ASK_MORE);
            if allowed.is_ok_and(|r| r.value["allowed"] == false) {
                return Err(Fail::new("no_privilege", NO_FILES));
            }
            files::handle(task, inputs, out).map_err(no_access)
        }),
        "screen" => Arc::new(move |task: Task, inputs: Inputs, out: &Out| {
            shared.screen.run(&shared.gate, task, inputs, out)
        }),
        _ => return Err(io::Error::other("такого модуля в приложении нет")),
    })
}

/// Только общая память: в закрытом каталоге приложения лежит ключ телефона.
/// `destroys`: всю память разом удалить или переименовать нельзя.
fn check_paths(storage: &Path, args: &Value, destroys: bool) -> Result<(), Fail> {
    for name in ["path", "to"] {
        let Some(path) = args[name].as_str() else {
            continue;
        };
        let path = Path::new(path);
        let climbs = path.components().any(|c| c == Component::ParentDir);
        // Ссылок в общей памяти не бывает, но проверка ничего не стоит.
        let real = path.ancestors().find_map(|p| p.canonicalize().ok());
        let home = storage.canonicalize().unwrap_or_else(|_| storage.into());
        let is_inside = real.is_none_or(|r| r.starts_with(&home) || home.starts_with(&r));
        let named = !storage.as_os_str().is_empty() && path.starts_with(storage);
        if destroys && path == storage {
            return Err(Fail::bad_args("это вся память телефона, а не одна папка"));
        }
        if climbs || !named || !is_inside {
            let text = format!(
                "{name}: доступна только память телефона, {}",
                storage.display()
            );
            return Err(Fail::bad_args(text));
        }
    }
    Ok(())
}

const NO_FILES: &str =
    "Телефон не разрешил доступ к файлам: откройте на нём Astward Remote и включите «Файлы»; \
     папки других программ Android не открывает никому";

fn no_access(f: Fail) -> Fail {
    if f.code != "no_privilege" {
        return f;
    }
    Fail::new("no_privilege", NO_FILES)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gap_needs_two_minutes() {
        let s = Duration::from_secs;
        assert_eq!(gap(s(100), s(160)), None);
        assert_eq!(gap(s(100), s(220)), None);
        assert_eq!(gap(s(100), s(400)), Some(s(240)));
        assert_eq!(gap(s(100), s(0)), None);
    }

    #[test]
    fn host_survives_empty_and_dirty_info() {
        let h = host(&Info::default());
        assert_eq!((h.hostname.as_str(), h.os.as_str()), ("Android", "android"));
        assert_eq!(h.version, homectl_agent::VERSION);
        assert!(h.meta.is_empty());
        let h = host(&Info {
            name: format!("a\nb{}", "я".repeat(500)),
            android: "15".into(),
            ..Info::default()
        });
        assert!(h.hostname.starts_with("a b") && h.hostname.chars().count() == 64);
        assert_eq!(h.meta["android"], "15");
    }

    #[test]
    fn files_stay_in_the_storage() {
        let dir = std::env::temp_dir().join(format!("homectl-paths-{}", std::process::id()));
        let (home, key) = (dir.join("storage"), dir.join("agent.key"));
        std::fs::create_dir_all(home.join("DCIM")).unwrap();
        std::fs::write(&key, "ключ").unwrap();
        let ok = |args: Value| check_paths(&home, &args, false).is_ok();
        let text = |p: &Path| p.to_str().unwrap().to_owned();
        assert!(ok(json!({"path": text(&home)})));
        for (path, fine) in [(home.clone(), false), (home.join("DCIM"), true)] {
            let r = check_paths(&home, &json!({"path": text(&path)}), true);
            assert_eq!(r.is_ok(), fine, "{}", path.display());
        }
        assert!(ok(json!({"path": text(&home.join("DCIM/новый/a.jpg"))})));
        assert!(!ok(json!({"path": text(&key)})));
        assert!(!ok(json!({"path": text(&home.join("../agent.key"))})));
        assert!(!ok(json!({"path": text(&home), "to": text(&key)})));
        assert!(!ok(json!({"path": "/"})));
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&dir, home.join("link")).unwrap();
            assert!(!ok(json!({"path": text(&home.join("link/agent.key"))})));
        }
        // Java не сообщила, где память: никуда нельзя.
        assert!(check_paths(Path::new(""), &json!({"path": text(&home)}), false).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
