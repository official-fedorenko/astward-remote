//! Файлы агента: ключ, конфиг, состояние для `-status`.

use crate::{
    access::{self, Access},
    endpoint::{self, Endpoint},
    invalid, log,
    update::Journal,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use homectl_manifest::{sha256_hex, Version};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::Mutex,
};

pub const KEY: &str = "agent.key";
const CONFIG: &str = "config.json";
const STATUS: &str = "status.json";
const LOCK: &str = "agent.lock";
const VERSIONS: &str = "versions.json";
const UPDATE: &str = "update.json";

/// Модули ставятся параллельно, а файл версий один.
static VERSIONS_LOCK: Mutex<()> = Mutex::new(());
/// Конфиг меняют поток соединения и задачи `core`.
static CONFIG_LOCK: Mutex<()> = Mutex::new(());

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub endpoints: Vec<Endpoint>,
    #[serde(default)]
    pub disabled_modules: Vec<String>,
    #[serde(default)]
    pub allow_unsigned_modules: bool,
    /// Пользователь Linux для `run_as=user` у службы.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_user: Option<String>,
    /// Прежние адреса, пока новые из `core.reconfigure` не дали `welcome`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_endpoints: Option<Vec<Endpoint>>,
    /// Живёт только до первого `welcome`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enroll_token: Option<String>,
    /// SHA-256 последнего токена: повторный запуск с той же строкой не меняет ключ.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enrolled_with: Option<String>,
    /// Поля следующих этапов (`mdns`, `service_name`...) не должны теряться при записи.
    #[serde(flatten)]
    pub other: Map<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Status {
    /// `connecting`, `online`, `offline`, `rejected`.
    pub state: String,
    pub endpoint: String,
    pub detail: String,
    /// Секунды Unix.
    pub since: u64,
}

/// Машина, от которой остались ключ и настройки.
pub struct Known {
    pub key: [u8; 32],
    pub config: Config,
}

/// Каталог данных агента.
#[derive(Clone)]
pub struct Data {
    dir: PathBuf,
    modules: PathBuf,
}

impl Data {
    /// Всё в одном каталоге.
    pub fn open(dir: PathBuf) -> io::Result<Self> {
        Self::open_at(&dir, Access::Private, &dir, Access::Private)
    }

    pub fn open_at(
        dir: &Path,
        access: Access,
        program: &Path,
        program_access: Access,
    ) -> io::Result<Self> {
        access::create_dir(dir, access)?;
        let d = Self::peek(dir, program);
        // Подложенное, пока каталог был открыт, закрытие каталога не обезвредит.
        if d.modules().exists() {
            access::check(&d.modules(), program_access)?;
        }
        // Конфиг правит и человек, а редактор мог создать файл заново с обычными правами:
        // из-за этого машина не должна пропасть. Прочитанный чужими ключ так не исправить.
        #[cfg(unix)]
        access::hide(&dir.join(CONFIG))?;
        for name in [KEY, CONFIG] {
            if dir.join(name).exists() {
                access::check_secret(&dir.join(name), access)?;
            }
        }
        Ok(d)
    }

    /// Только читать: ничего не создаёт и не проверяет.
    pub fn peek(dir: &Path, program: &Path) -> Self {
        Self {
            dir: dir.into(),
            modules: program.join("modules"),
        }
    }

    /// Каталог для запуска от пользователя.
    pub fn user_dir(name: &str) -> io::Result<PathBuf> {
        #[cfg(windows)]
        let dir = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
        #[cfg(not(windows))]
        let dir = std::env::var_os("HOME").map(|h| Path::new(&h).join(".local/share"));
        dir.filter(|d| d.is_absolute())
            .map(|d| d.join(name))
            .ok_or_else(|| invalid("каталог данных неизвестен, задайте --data"))
    }

    pub fn log_path(dir: &Path) -> PathBuf {
        dir.join("agent.log")
    }

