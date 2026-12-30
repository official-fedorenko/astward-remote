//! Встроенный модуль `core` (docs/protocol.md, раздел 8).

use super::{fail, spawn, store, wol, After, Shared};
use crate::{
    endpoint::{self, Endpoint},
    log,
    net::Notifier,
};
use homectl_proto::{Module, ModuleEvent, Task, TaskError, TaskHandle};
use serde_json::Value;
use std::{
    io,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::SyncSender,
        Arc,
    },
};

pub struct Core(Arc<Shared>);

impl Core {
    pub fn new(shared: Arc<Shared>) -> Self {
        Self(shared)
    }
}

type Action = fn(&Shared, &Value, &Cancelled) -> Result<Value, TaskError>;

#[derive(Clone, Default)]
pub struct Cancelled(Arc<AtomicBool>);

impl Cancelled {
    pub fn is_set(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

/// Входа у действий ядра нет, есть только отмена.
struct Handle(Cancelled);

impl TaskHandle for Handle {
    fn input(&mut self, _: &[u8]) -> io::Result<()> {
        Err(io::ErrorKind::BrokenPipe.into())
    }
    fn close_input(&mut self) {}
    fn credit(&mut self, _: u8, _: u64) {}
    fn event(&mut self, _: &str, _: &str) -> io::Result<()> {
        Ok(())
    }
    fn cancel(&mut self) {
        self.0 .0.store(true, Ordering::SeqCst);
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.cancel();
    }
}

impl Module for Core {
    fn name(&self) -> &str {
        "core"
    }

    fn start(
        &self,
        task: Task,
        out: SyncSender<ModuleEvent>,
    ) -> Result<Box<dyn TaskHandle>, TaskError> {
        let action: Action = match task.action.as_str() {
            "module_install" | "module_remove" | "uninstall" if self.0.builtin.is_some() => {
                embedded
            }
            "module_install" => store::install,
            "module_remove" => store::remove,
            "wol" => wol::wake,
            "uninstall" => uninstall,
            "reconfigure" => reconfigure,
            other => {
                let name = log::clean(other, 64);
                return Err(fail("unknown_action", format!("core.{name}")));
            }
        };
        let args: Value = serde_json::from_str(&task.args_json)
            .map_err(|_| fail("bad_args", "args не разобраны"))?;
        let shared = self.0.clone();
        let run = move |flag: &Cancelled| action(&shared, &args, flag);
        in_thread("core", task.id, out, self.0.notifier.clone(), run)
    }
}

/// Действие без входа и вывода, только с результатом.
pub fn in_thread(
    name: &str,
    id: u64,
    out: SyncSender<ModuleEvent>,
    notifier: Arc<Notifier>,
    run: impl FnOnce(&Cancelled) -> Result<Value, TaskError> + Send + 'static,
) -> Result<Box<dyn TaskHandle>, TaskError> {
    let cancelled = Cancelled::default();
    let flag = cancelled.clone();
    spawn(name, move || {
        let result = run(&flag).map(|v| (0, (!v.is_null()).then(|| v.to_string())));
        let _ = out.send(ModuleEvent::Done { id, result });
        notifier.wake();
    })
    .map_err(|e| fail("internal", e.to_string()))?;
    Ok(Box::new(Handle(cancelled)))
}

fn embedded(_: &Shared, _: &Value, _: &Cancelled) -> Result<Value, TaskError> {
    let text = "модули телефона встроены в приложение и обновляются вместе с ним; \
                удалить приложение можно только на самом телефоне";
    Err(fail("denied_by_local_policy", text))
}

fn uninstall(s: &Shared, _: &Value, _: &Cancelled) -> Result<Value, TaskError> {
    if !s.is_installed.load(Ordering::Relaxed) {
        return Err(fail("internal", "агент запущен вручную, а не установлен"));
    }
    then(s, After::Uninstall);
    Ok(Value::Null)
}

/// Проверяет и сохраняет адреса; испытывает их и при неудаче возвращает прежние `runner`.
fn reconfigure(s: &Shared, args: &Value, _: &Cancelled) -> Result<Value, TaskError> {
    let bad = |e: String| fail("bad_args", e);
    let list: Vec<Endpoint> = serde_json::from_value(args["endpoints"].clone())
        .map_err(|_| bad("нужны endpoints: url, key и priority".into()))?;
    endpoint::check(&list).map_err(|e| bad(e.to_string()))?;
    let save = s.data.edit_config(|c| {
        let old = std::mem::replace(&mut c.endpoints, list);
        // Вторая задача подряд: проверенные адреса те, что были до первой.
        c.previous_endpoints.get_or_insert(old);
    });
    save.map_err(|e| fail("internal", e.to_string()))?;
    then(s, After::Reconfigure);
    Ok(Value::Null)
}

fn then(s: &Shared, a: After) {
    *s.after.lock().unwrap_or_else(|e| e.into_inner()) = Some(a);
}
