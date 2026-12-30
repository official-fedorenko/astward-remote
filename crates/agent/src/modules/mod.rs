//! Реестр модулей: встроенный `core` и внешние из каталога `modules`.

mod core;
mod external;
pub(crate) mod installed;
mod launch;
mod pipe;
mod store;
mod tree;
mod user;
mod wol;

use crate::{
    embed::Builtin,
    log,
    net::Notifier,
    state::{Config, Data},
    transfer::Transfers,
};
use homectl_proto::{msg::ModuleInfo, Module, ModuleEvent, RunAs, Task, TaskError, TaskHandle};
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
    /// Есть у агента внутри приложения: каталога модулей у него нет.
    builtin: Option<Vec<Builtin>>,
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
        builtin: Option<Vec<Builtin>>,
    ) -> Self {
        let is_embedded = builtin.is_some();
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
            builtin,
        });
        let names = if is_embedded {
            Vec::new()
        } else {
            store::recover(&shared.dir);
            installed::names(&shared.dir)
        };
        for name in names {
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
        let builtin = self.builtin().iter();
        let builtin = builtin.map(|b| b.info(self.shared.is_disabled(&b.manifest.name)));
        let installed = self.shared.installed();
        builtin.chain(installed.iter().map(info)).collect()
    }

    fn builtin(&self) -> &[Builtin] {
        self.shared.builtin.as_deref().unwrap_or_default()
    }

    fn find_builtin(&self, name: &str) -> Option<&Builtin> {
        self.builtin().iter().find(|b| b.manifest.name == name)
    }

    pub fn manifest(&self, name: &str) -> Option<(String, Option<String>)> {
        if let Some(b) = self.find_builtin(name) {
            return Some((b.text.clone(), b.signature.clone()));
        }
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
        if let Some(b) = self.find_builtin(module) {
            return start_builtin(b, task, out, s.notifier.clone());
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

fn start_builtin(
    b: &Builtin,
    task: Task,
    out: SyncSender<ModuleEvent>,
    notifier: Arc<Notifier>,
) -> Result<Box<dyn TaskHandle>, TaskError> {
    if b.manifest.action(&task.action).is_none() {
        return Err(fail("unknown_action", log::clean(&task.action, 64)));
    }
    if matches!(task.run_as, RunAs::System) && !crate::sysinfo::privileged() {
        return Err(fail("no_privilege", "агент запущен без прав"));
    }
    let args =
        serde_json::from_str(&task.args_json).map_err(|_| fail("bad_args", "args не разобраны"))?;
    let run = b.run.clone();
    core::in_thread("module", task.id, out, notifier, move |_| {
        run(&task.action, &args)
    })
}
