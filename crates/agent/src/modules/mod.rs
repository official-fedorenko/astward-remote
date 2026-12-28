//! Реестр модулей: встроенный `core` и внешние из каталога `modules`.

mod core;
mod external;
mod installed;
mod tree;

use crate::{log, net::Notifier, state::Config};
use homectl_proto::{msg::ModuleInfo, Module, ModuleEvent, Task, TaskError, TaskHandle};
use installed::Installed;
use std::{
    collections::BTreeMap,
    path::Path,
    sync::{mpsc::SyncSender, Arc},
};

pub(crate) fn fail(code: &str, message: impl Into<String>) -> TaskError {
    TaskError {
        code: code.into(),
        message: message.into(),
    }
}

pub struct Registry {
    modules: BTreeMap<String, Box<dyn Module>>,
    installed: BTreeMap<String, Arc<Installed>>,
    /// Модули, которым локально запрещено работать, и причина.
    denied: BTreeMap<String, &'static str>,
    disabled: Vec<String>,
}

impl Registry {
    pub fn load(dir: &Path, config: &Config, notifier: &Arc<Notifier>) -> Self {
        let mut r = Self {
            modules: BTreeMap::new(),
            installed: BTreeMap::new(),
            denied: BTreeMap::new(),
            disabled: config.disabled_modules.clone(),
        };
        r.modules.insert("core".into(), Box::new(core::Core));
        for name in installed::names(dir) {
            let found = match Installed::open(&dir.join(&name), &name) {
                Ok(m) => Arc::new(m),
                Err(e) => {
                    log!("модуль {name} пропущен: {e}");
                    continue;
                }
            };
            if r.is_disabled(&name) {
                r.denied
                    .insert(name.clone(), "модуль отключён на этой машине");
            } else if !found.signed && !config.allow_unsigned_modules {
                r.denied
                    .insert(name.clone(), "неподписанные модули запрещены");
            } else {
                let module = external::External::new(found.clone(), notifier.clone());
                r.modules.insert(name.clone(), Box::new(module));
            }
            r.installed.insert(name, found);
        }
        r
    }

    fn is_disabled(&self, name: &str) -> bool {
        self.disabled.iter().any(|d| d == name)
    }

    pub fn infos(&self) -> Vec<ModuleInfo> {
        let info = |(name, m): (&String, &Arc<Installed>)| ModuleInfo {
            name: name.clone(),
            version: m.manifest.version.to_string(),
            sha256: m.manifest.sha256.clone(),
            signed: m.signed,
            disabled: self.is_disabled(name),
        };
        self.installed.iter().map(info).collect()
    }

    pub fn manifest(&self, name: &str) -> Option<(String, Option<String>)> {
        let m = self.installed.get(name)?;
        Some((m.text.clone(), m.signature.clone()))
    }

    pub fn start(
        &self,
        module: &str,
        task: Task,
        out: SyncSender<ModuleEvent>,
    ) -> Result<Box<dyn TaskHandle>, TaskError> {
        // Локальный запрет бывает и на отдельное действие ядра, например `core.wol`.
        if self.is_disabled(module) || self.is_disabled(&format!("{module}.{}", task.action)) {
            return Err(fail("denied_by_local_policy", "отключено на этой машине"));
        }
        if let Some(reason) = self.denied.get(module) {
            return Err(fail("denied_by_local_policy", *reason));
        }
        match self.modules.get(module) {
            Some(m) => m.start(task, out),
            None => Err(fail("unknown_module", log::clean(module, 64))),
        }
    }
}
