//! Манифест модуля и агента: разбор, подпись, сверка бинарника. Формат: docs/plugins.md.
//!
//! Недоверенный манифест открывает [`Manifest::open`]: подпись по исходным байтам, разбор и
//! ожидаемые `component` и `name`. Дальше [`Manifest::check_target`] и [`Manifest::check_binary`].
//! [`Manifest::parse`] без подписи нужен только для неподписанных модулей.

mod sign;
mod target;
mod version;

pub use sign::{embedded_key, sha256_hex, verify_signature, verify_signature_with, SIGN_PREFIX};
#[cfg(any(test, feature = "sign"))]
pub use sign::{public_key, sign};
pub use target::{host_target, target_matches};
pub use version::Version;

use homectl_proto::valid_module_name;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{collections::HashSet, fmt, io::Read};

/// Версия API модулей, известная этой сборке.
pub const API: u32 = 1;
pub const MAX_MANIFEST: usize = 16 * 1024;
pub const MAX_BINARY: u64 = 64 * 1024 * 1024;
const MAX_ACTIONS: usize = 64;
const MAX_ARGS: usize = 32;
const MAX_TITLE: usize = 200;
const MAX_SHOW: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// Не JSON, нет поля или неизвестное значение.
    Parse(String),
    /// Поле не прошло проверку.
    Invalid(&'static str),
    /// Модуль собран для более нового API.
    ApiTooNew(u32),
    /// В сборке нет ключа подписи.
    NoKey,
    BadSignature,
    /// Подписан другой компонент: чужой настоящий манифест подставлен в операцию.
    WrongIdentity,
    WrongTarget,
    WrongSize,
    WrongHash,
    Io(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Parse(e) => write!(f, "манифест не разобран: {e}"),
            Error::Invalid(what) => write!(f, "манифест неверен: {what}"),
            Error::ApiTooNew(n) => write!(f, "модулю нужен api {n}, известен {API}"),
            Error::NoKey => f.write_str("в сборке нет ключа подписи"),
            Error::BadSignature => f.write_str("подпись неверна"),
            Error::WrongIdentity => f.write_str("манифест другого компонента"),
            Error::WrongTarget => f.write_str("бинарник для другой платформы"),
            Error::WrongSize => f.write_str("размер бинарника не совпадает с манифестом"),
            Error::WrongHash => f.write_str("SHA-256 бинарника не совпадает с манифестом"),
            Error::Io(e) => write!(f, "ошибка чтения: {e}"),
        }
    }
}

