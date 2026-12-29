//! Обновление самого агента: загрузка, испытание новой программы, возврат прежней
//! (docs/protocol.md, разделы 9 и 13; docs/design.md, «Агент»).
//!
//! Автозапуск всегда ведёт на `<bin>`. Новая программа испытывается под именем `<bin>.new`
//! как дочерний процесс прежней: та держит блокировку данных, следит за испытанием и меняет
//! файлы местами только после успеха. Поэтому перезагрузка в любой момент возвращает
//! управление программе, которая заведомо работала.
//!
//! Разговор с испытуемым, строками. Первая с обеих сторон `proto 1`. Дальше испытуемый пишет
//! `online`, `pong` (сервер ответил), `offline`, `uninstall`; прежний пишет `finish` (выйти,
//! когда не останется задач), а закрытый stdin значит «выйти сейчас». Незнакомое пропускается.
//! Эти слова заморожены: прежней программой может быть любая старая версия. `pong` нужен и
//! после `finish`, иначе прежняя сочтёт новую зависшей.

use crate::{
    invalid, log,
    modules::Leaver,
    place::{same_file, Place},
    runner::{Agent, Exit, Stopper},
    service,
    setup::{self, create_program, retry},
    state::Data,
    transfer::{Ask, Transfers},
    VERSION,
};
use homectl_manifest::{
    embedded_key, host_target, sha256_hex, Component, Error, Manifest, Version, MAX_BINARY,
};
use homectl_proto::msg::SignedManifest;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    io::{self, BufRead, BufReader, Write},
    path::Path,
    process::{Child, ChildStdin, Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{sync_channel, Receiver, RecvTimeoutError},
        Arc, Mutex, MutexGuard, OnceLock,
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const MAX_FAILURES: u32 = 3;
/// Версия, от которой падает вся система, не должна испытываться после каждой загрузки.
const MAX_STARTS: u32 = 3;
/// Сколько хешей с неудачами помнить.
const MAX_KNOWN: usize = 32;
/// Сколько испытуемый завершается сам, прежде чем его убьют.
const LEAVE: Duration = Duration::from_secs(8);
const TICK: Duration = Duration::from_millis(100);
/// Ответов сервера для успеха: одно соединение ещё не значит, что новая программа жива.
const PONGS: u32 = 2;
/// Слов за один проход: болтливая программа не должна заслонить сроки.
const MAX_WORDS: usize = 64;
const WORDS: [&str; 4] = ["online", "pong", "offline", "uninstall"];
/// Недоставленных итогов в памяти.
const MAX_REPORTS: usize = 8;
const PROTO: &str = "proto 1";

/// Правила обновления. Меняет их только тестовая программа, `examples/testagent.rs`.
pub struct Rules {
    pub key: Option<[u8; 32]>,
    pub version: String,
    /// За это время новая программа должна получить `welcome`.
    pub welcome: Duration,
    /// Столько соединение должно продержаться, чтобы испытание удалось.
    pub probation: Duration,
    /// Как часто испытуемый спрашивает сервер.
    pub ping: Duration,
    /// Молчание испытуемого на связи: до принятия это неудача...
    pub silence: Duration,
    /// ...а после него повод завершить и запустить обычным образом.
    pub hung: Duration,
    /// Сколько пытаться заменить файл, который держит, например, антивирус.
    pub replace: Duration,
    /// Сколько при удалении ждать, пока освободится каталог модулей.
    pub release: Duration,
    /// Сколько ждать конца задач, принимая новые, и сколько всего.
    pub drain: Duration,
    pub force: Duration,
    pub retry_after: Duration,
    /// Сколько ждать предложения, если сервер впустил только ради обновления.
    pub linger: Duration,
}

impl Default for Rules {
    fn default() -> Self {
        Self {
            key: embedded_key(),
            version: VERSION.into(),
            welcome: Duration::from_secs(120),
            probation: Duration::from_secs(10),
            ping: Duration::from_secs(5),
            silence: Duration::from_secs(30),
            hung: Duration::from_secs(3 * 60),
            replace: Duration::from_secs(60),
            release: Duration::from_secs(20),
            drain: Duration::from_secs(3600),
            force: Duration::from_secs(24 * 3600),
            retry_after: Duration::from_secs(10 * 60),
            linger: Duration::from_secs(30),
        }
    }
}

static RULES: OnceLock<Rules> = OnceLock::new();

pub fn rules() -> &'static Rules {
    RULES.get_or_init(Rules::default)
}

