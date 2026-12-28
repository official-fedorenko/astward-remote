//! Реестр модулей: встроенный `core` и внешние из каталога `modules`.

mod core;
mod external;
mod installed;
mod store;
mod tree;
mod wol;

use crate::{log, net::Notifier, state::Config, transfer::Transfers};
use homectl_proto::{msg::ModuleInfo, Module, ModuleEvent, Task, TaskError, TaskHandle};
use installed::Installed;
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{mpsc::SyncSender, Arc, RwLock, RwLockReadGuard},
    thread,
};

pub(crate) fn fail(code: &str, message: impl Into<String>) -> TaskError {
    TaskError {
        code: code.into(),
        message: message.into(),
    }
}

/// `thread::spawn` паникует, если поток создать нельзя.
fn spawn(name: &str, f: impl FnOnce() + Send + 'static) -> std::io::Result<()> {
    let b = thread::Builder::new().name(name.into());
    b.stack_size(256 * 1024).spawn(f).map(drop)
}

/// Общее для реестра и `core`: установленные модули и локальные запреты.
struct Shared {
    dir: PathBuf,
    disabled: Vec<String>,
    allow_unsigned: bool,
    notifier: Arc<Notifier>,
    transfers: Arc<Transfers>,
    installed: RwLock<BTreeMap<String, Arc<Installed>>>,
}

impl Shared {
    fn is_disabled(&self, name: &str) -> bool {
        self.disabled.iter().any(|d| d == name)
    }

    fn installed(&self) -> RwLockReadGuard<'_, BTreeMap<String, Arc<Installed>>> {
        self.installed.read().unwrap_or_else(|e| e.into_inner())
    }

    fn rescan(&self) {
        let mut found = BTreeMap::new();
        for name in installed::names(&self.dir) {
            match Installed::open(&self.dir.join(&name), &name) {
                Ok(m) => {
                    found.insert(name, Arc::new(m));
                }
                Err(e) => log!("модуль {name} пропущен: {e}"),
            }
        }
        *self.installed.write().unwrap_or_else(|e| e.into_inner()) = found;
    }

    /// Локальный запрет сервер переопределить не может.
    fn check_policy(&self, name: &str, signed: bool) -> Result<(), TaskError> {
        let reason = if self.is_disabled(name) {
            "модуль отключён на этой машине"
        } else if !signed && !self.allow_unsigned {
            "неподписанные модули запрещены"
        } else {
            return Ok(());
        };
        Err(fail("denied_by_local_policy", reason))
    }
}

pub struct Registry {
    shared: Arc<Shared>,
    core: core::Core,
}

impl Registry {
    pub fn load(
        dir: PathBuf,
        config: &Config,
        notifier: &Arc<Notifier>,
        transfers: &Arc<Transfers>,
    ) -> Self {
        let shared = Arc::new(Shared {
            dir,
            disabled: config.disabled_modules.clone(),
            allow_unsigned: config.allow_unsigned_modules,
            notifier: notifier.clone(),
            transfers: transfers.clone(),
            installed: RwLock::default(),
        });
        store::recover(&shared.dir);
        shared.rescan();
        let core = core::Core::new(shared.clone());
        Self { shared, core }
    }

    pub fn infos(&self) -> Vec<ModuleInfo> {
        let info = |(name, m): (&String, &Arc<Installed>)| ModuleInfo {
            name: name.clone(),
            version: m.manifest.version.to_string(),
            sha256: m.manifest.sha256.clone(),
            signed: m.signed,
            disabled: self.shared.is_disabled(name),
        };
        self.shared.installed().iter().map(info).collect()
    }

    pub fn manifest(&self, name: &str) -> Option<(String, Option<String>)> {
        let installed = self.shared.installed();
        let m = installed.get(name)?;
        Some((m.text.clone(), m.signature.clone()))
    }

    pub fn start(
        &self,
        module: &str,
        task: Task,
        out: SyncSender<ModuleEvent>,
    ) -> Result<Box<dyn TaskHandle>, TaskError> {
        let s = &self.shared;
        // Запрет бывает и на отдельное действие, например `core.wol`.
        if s.is_disabled(module) || s.is_disabled(&format!("{module}.{}", task.action)) {
            return Err(fail("denied_by_local_policy", "отключено на этой машине"));
        }
        if module == self.core.name() {
            return self.core.start(task, out);
        }
        let found = s.installed().get(module).cloned();
        let Some(m) = found else {
            return Err(fail("unknown_module", log::clean(module, 64)));
        };
        s.check_policy(module, m.signed)?;
        external::External::new(m, s.notifier.clone()).start(task, out)
    }
}
