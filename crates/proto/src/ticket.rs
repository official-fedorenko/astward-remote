//! Файл подключения нейросети: клиент `homectl`, за ним адрес панели и одноразовый код.
//! Описание: docs/connect.md.

pub use crate::tail::MAX_TAIL;
use crate::tail::{pack, unpack};
use serde::{Deserialize, Serialize};

pub const MAGIC: &[u8; 8] = b"HCCONN01";

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct Ticket {
    /// Адрес панели.
    pub u: String,
    /// Одноразовый код.
    pub c: String,
}

/// `None`: данные слишком большие.
pub fn encode(ticket: &Ticket) -> Option<Vec<u8>> {
    pack(MAGIC, ticket)
}

/// То же, что `setup::decode`.
pub fn decode(tail: &[u8]) -> Result<Option<(Ticket, usize)>, &'static str> {
    unpack(MAGIC, tail).map_err(|()| "данные подключения в файле испорчены")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let t = Ticket {
            u: "https://panel.example.com".into(),
            c: "code".into(),
        };
        let mut file = b"MZ program".to_vec();
        file.extend(encode(&t).unwrap());
        let (got, cut) = decode(&file).unwrap().unwrap();
        assert!(got == t && file.len() - cut == 10);
        assert!(crate::setup::decode(&file).unwrap().is_none());
        assert!(decode(b"MZ program").unwrap().is_none());
        assert!(decode(MAGIC).is_err());
    }
}