    /// Всё, что агент создаёт в каталоге данных: удаление не трогает чужого.
    pub fn files(dir: &Path) -> Vec<PathBuf> {
        let names = [KEY, CONFIG, STATUS, VERSIONS, UPDATE];
        let tmp = names.iter().map(|n| dir.join(format!("{n}.tmp")));
        let logs = [Self::log_path(dir), dir.join("agent.old")];
        let names = names.iter().chain(&[LOCK]).map(|n| dir.join(n));
        names.chain(tmp).chain(logs).collect()
    }

    pub fn path(&self) -> &Path {
        &self.dir
    }

    pub fn modules(&self) -> PathBuf {
        self.modules.clone()
    }

    /// Второй агент с тем же ключом отбирал бы соединение у первого. `None`: уже запущен.
    pub fn lock(&self) -> io::Result<Option<File>> {
        let f = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.dir.join(LOCK))?;
        match lock::try_lock(&f) {
            Ok(()) => Ok(Some(f)),
            Err(fs::TryLockError::WouldBlock) => Ok(None),
            Err(fs::TryLockError::Error(e)) => Err(e),
        }
    }

    /// Как `lock`, но ничего не создаёт.
    pub fn is_running(&self) -> io::Result<bool> {
        match File::open(self.dir.join(LOCK)) {
            Ok(f) => match lock::try_lock_shared(&f) {
                Ok(()) => Ok(false),
                Err(fs::TryLockError::WouldBlock) => Ok(true),
                Err(fs::TryLockError::Error(e)) => Err(e),
            },
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Ключ машины; создаётся при первом запуске. Испорченный не заменяется молча.
    pub fn key(&self) -> io::Result<[u8; 32]> {
        match read_small(&self.dir.join(KEY)) {
            Ok(text) => {
                endpoint::decode_key(&text).ok_or_else(|| invalid("файл agent.key испорчен"))
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => self.new_key(),
            Err(e) => Err(e),
        }
    }

    /// Целые ключ и адреса сервера. Ничего не создаёт.
    pub fn known(&self) -> Option<Known> {
        let key = endpoint::decode_key(&read_small(&self.dir.join(KEY)).ok()?)?;
        let config = self.config().ok()?;
        endpoint::check(&config.endpoints).ok()?;
        Some(Known { key, config })
    }

    fn new_key(&self) -> io::Result<[u8; 32]> {
        let pair = homectl_noise::generate_keypair().map_err(io::Error::other)?;
        self.write(KEY, STANDARD.encode(pair.private).as_bytes())?;
        Ok(pair.private)
    }

    pub fn config(&self) -> io::Result<Config> {
        match read_small(&self.dir.join(CONFIG)) {
            Ok(text) => serde_json::from_str(&text)
                .map_err(|e| invalid(format!("config.json: строка {}", e.line()))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Config::default()),
            Err(e) => Err(e),
        }
    }

    pub fn save_config(&self, c: &Config) -> io::Result<()> {
        self.write(CONFIG, &serde_json::to_vec_pretty(c)?)
    }

    /// Стирает использованный токен. Конфиг читается заново: пока агент ждал связи,
    /// владелец мог его поправить.
    pub fn forget_token(&self) -> io::Result<()> {
        self.edit_config(|c| c.enroll_token = None)
    }

    /// Чтение, правка и запись без чужих правок между ними.
    pub fn edit_config(&self, f: impl FnOnce(&mut Config)) -> io::Result<()> {
        let _one = CONFIG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut c = self.config()?;
        f(&mut c);
        self.save_config(&c)
    }

    pub fn config_sha256(&self) -> String {
        fs::read(self.dir.join(CONFIG)).map_or(String::new(), |b| sha256_hex(&b))
    }

    /// Новая регистрация: новый ключ, адреса и токен. Локальные запреты сохраняются.
    /// `false`: эта строка уже использована, ничего не изменилось.
    pub fn register(&self, connect: &str) -> io::Result<bool> {
        let (endpoints, token) = endpoint::parse_connect(connect)?;
        let mut config = self.config()?;
        let mark = Some(sha256_hex(token.as_bytes()));
        if config.enrolled_with == mark {
            return Ok(false);
        }
        self.new_key()?;
        config.endpoints = endpoints;
        config.previous_endpoints = None;
        config.enroll_token = Some(token);
        config.enrolled_with = mark;
        self.save_config(&config)?;
        Ok(true)
    }

    /// Машина, которую сервер уже знает: токен ей не нужен. Локальные запреты сохраняются.
    pub fn adopt(&self, key: &[u8; 32], endpoints: &[Endpoint]) -> io::Result<()> {
        self.write(KEY, STANDARD.encode(key).as_bytes())?;
        self.edit_config(|c| {
            c.endpoints = endpoints.into();
            c.previous_endpoints = None;
            c.enroll_token = None;
            c.enrolled_with = None;
        })
    }

    /// Наибольшие ставившиеся версии модулей. Испорченный файл это отказ, а не «ограничений нет».
    fn versions(&self) -> io::Result<BTreeMap<String, String>> {
        match read_small(&self.dir.join(VERSIONS)) {
            Ok(text) => Ok(serde_json::from_str(&text)?),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(BTreeMap::new()),
            Err(e) => Err(e),
        }
    }

    pub fn top_version(&self, module: &str) -> io::Result<Option<Version>> {
        let v = self.versions()?;
        let parse = |t: &String| t.parse().map_err(|_| invalid(format!("версия {module}")));
        v.get(module).map(parse).transpose()
    }

    pub fn raise_version(&self, module: &str, version: &Version) -> io::Result<()> {
        let _one = VERSIONS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if self.top_version(module)?.is_some_and(|top| top >= *version) {
            return Ok(());
        }
        let mut v = self.versions()?;
        v.insert(module.into(), version.to_string());
        self.write(VERSIONS, &serde_json::to_vec_pretty(&v)?)
    }

    /// Ход обновления. Испорченный файл не должен мешать агенту работать.
    pub fn journal(&self) -> Journal {
        let read = || -> io::Result<Journal> {
            Ok(serde_json::from_str(&read_small(&self.dir.join(UPDATE))?)?)
        };
        read().unwrap_or_else(|e| {
            if e.kind() != io::ErrorKind::NotFound {
                log!("update.json: {e}");
            }
            Journal::default()
        })
    }

    pub fn save_journal(&self, j: &Journal) -> io::Result<()> {
        self.write(UPDATE, &serde_json::to_vec_pretty(j)?)
    }

    pub fn forget_journal(&self) {
        let _ = fs::remove_file(self.dir.join(UPDATE));
    }

    pub fn status(&self) -> Option<Status> {
        serde_json::from_str(&read_small(&self.dir.join(STATUS)).ok()?).ok()
    }

    pub fn save_status(&self, s: &Status) -> io::Result<()> {
        // Без fsync: пишется при каждом обрыве, а потерять его не жалко.
        write_file(&self.dir, STATUS, &serde_json::to_vec(s)?, false)
    }

    pub fn forget_status(&self) {
        let _ = fs::remove_file(self.dir.join(STATUS));
    }

    fn write(&self, name: &str, bytes: &[u8]) -> io::Result<()> {
        write_file(&self.dir, name, bytes, true)
    }
}

#[cfg(not(target_os = "android"))]
mod lock {
    use std::fs::{File, TryLockError};

    pub fn try_lock(f: &File) -> Result<(), TryLockError> {
        f.try_lock()
    }

    pub fn try_lock_shared(f: &File) -> Result<(), TryLockError> {
        f.try_lock_shared()
    }
}

/// В std блокировка для Android может оказаться `Unsupported`, а `flock` там есть.
#[cfg(target_os = "android")]
mod lock {
    use std::{
        fs::{File, TryLockError},
        io,
        os::fd::AsRawFd,
    };

    fn flock(f: &File, how: libc::c_int) -> Result<(), TryLockError> {
        // SAFETY: дескриптор живёт весь вызов.
        if unsafe { libc::flock(f.as_raw_fd(), how | libc::LOCK_NB) } == 0 {
            return Ok(());
        }
        Err(match io::Error::last_os_error() {
            e if e.kind() == io::ErrorKind::WouldBlock => TryLockError::WouldBlock,
            e => TryLockError::Error(e),
        })
    }

    pub fn try_lock(f: &File) -> Result<(), TryLockError> {
        flock(f, libc::LOCK_EX)
    }

    pub fn try_lock_shared(f: &File) -> Result<(), TryLockError> {
        flock(f, libc::LOCK_SH)
    }
}

/// Доступен только владельцу. На диске всегда либо старое содержимое, либо новое целиком.
pub fn write_file(dir: &Path, name: &str, bytes: &[u8], sync: bool) -> io::Result<()> {
    let tmp = dir.join(format!("{name}.tmp"));
    let _ = fs::remove_file(&tmp);
    let mut open = OpenOptions::new();
    open.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut open, 0o600);
    let mut f = open.open(&tmp)?;
    f.write_all(bytes)?;
    if sync {
        f.sync_all()?;
    }
    drop(f);
    fs::rename(&tmp, dir.join(name))?;
    #[cfg(unix)]
    if sync {
        File::open(dir)?.sync_all()?;
    }
    Ok(())
}

pub fn read_small(path: &Path) -> io::Result<String> {
    const MAX: u64 = 64 * 1024;
    let mut text = String::new();
    File::open(path)?.take(MAX + 1).read_to_string(&mut text)?;
    if text.len() as u64 > MAX {
        return Err(invalid("файл слишком большой"));
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;

    /// Убирает каталог и при падении теста.
    struct Temp(Data);
    impl std::ops::Deref for Temp {
        type Target = Data;
        fn deref(&self) -> &Data {
            &self.0
        }
    }
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(self.path());
        }
    }

    fn temp(name: &str) -> Temp {
        let dir = std::env::temp_dir().join(format!("homectl-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        Temp(Data::open(dir).unwrap())
    }

    #[test]
    fn key_is_stable_and_private() {
        let d = temp("key");
        let key = d.key().unwrap();
        assert_eq!(d.key().unwrap(), key);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&d.path().join(KEY)), 0o600);
            assert_eq!(mode(d.path()), 0o700);
        }
        fs::write(d.path().join(KEY), "junk").unwrap();
        assert!(d.key().is_err());
    }

    #[test]
    fn registration_keeps_local_policy() {
        let d = temp("reg");
        let old = d.key().unwrap();
        let local = r#"{"disabled_modules":["exec"],"mdns":true}"#;
        fs::write(d.path().join(CONFIG), local).unwrap();
        let key = STANDARD.encode([1; 32]);
        let json =
            format!(r#"{{"e":[{{"u":"ws://127.0.0.1/agent","k":"{key}","p":1}}],"t":"tok"}}"#);
        let s = format!("hc1.{}", URL_SAFE_NO_PAD.encode(json));
        assert!(d.register(&s).unwrap());
        let new = d.key().unwrap();
        assert_ne!(new, old);
        let c = d.config().unwrap();
        assert_eq!(c.disabled_modules, ["exec"]);
        assert_eq!(c.other["mdns"], true);
        assert_eq!(c.enroll_token.as_deref(), Some("tok"));
        assert!(!d.register(&s).unwrap());
        assert_eq!(d.key().unwrap(), new);
    }

    #[test]
    fn lock_is_exclusive() {
        let d = temp("lock");
        let first = d.lock().unwrap();
        assert!(first.is_some() && d.lock().unwrap().is_none());
        drop(first);
        assert!(d.lock().unwrap().is_some());
    }
}
