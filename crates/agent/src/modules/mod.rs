//! Реестр модулей: встроенный `core` и внешние из каталога `modules`.

mod core;
mod external;
mod installed;
mod launch;
mod pipe;
mod store;
mod tree;
mod user;
mod wol;

use crate::{
    log,
    net::Notifier,
    state::{Config, Data},
    transfer::Transfers,
};
use homectl_proto::{msg::ModuleInfo, Module, ModuleEvent, Task, TaskError, TaskHandle};
use installed::Installed;
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::SyncSender,
        Arc, Mutex, MutexGuard, RwLock, RwLockReadGuard,
    },
    thread,
    time::{Duration, Instant},
};

pub(crate) fn fail(code: &str, message: impl Into<String>) -> TaskError {
    TaskError {
        code: code.into(),
        message: message.into(),
    }
}

/// Можно ли выполнять действия от имени этого пользователя.
pub(crate) fn check_run_user(name: &str) -> std::io::Result<()> {
    if user::User::find(Some(name))?.is_none() {
        return Err(crate::invalid(format!("run_user: {name} не подходит")));
    }
    Ok(())
}

#[cfg(unix)]
pub(crate) fn home(user: &str) -> Option<PathBuf> {
    let user = user::User::find(Some(user)).ok()??;
    Some(user.home().into())
}

/// `run_user` нужен только службе Linux.
pub(crate) fn has_user(run_user: Option<&str>) -> bool {
    !crate::sysinfo::privileged() || user::User::find(run_user).is_ok_and(|u| u.is_some())
}

/// `thread::spawn` паникует, если поток создать нельзя.
fn spawn(name: &str, f: impl FnOnce() + Send + 'static) -> std::io::Result<()> {
    let b = thread::Builder::new().name(name.into());
    b.stack_size(256 * 1024).spawn(f).map(drop)
}

/// Что сделать агенту, когда ответ на задачу уйдёт.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum After {
    Uninstall,
    /// Новые адреса уже в конфиге.
    Reconfigure,
    /// Выйти, как только не останется задач: готово обновление.
    Leave,
}

/// Просит агента выйти без потери задач.
pub struct Leaver(Arc<Shared>);

impl Leaver {
    pub fn leave(&self) {
        self.0.leave().get_or_insert_with(Instant::now);
        self.0.notifier.wake();
    }

    pub fn is_leaving(&self) -> bool {
        self.0.leave().is_some()
    }
}

/// Общее для реестра и `core`: установленные модули и локальные запреты.
struct Shared {
    dir: PathBuf,
    data: Data,
    /// Запущен службой или автозапуском, а не `-run`.
    is_installed: AtomicBool,
    after: Mutex<Option<After>>,
    /// Отдельно от `after`: смена адресов не должна отменить обновление.
    leave: Mutex<Option<Instant>>,
    disabled: Vec<String>,
    allow_unsigned: bool,
    run_user: Option<String>,
    notifier: Arc<Notifier>,
    transfers: Arc<Transfers>,
    installed: RwLock<BTreeMap<String, Arc<Installed>>>,
    ending: Arc<external::Ending>,
}

impl Shared {
    fn leave(&self) -> MutexGuard<'_, Option<Instant>> {
        self.leave.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn is_disabled(&self, name: &str) -> bool {
        self.disabled.iter().any(|d| d == name)
    }

    fn installed(&self) -> RwLockReadGuard<'_, BTreeMap<String, Arc<Installed>>> {
        self.installed.read().unwrap_or_else(|e| e.into_inner())
    }

    /// Меняет запись только одного модуля: остальные могут ставиться в это же время.
    fn set(&self, name: &str, m: Option<Installed>) {
        let mut list = self.installed.write().unwrap_or_else(|e| e.into_inner());
        match m {
            Some(m) => list.insert(name.into(), Arc::new(m)),
            None => list.remove(name),
        };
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
        data: &Data,
        config: &Config,
        notifier: &Arc<Notifier>,
        transfers: &Arc<Transfers>,
    ) -> Self {
        let shared = Arc::new(Shared {
            dir: data.modules(),
            data: data.clone(),
            is_installed: AtomicBool::new(false),
            after: Mutex::default(),
            leave: Mutex::default(),
            disabled: config.disabled_modules.clone(),
            allow_unsigned: config.allow_unsigned_modules,
            run_user: config.run_user.clone(),
            notifier: notifier.clone(),
            transfers: transfers.clone(),
            installed: RwLock::default(),
            ending: Arc::default(),
        });
        store::recover(&shared.dir);
        for name in installed::names(&shared.dir) {
            match Installed::open(&shared.dir.join(&name), &name) {
                Ok(m) => shared.set(&name, Some(m)),
                Err(e) => log!("модуль {name} пропущен: {e}"),
            }
        }
        let core = core::Core::new(shared.clone());
        Self { shared, core }
    }

    pub fn set_installed(&self) {
        self.shared.is_installed.store(true, Ordering::Relaxed);
    }

    pub fn after(&self) -> Option<After> {
        let first = *self.shared.after.lock().unwrap_or_else(|e| e.into_inner());
        first.or_else(|| {
            let leave = self.shared.leave().is_some();
            leave.then_some(After::Leave)
        })
    }

    /// Сколько уже ждёт обновление.
    pub fn leaving_for(&self) -> Option<Duration> {
        self.shared.leave().map(|t| t.elapsed())
    }

    pub fn leaver(&self) -> Leaver {
        Leaver(self.shared.clone())
    }

    pub fn take_after(&self) -> Option<After> {
        let mut a = self.shared.after.lock().unwrap_or_else(|e| e.into_inner());
        a.take()
            .or_else(|| self.shared.leave().take().map(|_| After::Leave))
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

    /// Есть ли от чьего имени выполнять `run_as=user`.
    pub fn has_user(&self) -> bool {
        has_user(self.shared.run_user.as_deref())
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
        let (notifier, run_user) = (s.notifier.clone(), s.run_user.clone());
        external::External::new(m, notifier, run_user, s.ending.clone()).start(task, out)
    }

    /// Ждёт, пока оборванные задачи приберут за собой.
    pub fn finish(&self) {
        self.shared.ending.wait();
    }
}
