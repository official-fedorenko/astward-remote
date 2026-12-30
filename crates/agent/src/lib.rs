//! Агент homectl: держит одно соединение с сервером и запускает модули. См. docs/design.md.

pub mod access;
pub mod cli;
pub mod embed;
pub mod endpoint;
pub mod installer;
pub mod link;
pub mod log;
pub mod modules;
pub mod net;
pub mod own;
pub mod place;
pub mod runner;
pub mod service;
pub mod session;
pub mod setup;
pub mod state;
pub mod sysinfo;
pub mod transfer;
pub mod update;
#[cfg(windows)]
pub mod win;
#[cfg(windows)]
pub mod window;

/// Название для людей. Имена служб, программ и каталогов остаются `homectl`.
pub const PRODUCT: &str = "Astward Remote";
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

pub(crate) fn invalid(text: impl Into<String>) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, text.into())
}
