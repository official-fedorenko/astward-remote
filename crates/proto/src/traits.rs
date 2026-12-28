//! Зафиксированные интерфейсы (docs/protocol.md, раздел 12).

use std::{io, time::Duration};

/// Канал сообщений. Noise работает поверх него,
/// поэтому замена транспорта не затрагивает аутентификацию.
pub trait Transport: Send {
    fn send(&mut self, msg: &[u8]) -> io::Result<()>;
    /// Ok(None) — за это время ничего не пришло.
    fn recv(&mut self, wait: Duration) -> io::Result<Option<Vec<u8>>>;
    fn close(&mut self);
}

pub trait Module: Send + Sync {
    fn name(&self) -> &str;
    fn start(
        &self,
        task: Task,
        out: std::sync::mpsc::SyncSender<ModuleEvent>,
    ) -> Result<Box<dyn TaskHandle>, TaskError>;
}

pub trait TaskHandle: Send {
    fn input(&mut self, data: &[u8]) -> io::Result<()>;
    fn close_input(&mut self);
    fn event(&mut self, name: &str, data: &str) -> io::Result<()>;
    fn cancel(&mut self);
}

pub enum RunAs {
    User,
    System,
}

pub struct Task {
    pub id: u64,
    pub action: String,
    pub args_json: String,
    pub timeout: Option<Duration>,
    pub run_as: RunAs,
}

pub struct TaskError {
    pub code: &'static str,
    pub message: String,
}

pub enum ModuleEvent {
    Data {
        id: u64,
        stream: u8,
        bytes: Vec<u8>,
    },
    Event {
        id: u64,
        name: String,
        data_json: String,
    },
    Done {
        id: u64,
        result: Result<(i32, Option<String>), TaskError>,
    },
}
