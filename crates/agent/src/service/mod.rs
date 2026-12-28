//! Автозапуск: служба Windows или systemd, у обычного пользователя реестр или `systemd --user`.

#[cfg_attr(windows, path = "windows.rs")]
#[cfg_attr(unix, path = "linux.rs")]
mod imp;

pub use imp::*;