pub fn set_rules(r: Rules) {
    let _ = RULES.set(r);
}

/// Содержимое `update.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Journal {
    /// Загружена и проверена, испытание не закончено.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trial: Option<Trial>,
    /// Не прошла испытание. Засчитывается, когда ответит сервер: без него виновата сеть.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub returned: Option<Build>,
    /// Загружено, но до испытания или замены не дошло; сборка не виновата.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dropped: Option<String>,
    /// Принята, но обычным запуском с сервером ещё не связалась. Прежняя лежит в `<bin>.old`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fresh: Option<Trial>,
    /// Итог, который сервер ещё не получил.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report: Option<Report>,
    /// Засчитанные неудачи по SHA-256.
    #[serde(default)]
    pub failures: BTreeMap<String, Failure>,
}

/// Сообщение `error` серверу.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Report {
    pub code: String,
    pub reference: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Build {
    pub version: String,
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Trial {
    #[serde(flatten)]
    pub build: Build,
    /// Сколько раз испытание начиналось.
    pub starts: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Failure {
    pub version: String,
    pub count: u32,
    /// Секунды Unix.
    pub at: u64,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

impl Journal {
    fn count(&mut self, b: Build) -> u32 {
        while self.failures.len() >= MAX_KNOWN && !self.failures.contains_key(&b.sha256) {
            let oldest = self.failures.iter().min_by_key(|(_, f)| f.at);
            let Some(key) = oldest.map(|(k, _)| k.clone()) else {
                break;
            };
            self.failures.remove(&key);
        }
        let f = self.failures.entry(b.sha256).or_insert(Failure {
            version: b.version,
            count: 0,
            at: 0,
        });
        f.count = f.count.saturating_add(1);
        f.at = now();
        f.count
    }

    /// Засчитывает возврат и готовит сообщение серверу.
    fn settle(&mut self) {
        let mut report = |code: &str, reference| {
            self.report = Some(Report {
                code: code.into(),
                reference,
            });
        };
        if let Some(why) = self.dropped.take() {
            report("update_refused", why);
        }
        if let Some(b) = self.returned.take() {
            report("update_failed", b.version.clone());
            log!("версия {} не прошла испытание", b.version);
            self.count(b);
        }
    }

    /// Файлы уже заменены.
    fn accept(&mut self, t: Trial, place: &Place) {
        self.trial = None;
        self.failures.remove(&t.build.sha256);
        self.fresh = place.old_exe().exists().then_some(Trial {
            build: t.build,
            starts: 0,
        });
    }

    /// Можно ли ещё раз пробовать эту сборку.
    fn allows(&self, sha256: &str, retry_after: Duration) -> Result<(), &'static str> {
        let Some(f) = self.failures.get(sha256) else {
            return Ok(());
        };
        if f.count >= MAX_FAILURES {
            return Err("failed_3_times");
        }
        // Часы могли перевести назад: тогда срок неизвестен, а запрет мог бы стать вечным.
        let passed = now().checked_sub(f.at);
        if passed.is_some_and(|p| p < retry_after.as_secs()) {
            return Err("too_soon");
        }
        Ok(())
    }
}

/// Принимает предложения сервера. Есть только у установленного агента.
pub struct Updater {
    place: Place,
    data: Data,
    transfers: Arc<Transfers>,
    leaver: Leaver,
    busy: AtomicBool,
    /// Журнал пишут поток соединения и поток загрузки.
    journal: Mutex<()>,
    /// Итоги и отправлены ли они в нынешнее соединение.
    outbox: Mutex<Vec<(Report, bool)>>,
}

impl Updater {
    pub fn new(place: Place, data: Data, transfers: Arc<Transfers>, leaver: Leaver) -> Self {
        Self {
            place,
            data,
            transfers,
            leaver,
            busy: AtomicBool::new(false),
            journal: Mutex::default(),
            outbox: Mutex::default(),
        }
    }

    pub fn is_busy(&self) -> bool {
        self.busy.load(Ordering::Acquire)
    }

    fn edit<T>(&self, f: impl FnOnce(&mut Journal) -> T) -> io::Result<T> {
        let _one = self.journal.lock().unwrap_or_else(|e| e.into_inner());
        let mut j = self.data.journal();
        let r = f(&mut j);
        self.data.save_journal(&j)?;
        Ok(r)
    }

    fn outbox(&self) -> MutexGuard<'_, Vec<(Report, bool)>> {
        self.outbox.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn report(&self, code: &str, reference: impl Into<String>) {
        self.post(Report {
            code: code.into(),
            reference: reference.into(),
        });
        self.transfers.ask(Ask::Reports);
    }

    fn post(&self, r: Report) {
        let mut out = self.outbox();
        if !out.iter().any(|(have, is_sent)| *have == r && !is_sent) {
            if out.len() >= MAX_REPORTS {
                out.remove(0);
            }
            out.push((r, false));
        }
    }

    /// Что ещё не отправлено в это соединение.
    pub fn unsent(&self) -> Vec<Report> {
        let mut out = self.outbox();
        let new = out.iter_mut().filter(|(_, is_sent)| !is_sent);
        new.map(|(r, is_sent)| {
            *is_sent = true;
            r.clone()
        })
        .collect()
    }

    /// Сервер ответил на отправленное после этих сообщений, значит, получил и их.
    pub fn delivered(&self, list: &[Report]) {
        self.outbox().retain(|(r, _)| !list.contains(r));
        if self
            .data
            .journal()
            .report
            .is_some_and(|r| list.contains(&r))
        {
            if let Err(e) = self.edit(|j| j.report = None) {
                log!("update.json не записан: {e}");
            }
        }
    }

    /// Сервер ответил этой программе: `welcome` или отказом.
    pub fn settle(&self, welcome: bool) {
        let j = self.data.journal();
        let done = j.fresh.is_some() && welcome;
        if done {
            let _ = retry(|| fs::remove_file(self.place.old_exe()));
        }
        if done || j.returned.is_some() || j.dropped.is_some() {
            let edited = self.edit(|j| {
                if welcome {
                    j.fresh = None;
                }
                j.settle();
            });
            if let Err(e) = edited {
                log!("update.json не записан: {e}");
            }
        }
        // Итог берётся из прочитанного: на полном диске он в файл не попал.
        let mut j = j;
        j.settle();
        // Прошлое соединение могло оборваться раньше, чем итоги дошли.
        for (_, is_sent) in self.outbox().iter_mut() {
            *is_sent = false;
        }
        if let Some(r) = j.report {
            self.post(r);
        }
        if !self.outbox().is_empty() {
            self.transfers.ask(Ask::Reports);
        }
    }

    pub fn offer(self: &Arc<Self>, offer: SignedManifest) {
        if self.busy.swap(true, Ordering::AcqRel) {
            // Загруженное ждёт конца задач, и второе предложение не должно его стереть.
            let ready = self.leaver.is_leaving();
            return self.report("update_refused", if ready { "waiting" } else { "busy" });
        }
        let me = self.clone();
        let work = move || match me.prepare(&offer) {
            Ok(version) => {
                log!("обновление {version} загружено");
                me.leaver.leave();
            }
            Err((code, why)) => {
                log!("обновление отклонено: {why}");
                me.report("update_refused", code);
                me.busy.store(false, Ordering::Release);
            }
        };
        if thread::Builder::new().spawn(work).is_err() {
            self.busy.store(false, Ordering::Release);
        }
    }

    fn prepare(&self, offer: &SignedManifest) -> Result<String, (&'static str, String)> {
        let m = check(offer, rules())?;
        let allowed = self.data.journal().allows(&m.sha256, rules().retry_after);
        allowed.map_err(|code| (code, format!("эта сборка уже не прошла испытание: {code}")))?;
        let version = m.version.to_string();
        let path = self.place.new_exe();
        let fetch = || {
            let mut f = create_program(&path)?;
            self.transfers.fetch(&m.sha256, m.size, &mut f, || false)?;
            f.sync_all()?;
            drop(f);
            check_file(&path, &m.sha256)?;
            self.edit(|j| {
                j.trial = Some(Trial {
                    build: Build {
                        version: version.clone(),
                        sha256: m.sha256.clone(),
                    },
                    starts: 0,
                });
            })
        };
        fetch().map_err(|e| {
            let _ = fs::remove_file(&path);
            ("download", e.to_string())
        })?;
        Ok(version)
    }
}

fn check(offer: &SignedManifest, rules: &Rules) -> Result<Manifest, (&'static str, String)> {
    let bad = |e: Error| {
        let code = match e {
            Error::NoKey | Error::BadSignature => "bad_signature",
            _ => "bad_manifest",
        };
        (code, e.to_string())
    };
    // Исключения для неподписанного здесь нет.
    let signature = offer.signature.as_deref().unwrap_or("");
    let key = rules.key.ok_or_else(|| bad(Error::NoKey))?;
    let text = offer.manifest.as_bytes();
    let m = Manifest::open_with(&key, text, signature, Component::Agent, "agent").map_err(bad)?;
    m.check_target(host_target()).map_err(bad)?;
    let own: Result<Version, _> = rules.version.parse();
    if own.map_or(true, |own| m.version <= own) {
        let text = format!("версия {} не новее {}", m.version, rules.version);
        return Err(("not_newer", text));
    }
    Ok(m)
}

fn check_file(path: &Path, sha256: &str) -> io::Result<()> {
    if fs::metadata(path)?.len() > MAX_BINARY || sha256_hex(&fs::read(path)?) != sha256 {
        return Err(invalid("хеш программы не совпал"));
    }
    Ok(())
}

/// Новая программа могла разучиться работать службой, и заметить это некому, кроме неё самой.
/// Зовётся первым делом в обычном запуске: после трёх запусков без `welcome` ставит прежнюю.
static PUT_BACK: AtomicBool = AtomicBool::new(false);

pub fn was_put_back() -> bool {
    PUT_BACK.load(Ordering::Relaxed)
}

pub fn guard(place: &Place) {
    if !place.old_exe().exists() {
        return;
    }
    let Ok(data) = place.open() else {
        return;
    };
    let mut j = data.journal();
    // Второй запуск рядом с работающим агентом не считается.
    let (Some(f), Ok(false)) = (&mut j.fresh, data.is_running()) else {
        return;
    };
    f.starts += 1;
    if f.starts > MAX_STARTS {
        if let Err(e) = service::put_back(place) {
            log!("прежняя программа не возвращена: {e}");
            return;
        }
        log!("новая программа не связалась с сервером за {MAX_STARTS} запуска, возвращена прежняя");
        j.returned = j.fresh.take().map(|f| f.build);
        PUT_BACK.store(true, Ordering::Relaxed);
    }
    save(&data, &j);
}

/// Остановка по просьбе системы не неудача.
pub fn stopped_normally(data: &Data) {
    let mut j = data.journal();
    if let Some(f) = j.fresh.as_mut().filter(|f| f.starts > 0) {
        f.starts = 0;
        save(data, &j);
    }
}

/// Автозапуску всегда должно быть что запускать.
fn ensure_program(place: &Place) -> bool {
    let exe = place.exe();
    exe.exists()
        || [place.old_exe(), place.new_exe()]
            .iter()
            .any(|from| from.exists() && retry(|| fs::rename(from, &exe)).is_ok())
}

/// Разбирает, на чём прервалось прошлое обновление. `Some`: испытание надо начать или повторить.
pub fn recover(place: &Place, data: &Data) -> Option<Trial> {
    if !ensure_program(place) {
        log!("нет файла {}", place.exe().display());
        return None;
    }
    let mut j = data.journal();
    if j.fresh.is_some() && !place.old_exe().exists() {
        j.fresh = None;
        save(data, &j);
    }
    if let Some(t) = j.trial.take() {
        let version = log::clean(&t.build.version, 64);
        if check_file(&place.exe(), &t.build.sha256).is_ok() {
            // Питание пропало между заменой файлов и записью об успехе.
            log!("обновление до {version} завершено");
            j.accept(t, place);
        } else if let Err(e) = check_file(&place.new_exe(), &t.build.sha256) {
            log!("обновление {version} отброшено: {e}");
            j.dropped = Some("download".into());
        } else if t.starts >= MAX_STARTS {
            log!("обновление {version} отброшено: испытание прерывалось {MAX_STARTS} раза");
            j.returned = Some(t.build);
        } else {
            return Some(t);
        }
        save(data, &j);
    }
    // Прежний процесс Windows отпускает свой файл, только когда выйдет.
    let old = j.fresh.is_none().then(|| place.old_exe());
    for path in [Some(place.new_exe()), old].into_iter().flatten() {
        match retry(|| fs::remove_file(&path)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => log!("{}: {e}", path.display()),
            _ => {}
        }
    }
    None
}

fn save(data: &Data, j: &Journal) {
    if let Err(e) = data.save_journal(j) {
        log!("update.json не записан: {e}");
    }
}

/// Чем закончилось испытание.
pub enum Outcome {
    Stopped,
    /// Испытуемый получил `core.uninstall`.
    Uninstall,
    /// На месте прежней программы стоит новая, пора запустить её.
    Replaced,
    /// Продолжает работать прежняя.
    Returned,
}

struct Trainee {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: Receiver<&'static str>,
}

impl Trainee {
    fn start(exe: &Path) -> io::Result<Self> {
        let mut c = Command::new(exe);
        c.arg("-trial").stdin(Stdio::piped()).stdout(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
            c.stderr(Stdio::null()).creation_flags(CREATE_NO_WINDOW);
        }
        #[cfg(unix)]
        service::default_signals(&mut c);
        let mut child = spawn(&mut c)?;
        let stdin = child.stdin.take();
        let (tx, lines) = sync_channel(MAX_WORDS);
        if let Some(out) = child.stdout.take() {
            let read = move || {
                let mut out = BufReader::new(out);
                let (mut line, mut is_start) = (Vec::new(), true);
                loop {
                    line.clear();
                    // Слова короткие, длинная строка читается кусками и пропускается.
                    let mut part = io::Read::take(&mut out, 64);
                    if !part.read_until(b'\n', &mut line).is_ok_and(|n| n > 0) {
                        return;
                    }
                    let is_end = line.ends_with(b"\n");
                    let text = std::str::from_utf8(&line).unwrap_or("").trim();
                    let word = WORDS.into_iter().find(|w| *w == text);
                    // Посторонний вывод отбрасывается здесь: ни память, ни сроки он не займёт.
                    if let Some(w) = word.filter(|_| is_start && is_end) {
                        if tx.send(w).is_err() {
                            return;
                        }
                    }
                    is_start = is_end;
                }
            };
            thread::Builder::new().spawn(read)?;
        }
        let mut t = Self {
            child,
            stdin,
            lines,
        };
        t.say(PROTO);
        Ok(t)
    }

    /// Накопившиеся слова; первого ждёт не больше `TICK`.
    fn words(&self) -> Vec<&'static str> {
        match self.lines.recv_timeout(TICK) {
            Ok(w) => [w]
                .into_iter()
                .chain(self.lines.try_iter().take(MAX_WORDS))
                .collect(),
            Err(RecvTimeoutError::Timeout) => Vec::new(),
            Err(RecvTimeoutError::Disconnected) => {
                thread::sleep(TICK);
                Vec::new()
            }
        }
    }

    fn has_exited(&mut self) -> bool {
        !matches!(self.child.try_wait(), Ok(None))
    }

    fn say(&mut self, word: &str) {
        if let Some(i) = &mut self.stdin {
            let _ = writeln!(i, "{word}").and_then(|()| i.flush());
        }
    }
}

/// Пока другой поток запускал процесс, тот на миг унаследовал открытый на запись файл.
fn spawn(c: &mut Command) -> io::Result<Child> {
    let until = Instant::now() + Duration::from_secs(2);
    loop {
        match c.spawn() {
            Err(e) if e.kind() == io::ErrorKind::ExecutableFileBusy && Instant::now() < until => {
                thread::sleep(TICK);
            }
            r => return r,
        }
    }
}

/// Без присмотра испытуемый не остаётся.
impl Drop for Trainee {
    fn drop(&mut self) {
        self.stdin = None;
        let until = Instant::now() + LEAVE;
        while !self.has_exited() {
            if Instant::now() > until {
                log!("новая программа не вышла сама");
                let _ = self.child.kill();
                let _ = self.child.wait();
                return;
            }
            thread::sleep(Duration::from_millis(20));
        }
    }
}

pub fn watch(place: &Place, data: &Data, mut trial: Trial, stop: &Stopper) -> Outcome {
    let version = log::clean(&trial.build.version, 64);
    trial.starts += 1;
    let mut j = data.journal();
    j.trial = Some(trial.clone());
    save(data, &j);
    log!("испытание версии {version}");
    let end = observe(place, stop, || {
        let mut j = data.journal();
        j.accept(trial.clone(), place);
        save(data, &j);
        log!("версия {version} принята");
    });
    let (why, at_fault) = match end {
        Ok(outcome) => return outcome,
        Err(Failed::Program(why)) => (why, true),
        Err(Failed::Replace(e)) => (format!("файл не заменён: {e}"), false),
    };
    log!("версия {version} не принята: {why}; работает прежняя");
    let mut j = data.journal();
    j.trial = None;
    if at_fault {
        j.returned = Some(trial.build);
    } else {
        j.dropped = Some("replace".into());
    }
    save(data, &j);
    if ensure_program(place) {
        let _ = retry(|| fs::remove_file(place.new_exe()));
    }
    Outcome::Returned
}

enum Failed {
    Program(String),
    /// Программа годная, но на место не встала.
    Replace(io::Error),
}

/// `Err`: новая программа не подошла, и её процесса уже нет.
fn observe(place: &Place, stop: &Stopper, accepted: impl FnOnce()) -> Result<Outcome, Failed> {
    let rules = rules();
    let fail = |why: String| Err(Failed::Program(why));
    let mut t = match Trainee::start(&place.new_exe()) {
        Ok(t) => t,
        Err(e) => return fail(format!("не запускается: {e}")),
    };
    let mut deadline = Instant::now() + rules.welcome;
    let mut online: Option<Instant> = None;
    let mut pongs = 0;
    let mut accepted = Some(accepted);
    let mut uninstall = false;
    let mut replacing: Option<Instant> = None;
    let (mut heard, mut pass) = (Instant::now(), Instant::now());
    loop {
        // Компьютер спал: испытуемый в этом не виноват.
        let slept = pass.elapsed();
        pass = Instant::now();
        if slept > Duration::from_secs(10) {
            deadline += slept;
            heard = pass;
        }
        // Выход проверяется до чтения: последние слова уже в канале.
        let exited = t.has_exited();
        for w in t.words() {
            heard = Instant::now();
            match w {
                "online" => (online, pongs) = (Some(heard), 0),
                "pong" => pongs += 1,
                "offline" => online = None,
                _ => uninstall = true,
            }
        }
        if uninstall && exited {
            return Ok(Outcome::Uninstall);
        }
        if stop.is_set() {
            return Ok(Outcome::Stopped);
        }
        if exited {
            if accepted.is_none() {
                return Ok(Outcome::Replaced);
            }
            let status = t.child.wait().map_or(String::new(), |s| s.to_string());
            return fail(format!("программа завершилась ({status})"));
        }
        let quiet = heard.elapsed();
        if accepted.is_none() || uninstall {
            if quiet >= rules.hung {
                log!("новая программа зависла");
                let _ = t.child.kill();
            }
            continue;
        }
        let stable = |since: Instant| since.elapsed() >= rules.probation && pongs >= PONGS;
        if online.is_some_and(stable) {
            match service::replace_program(place) {
                Ok(()) => {
                    if let Some(f) = accepted.take() {
                        f();
                    }
                    t.say("finish");
                }
                Err(e) => {
                    let since = *replacing.get_or_insert_with(|| {
                        log!("файл пока не заменить: {e}");
                        Instant::now()
                    });
                    if since.elapsed() >= rules.replace {
                        return Err(Failed::Replace(e));
                    }
                }
            }
            continue;
        }
        if online.is_some() && quiet >= rules.silence {
            return fail(format!("молчит {} с", quiet.as_secs()));
        }
        // Связь могла появиться в последний миг, ей нужно время проявить себя.
        let end = if online.is_some() {
            deadline + rules.silence
        } else {
            deadline
        };
        if Instant::now() >= end {
            return fail(format!("нет связи {} с", rules.welcome.as_secs()));
        }
    }
}

/// Работа испытуемого, `-trial`.
pub fn run_trial() -> io::Result<()> {
    let exe = std::env::current_exe()?;
    let dir = exe.parent().ok_or_else(|| invalid("нет каталога"))?;
    let place = Place::read(dir)?;
    if !same_file(&exe, &place.new_exe()) {
        return Err(invalid("этот режим только для обновления"));
    }
    #[cfg(windows)]
    log::to_file(Data::log_path(&place.data));
    setup::mark_tasks(&place);
    // Блокировку данных держит прежняя программа.
    let mut agent = Agent::new(place.open()?)?;
    agent.set_installed(None);
    say(PROTO);
    agent.on_link = Some(say);
    let (stopper, leaver) = (agent.stopper(), agent.leaver());
    thread::Builder::new().spawn(move || {
        let mut line = String::new();
        while io::stdin().read_line(&mut line).is_ok_and(|n| n > 0) {
            if line.trim() == "finish" {
                leaver.leave();
            }
            line.clear();
        }
        stopper.stop();
        // Прежняя программа могла пропасть, и добить зависшее некому.
        thread::sleep(LEAVE);
        std::process::exit(1);
    })?;
    log!("homectl-agent {}, испытание", rules().version);
    if agent.run() == Exit::Uninstall {
        say("uninstall");
    }
    Ok(())
}

fn say(word: &str) {
    let mut out = io::stdout().lock();
    let _ = writeln!(out, "{word}").and_then(|()| out.flush());
}

#[cfg(test)]
mod tests {
    use super::*;
    use homectl_manifest::{public_key, sign};
    use serde_json::json;

    const SECRET: [u8; 32] = [7; 32];

    fn rules() -> Rules {
        Rules {
            key: Some(public_key(&SECRET)),
            version: "0.5.0".into(),
            ..Rules::default()
        }
    }

    fn offer(change: impl FnOnce(&mut serde_json::Value)) -> SignedManifest {
        let mut m = json!({
            "component": "agent", "name": "agent", "version": "0.6.0",
            "target": host_target(), "size": 10, "sha256": "a".repeat(64),
        });
        change(&mut m);
        let manifest = m.to_string();
        SignedManifest {
            signature: Some(sign(&SECRET, manifest.as_bytes())),
            manifest,
        }
    }

    fn code(o: &SignedManifest) -> &'static str {
        check(o, &rules()).map_or_else(|e| e.0, |_| "ok")
    }

    #[test]
    fn offers_are_checked() {
        assert_eq!(code(&offer(|_| {})), "ok");
        for v in ["0.5.0", "0.4.9"] {
            assert_eq!(code(&offer(|m| m["version"] = json!(v))), "not_newer");
        }
        let target = if cfg!(windows) {
            "x86_64-unknown-linux-musl"
        } else {
            "x86_64-pc-windows-gnu"
        };
        assert_eq!(
            code(&offer(|m| m["target"] = json!(target))),
            "bad_manifest"
        );
        // Подписанный модуль обновлением агента быть не может.
        let module = offer(|m| {
            m["component"] = json!("module");
            m["name"] = json!("exec");
            m["api"] = json!(1);
            m["actions"] = json!([{"name": "run"}]);
        });
        assert_eq!(code(&module), "bad_manifest");
        let mut o = offer(|_| {});
        o.signature = None;
        assert_eq!(code(&o), "bad_signature");
        let mut o = offer(|_| {});
        o.manifest = o.manifest.replace("0.6.0", "0.7.0");
        assert_eq!(code(&o), "bad_signature");
        let no_key = Rules {
            key: None,
            ..rules()
        };
        assert_eq!(
            check(&offer(|_| {}), &no_key).unwrap_err().0,
            "bad_signature"
        );
    }

    #[test]
    fn failures_limit_retries() {
        let build = |s: &str| Build {
            version: "1.0.0".into(),
            sha256: s.into(),
        };
        let (wait, none) = (Duration::from_secs(600), Duration::ZERO);
        let mut j = Journal::default();
        assert_eq!(j.allows("a", wait), Ok(()));
        j.count(build("a"));
        assert_eq!(j.allows("a", wait), Err("too_soon"));
        assert_eq!(j.allows("a", none), Ok(()));
        assert_eq!(j.allows("b", wait), Ok(()));
        // Часы перевели назад.
        j.failures.get_mut("a").unwrap().at = now() + 10_000;
        assert_eq!(j.allows("a", wait), Ok(()));
        j.count(build("a"));
        assert_eq!(j.count(build("a")), 3);
        assert_eq!(j.allows("a", none), Err("failed_3_times"));
        j.failures.get_mut("a").unwrap().at = now() + 1;
        for i in 0..100 {
            j.count(build(&i.to_string()));
        }
        assert!(j.failures.len() <= MAX_KNOWN && j.failures.contains_key("a"));
    }
}
