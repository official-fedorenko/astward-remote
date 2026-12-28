//! Агент homectl: держит одно соединение с сервером и запускает модули. См. docs/design.md.

pub mod endpoint;
pub mod link;
pub mod log;
pub mod modules;
pub mod net;
pub mod runner;
pub mod session;
pub mod state;
pub mod sysinfo;
pub mod transfer;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

pub(crate) fn invalid(text: impl Into<String>) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, text.into())
}
