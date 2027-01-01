//! Агент внутри другой программы: приложения для Android (docs/android.md).
//!
//! Скачать и запустить программу система там не даёт, поэтому модули встроены, а то, что агент
//! на компьютере узнаёт сам (имя, систему, версию), сообщает приложение.

use crate::{modules::installed::open_manifest, runner::common_hello, sysinfo};
use homectl_manifest::{host_target, Manifest};
use homectl_module_sdk::{Done, Fail, Inputs, Out, Task};
use homectl_proto::msg::{Hello, ModuleInfo};
use std::{collections::BTreeMap, io, sync::Arc};

/// Вместо сведений о машине из `sysinfo`.
pub struct Host {
    pub hostname: String,
    pub os: String,
    /// Версия приложения: обновляется оно, а не агент внутри него.
    pub version: String,
    /// Дополнение к `meta`; время работы и хеш конфига агент добавит сам.
    pub meta: BTreeMap<String, String>,
}

impl Host {
    pub(crate) fn hello(&self, config_sha256: String) -> Hello {
        let mut meta = self.meta.clone();
        let uptime = sysinfo::boottime().as_secs().to_string();
        meta.insert("uptime_s".into(), uptime);
        meta.insert("config_sha256".into(), config_sha256);
        // `net` пуст: MAC-адреса Android не даёт, а без них адреса серверу не нужны.
        Hello {
            agent_version: self.version.clone(),
            hostname: self.hostname.clone(),
            os: self.os.clone(),
            meta,
            ..common_hello()
        }
    }
}

/// То же, что у модуля в отдельной программе (`homectl_module_sdk::run`). Работает в своём
/// потоке. Убить его нельзя: после отмены он должен закончить сам.
pub type Run = dyn Fn(Task, Inputs, &Out) -> Result<Done, Fail> + Send + Sync;

/// Модуль, который живёт в самой программе.
pub struct Builtin {
    pub(crate) manifest: Manifest,
    pub(crate) signed: bool,
    pub(crate) text: String,
    pub(crate) signature: Option<String>,
    pub(crate) run: Arc<Run>,
}

impl Builtin {
    /// Подпись нужна серверу: без неё он считает действия опасными. Агент выполняет и
    /// неподписанный модуль: его код уже в этой программе.
    pub fn new(name: &str, text: &str, signature: Option<&str>, run: Arc<Run>) -> io::Result<Self> {
        let signature = signature.map(str::trim).filter(|s| !s.is_empty());
        let (manifest, signed) = open_manifest(text, signature, name)?;
        manifest
            .check_target(host_target())
            .map_err(|e| crate::invalid(e.to_string()))?;
        Ok(Self {
            manifest,
            signed,
            text: text.into(),
            signature: signature.map(Into::into),
            run,
        })
    }

    pub(crate) fn info(&self, disabled: bool) -> ModuleInfo {
        ModuleInfo {
            name: self.manifest.name.clone(),
            version: self.manifest.version.to_string(),
            sha256: self.manifest.sha256.clone(),
            signed: self.signed,
            disabled,
        }
    }
}

pub struct Embedded {
    pub host: Host,
    pub modules: Vec<Builtin>,
}
