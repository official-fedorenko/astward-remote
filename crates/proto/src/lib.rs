//! Общие типы протокола. Описание: docs/protocol.md.

pub mod apk;
pub mod frame;
pub mod msg;
pub mod setup;
mod tail;
pub mod ticket;
pub mod traits;

pub use frame::{Frame, FrameError};
pub use msg::{Control, ParseError};
pub use traits::{Module, ModuleEvent, RunAs, Task, TaskError, TaskHandle, Transport};

/// Версии протокола, которые понимает эта сборка.
pub const PROTO_MIN: u32 = 1;
pub const PROTO_MAX: u32 = 1;

// Замороженное ядро: эти значения не меняются ни в одной версии.
pub const NOISE_PATTERN: &str = "Noise_IK_25519_ChaChaPoly_BLAKE2s";
pub const NOISE_PROLOGUE: &[u8] = b"homectl-noise-1";

pub const HEARTBEAT_MIN_S: u64 = 25;
pub const HEARTBEAT_MAX_S: u64 = 30;
pub const DEAD_AFTER_S: u64 = 70;
pub const INITIAL_WINDOW: u64 = 256 * 1024;

/// Старшая общая версия для диапазона клиента и диапазона сервера.
pub fn negotiate(client: (u32, u32), server: (u32, u32)) -> Option<u32> {
    let high = client.1.min(server.1);
    let low = client.0.max(server.0);
    (low <= high).then_some(high)
}

/// Имя модуля: годится как имя каталога на любой ОС.
pub fn valid_module_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 32
        && name != "core"
        && !name.starts_with('-')
        && !windows_device(name)
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// `con`, `com1` и подобные имена Windows не даёт использовать как каталоги.
fn windows_device(name: &str) -> bool {
    matches!(name, "con" | "prn" | "aux" | "nul")
        || (name.len() == 4
            && (name.starts_with("com") || name.starts_with("lpt"))
            && name.as_bytes()[3].is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_negotiation() {
        assert_eq!(negotiate((1, 1), (1, 1)), Some(1));
        assert_eq!(negotiate((1, 3), (2, 4)), Some(3));
        assert_eq!(negotiate((1, 1), (2, 3)), None);
    }

    #[test]
    fn module_names() {
        assert!(valid_module_name("files"));
        for bad in ["", "core", "../x", "A", "a b", "con", "com1", "-x"] {
            assert!(!valid_module_name(bad), "{bad}");
        }
    }
}
