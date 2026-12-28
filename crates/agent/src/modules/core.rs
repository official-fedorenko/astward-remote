//! Встроенный модуль. Действия (`wol`, `module_install`...) появятся на этапе 4.

use super::fail;
use homectl_proto::{Module, ModuleEvent, Task, TaskError, TaskHandle};
use std::sync::mpsc::SyncSender;

pub struct Core;

impl Module for Core {
    fn name(&self) -> &str {
        "core"
    }

    fn start(
        &self,
        task: Task,
        _out: SyncSender<ModuleEvent>,
    ) -> Result<Box<dyn TaskHandle>, TaskError> {
        Err(fail(
            "unknown_action",
            format!("core.{}", crate::log::clean(&task.action, 64)),
        ))
    }
}
