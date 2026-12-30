//! Файл установщика: программа агента как есть, за ней настройки подключения.
//!
//! `[программа][JSON][u32 LE длина JSON][8 байт MAGIC]`. Описание: docs/design.md, «Установщик».

use crate::tail::{pack, unpack};
pub use crate::tail::{MAX_JSON, MAX_TAIL};
use serde::{Deserialize, Serialize};

pub const MAGIC: &[u8; 8] = b"HCSETUP1";

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct Setup {
    /// Адреса в том же виде, что в строке подключения.
    pub e: Vec<Endpoint>,
    /// Приглашение. Без него машину подключает владелец по коду.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub t: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Endpoint {
    pub u: String,
    pub k: String,
    pub p: u32,
}

/// Хвост, который дописывают к программе. `None`: настройки слишком большие.
pub fn encode(setup: &Setup) -> Option<Vec<u8>> {
    pack(MAGIC, setup)
}

/// Настройки из конца файла и длина хвоста, который надо отрезать, чтобы получить программу.
/// `Ok(None)`: обычная программа. `Err`: метка есть, но содержимое испорчено.
pub fn decode(tail: &[u8]) -> Result<Option<(Setup, usize)>, &'static str> {
    unpack(MAGIC, tail).map_err(|()| "настройки в файле установщика испорчены")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup(url: String) -> Setup {
        let e = Endpoint {
            u: url,
            k: "a2V5".into(),
            p: 10,
        };
        Setup {
            e: vec![e],
            t: Some("t".into()),
        }
    }

    #[test]
    fn round_trip_leaves_the_program() {
        let s = setup("wss://node.example.com/agent".into());
        let mut file = b"MZ program".to_vec();
        let program = file.len();
        file.extend(encode(&s).unwrap());
        let (got, cut) = decode(&file).unwrap().unwrap();
        assert!(got == s);
        assert_eq!(file.len() - cut, program);
    }

    #[test]
    fn plain_and_broken_files() {
        assert!(decode(b"MZ program").unwrap().is_none());
        assert!(decode(b"").unwrap().is_none());
        assert!(decode(MAGIC).is_err());
        let huge = [b"{}".as_slice(), &u32::MAX.to_le_bytes(), MAGIC].concat();
        assert!(decode(&huge).is_err());
        let junk = [b"{]".as_slice(), &2u32.to_le_bytes(), MAGIC].concat();
        assert!(decode(&junk).is_err());
        assert!(encode(&setup("x".repeat(MAX_JSON))).is_none());
    }
}