impl std::error::Error for Error {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Component {
    Agent,
    Module,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Input {
    File,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Channel {
    #[default]
    Main,
    Dedicated,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArgType {
    String,
    Int,
    Bool,
    StringMap,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Arg {
    pub name: String,
    #[serde(rename = "type")]
    pub kind: ArgType,
    #[serde(default)]
    pub required: bool,
    #[serde(default)]
    pub title: String,
    /// Значение не хранится и не показывается никому, кроме владельца в запросе подтверждения.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub secret: bool,
    /// Поля, которые видны внутри скрытого значения.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub show: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Action {
    pub name: String,
    #[serde(default)]
    pub title: String,
    #[serde(default = "yes")]
    pub dangerous: bool,
    #[serde(default)]
    pub interactive: bool,
    /// Чем открывать интерактивное действие вместо терминала. Строка, а не перечисление:
    /// незнакомое значение не должно отвергать весь манифест.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live: Option<String>,
    #[serde(default)]
    pub input: Option<Input>,
    #[serde(default)]
    pub channel: Channel,
    #[serde(default)]
    pub args: Vec<Arg>,
}

fn yes() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Manifest {
    pub component: Component,
    pub name: String,
    pub version: Version,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api: Option<u32>,
    pub target: String,
    pub size: u64,
    pub sha256: String,
    #[serde(default)]
    pub title: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub actions: Vec<Action>,
}

fn valid_ident(s: &str) -> bool {
    s.len() <= 32
        && s.starts_with(|c: char| c.is_ascii_lowercase())
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

fn valid_title(s: &str) -> bool {
    s.chars().count() <= MAX_TITLE && !s.chars().any(char::is_control)
}

fn ensure(ok: bool, what: &'static str) -> Result<(), Error> {
    ok.then_some(()).ok_or(Error::Invalid(what))
}

impl Manifest {
    /// Проверяет подпись вшитым ключом, разбирает и сверяет, что это ожидаемый компонент.
    pub fn open(
        manifest: &[u8],
        signature_b64: &str,
        component: Component,
        name: &str,
    ) -> Result<Self, Error> {
        let key = embedded_key().ok_or(Error::NoKey)?;
        Self::open_with(&key, manifest, signature_b64, component, name)
    }

    /// То же с явным ключом, для тестов и `homectl-sign`.
    pub fn open_with(
        key: &[u8; 32],
        manifest: &[u8],
        signature_b64: &str,
        component: Component,
        name: &str,
    ) -> Result<Self, Error> {
        verify_signature_with(key, manifest, signature_b64)?;
        let m = Self::parse(manifest)?;
        m.check_identity(component, name)?;
        Ok(m)
    }

    /// Неподписанные модули проходят эту проверку отдельно, после [`Manifest::parse`].
    pub fn check_identity(&self, component: Component, name: &str) -> Result<(), Error> {
        if self.component == component && self.name == name {
            Ok(())
        } else {
            Err(Error::WrongIdentity)
        }
    }

    pub fn parse(bytes: &[u8]) -> Result<Self, Error> {
        ensure(bytes.len() <= MAX_MANIFEST, "слишком длинный")?;
        // Сначала только api: в новом формате остальное может не разобраться,
        // а причина отказа должна быть понятной.
        #[derive(Deserialize)]
        struct Probe {
            component: Component,
            #[serde(default)]
            api: Option<u32>,
        }
        let parse_err = |e: serde_json::Error| Error::Parse(e.to_string());
        let probe: Probe = serde_json::from_slice(bytes).map_err(parse_err)?;
        if probe.component == Component::Module {
            match probe.api {
                Some(api) if api > API => return Err(Error::ApiTooNew(api)),
                Some(1..) => {}
                _ => return Err(Error::Invalid("api")),
            }
        }
        let m: Manifest = serde_json::from_slice(bytes).map_err(parse_err)?;
        m.validate()?;
        Ok(m)
    }

    fn validate(&self) -> Result<(), Error> {
        match self.component {
            Component::Agent => {
                ensure(self.name == "agent", "name")?;
                ensure(self.actions.is_empty(), "actions у агента")?;
            }
            Component::Module => {
                ensure(valid_module_name(&self.name), "name")?;
                ensure(!self.actions.is_empty(), "нет actions")?;
            }
        }
        ensure(target::valid(&self.target), "target")?;
        ensure((1..=MAX_BINARY).contains(&self.size), "size")?;
        ensure(
            self.sha256.len() == 64
                && self
                    .sha256
                    .bytes()
                    .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
            "sha256",
        )?;
        ensure(valid_title(&self.title), "title")?;
        ensure(self.actions.len() <= MAX_ACTIONS, "слишком много actions")?;
        let mut names = HashSet::new();
        for a in &self.actions {
            ensure(valid_ident(&a.name), "имя действия")?;
            ensure(names.insert(&a.name), "действие повторяется")?;
            ensure(valid_title(&a.title), "title действия")?;
            ensure(a.args.len() <= MAX_ARGS, "слишком много args")?;
            if let Some(live) = &a.live {
                ensure(a.interactive && valid_ident(live), "live")?;
            }
            let mut args = HashSet::new();
            for arg in &a.args {
                ensure(valid_ident(&arg.name), "имя аргумента")?;
                ensure(args.insert(&arg.name), "аргумент повторяется")?;
                ensure(valid_title(&arg.title), "title аргумента")?;
                let shown = arg.show.is_empty()
                    || (arg.secret
                        && arg.kind == ArgType::String
                        && arg.show.len() <= MAX_SHOW
                        && arg.show.iter().all(|f| valid_ident(f)));
                ensure(shown, "show")?;
            }
        }
        Ok(())
    }

    pub fn action(&self, name: &str) -> Option<&Action> {
        self.actions.iter().find(|a| a.name == name)
    }

    /// Все действия неподписанного модуля опасны, что бы он сам о них ни писал.
    pub fn mark_unsigned(&mut self) {
        for a in &mut self.actions {
            a.dangerous = true;
        }
    }

    pub fn check_target(&self, host: &str) -> Result<(), Error> {
        if target_matches(&self.target, host) {
            Ok(())
        } else {
            Err(Error::WrongTarget)
        }
    }

    /// Сверяет размер и SHA-256. Читает не больше `size + 1` байт.
    pub fn check_binary(&self, binary: impl Read) -> Result<(), Error> {
        let mut binary = binary.take(self.size.saturating_add(1));
        let mut hash = Sha256::new();
        let mut buf = vec![0; 64 * 1024];
        let mut size = 0u64;
        loop {
            match binary.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    size += n as u64;
                    hash.update(&buf[..n]);
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(Error::Io(e.to_string())),
            }
        }
        if size != self.size {
            return Err(Error::WrongSize);
        }
        if sign::hex(&hash.finalize()) != self.sha256 {
            return Err(Error::WrongHash);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
