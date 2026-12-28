//! Обновление самого агента: загрузка, испытание новой программы, возврат прежней
//! (docs/protocol.md, разделы 9 и 13; docs/design.md, «Агент»).
//!
//! Автозапуск всегда ведёт на `<bin>`. Новая программа испытывается под именем `<bin>.new`
//! как дочерний процесс прежней: та держит блокировку данных, следит за испытанием и меняет
//! файлы местами только после успеха. Поэтому перезагрузка в любой момент возвращает
//! управление программе, которая заведомо работала.
//!
//! Разговор с испытуемым, строками: он пишет `online`, `offline`, `uninstall`; прежний пишет
//! `finish` (выйти, когда не останется задач), а закрытый stdin значит «выйти сейчас».
//! Новые версии должны понимать эти слова: прежней программой может быть любая старая.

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
        mpsc::{channel, Receiver, RecvTimeoutError},
        Arc, Mutex, OnceLock,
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

/// Правила обновления. Меняет их только тестовая программа, `examples/testagent.rs`.
pub struct Rules {
    pub key: Option<[u8; 32]>,
    pub version: String,
    /// За это время новая программа должна получить `welcome`.
    pub welcome: Duration,
    /// Столько соединение должно продержаться, чтобы испытание удалось.
    pub probation: Duration,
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
    /// Засчитанные неудачи по SHA-256.
    #[serde(default)]
    pub failures: BTreeMap<String, Failure>,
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

    fn report(&self, code: &'static str, reference: impl Into<String>) {
        self.transfers.ask(Ask::Error {
            code,
            reference: reference.into(),
        });
    }

    /// Прежняя программа после возврата дождалась ответа сервера.
    pub fn settle(&self) {
        let Some(b) = self.data.journal().returned else {
            return;
        };
        let version = b.version.clone();
        let counted = self.edit(|j| j.returned.take().map(|b| j.count(b)));
        match counted {
            Ok(Some(n)) => log!("версия {version} не прошла испытание, неудача {n}"),
            Ok(None) => {}
            Err(e) => log!("update.json не записан: {e}"),
        }
        self.report("update_failed", version);
    }

    pub fn offer(self: &Arc<Self>, offer: SignedManifest) {
        if self.busy.swap(true, Ordering::AcqRel) {
            return self.report("update_refused", "busy");
        }
        let me = self.clone();
        let work = move || {
            match me.prepare(&offer) {
                Ok(version) => {
                    log!("обновление {version} загружено");
                    me.leaver.leave();
                }
                Err((code, why)) => {
                    log!("обновление отклонено: {why}");
                    me.report("update_refused", code);
                }
            }
            me.busy.store(false, Ordering::Release);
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

/// Разбирает, на чём прервалось прошлое обновление. `Some`: испытание надо начать или повторить.
pub fn recover(place: &Place, data: &Data) -> Option<Trial> {
    let mut j = data.journal();
    let trial = j.trial.take();
    if let Some(t) = &trial {
        let version = log::clean(&t.build.version, 64);
        if check_file(&place.exe(), &t.build.sha256).is_ok() {
            // Питание пропало между заменой файлов и записью об успехе.
            log!("обновление до {version} завершено");
            j.failures.remove(&t.build.sha256);
        } else if let Err(e) = check_file(&place.new_exe(), &t.build.sha256) {
            log!("обновление {version} отброшено: {e}");
        } else if t.starts >= MAX_STARTS {
            log!("обновление {version} отброшено: испытание прерывалось {MAX_STARTS} раза");
            j.returned = Some(t.build.clone());
        } else {
            return trial;
        }
        save(data, &j);
    }
    // Прежний процесс Windows отпускает свой файл, только когда выйдет.
    for path in [place.new_exe(), place.old_exe()] {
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
    lines: Receiver<String>,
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
        let (tx, lines) = channel();
        if let Some(out) = child.stdout.take() {
            // Слова короткие; длинная строка значит, что это не наш агент.
            let read = move || {
                let mut out = BufReader::new(out);
                let mut line = String::new();
                while io::Read::take(&mut out, 64)
                    .read_line(&mut line)
                    .is_ok_and(|n| n > 0)
                {
                    if tx.send(line.trim().to_owned()).is_err() {
                        return;
                    }
                    line.clear();
                }
            };
            thread::Builder::new().spawn(read)?;
        }
        Ok(Self {
            child,
            stdin,
            lines,
        })
    }

    /// Следующее слово; ждёт не больше `TICK`.
    fn word(&self) -> Option<String> {
        match self.lines.recv_timeout(TICK) {
            Ok(w) => Some(w),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => {
                thread::sleep(TICK);
                None
            }
        }
    }

    fn has_exited(&mut self) -> bool {
        !matches!(self.child.try_wait(), Ok(None))
    }

    fn finish(&mut self) {
        if let Some(i) = &mut self.stdin {
            let _ = i.write_all(b"finish\n").and_then(|()| i.flush());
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
        j.trial = None;
        j.failures.remove(&trial.build.sha256);
        save(data, &j);
        log!("версия {version} принята");
    });
    let why = match end {
        Ok(outcome) => return outcome,
        Err(why) => why,
    };
    log!("версия {version} не принята: {why}; работает прежняя");
    let mut j = data.journal();
    j.trial = None;
    j.returned = Some(trial.build);
    save(data, &j);
    let _ = retry(|| fs::remove_file(place.new_exe()));
    Outcome::Returned
}

/// `Err`: новая программа не подошла, и её процесса уже нет.
fn observe(place: &Place, stop: &Stopper, accepted: impl FnOnce()) -> Result<Outcome, String> {
    let rules = rules();
    let mut t = Trainee::start(&place.new_exe()).map_err(|e| format!("не запускается: {e}"))?;
    let deadline = Instant::now() + rules.welcome;
    let mut online: Option<Instant> = None;
    let mut accepted = Some(accepted);
    let mut uninstall = false;
    loop {
        // Выход проверяется до чтения: последние слова уже в канале.
        let exited = t.has_exited();
        while let Some(w) = t.word() {
            match w.as_str() {
                "online" => online = Some(Instant::now()),
                "offline" => online = None,
                "uninstall" => uninstall = true,
                _ => {}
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
            return Err(format!("программа завершилась ({status})"));
        }
        if accepted.is_none() || uninstall {
            continue;
        }
        match online {
            Some(since) if since.elapsed() >= rules.probation => {
                service::replace_program(place).map_err(|e| format!("файл не заменён: {e}"))?;
                if let Some(f) = accepted.take() {
                    f();
                }
                t.finish();
            }
            None if Instant::now() >= deadline => {
                return Err(format!("нет связи {} с", rules.welcome.as_secs()));
            }
            _ => {}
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
    agent.on_link = Some(|on| say(if on { "online" } else { "offline" }));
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
