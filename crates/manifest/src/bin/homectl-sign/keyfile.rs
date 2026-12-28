//! Файл ключа, одна строка:
//! `homectl-key-1:argon2id:<КиБ>:<проходы>:<потоки>:<соль>:<nonce>:<шифртекст>` или
//! `homectl-key-1:plain:<ключ>`. Всё до шифртекста входит в проверяемые данные.

use argon2::{Algorithm, Argon2, Params, Version};
use base64::{engine::general_purpose::STANDARD, Engine};
use chacha20poly1305::{
    aead::{Aead, KeyInit, Payload},
    ChaCha20Poly1305,
};

const MAGIC: &str = "homectl-key-1";

#[derive(Clone, Copy)]
pub struct Cost {
    pub kib: u32,
    pub passes: u32,
    pub lanes: u32,
}

/// Вторая рекомендация RFC 9106.
pub const COST: Cost = Cost {
    kib: 64 * 1024,
    passes: 3,
    lanes: 4,
};

fn cipher(password: &str, salt: &[u8], cost: Cost) -> Result<ChaCha20Poly1305, String> {
    let params = Params::new(cost.kib, cost.passes, cost.lanes, Some(32))
        .map_err(|e| format!("параметры argon2: {e}"))?;
    let mut key = [0u8; 32];
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
        .hash_password_into(password.as_bytes(), salt, &mut key)
        .map_err(|e| format!("argon2: {e}"))?;
    Ok(ChaCha20Poly1305::new(&key.into()))
}

pub fn encode(secret: &[u8; 32], password: Option<&str>, cost: Cost) -> Result<String, String> {
    let Some(password) = password else {
        return Ok(format!("{MAGIC}:plain:{}\n", STANDARD.encode(secret)));
    };
    let mut salt = [0u8; 16];
    let mut nonce = [0u8; 12];
    getrandom::fill(&mut salt)
        .and_then(|()| getrandom::fill(&mut nonce))
        .map_err(|e| format!("нет случайных чисел: {e}"))?;
    let header = format!(
        "{MAGIC}:argon2id:{}:{}:{}:{}:{}",
        cost.kib,
        cost.passes,
        cost.lanes,
        STANDARD.encode(salt),
        STANDARD.encode(nonce)
    );
    let payload = Payload {
        msg: secret,
        aad: header.as_bytes(),
    };
    let sealed = cipher(password, &salt, cost)?
        .encrypt(&nonce.into(), payload)
        .map_err(|_| "ключ не зашифрован")?;
    Ok(format!("{header}:{}\n", STANDARD.encode(sealed)))
}

/// Пароль спрашивается, только если ключ зашифрован.
pub fn decode(
    text: &[u8],
    password: impl FnOnce() -> Result<String, String>,
) -> Result<[u8; 32], String> {
    const BAD: &str = "это не ключ подписи";
    let text = std::str::from_utf8(text).map_err(|_| BAD)?.trim_ascii();
    let bytes = |s: &str| STANDARD.decode(s).map_err(|_| BAD);
    let fields: Vec<&str> = text.split(':').collect();
    let secret = match fields[..] {
        [MAGIC, "plain", key] => bytes(key)?,
        [MAGIC, "argon2id", kib, passes, lanes, salt, nonce, sealed] => {
            let number = |s: &str, max: u32| match s.parse::<u32>() {
                Ok(n) if (1..=max).contains(&n) => Ok(n),
                _ => Err(BAD),
            };
            // Пределы: испорченный файл не должен занять всю память.
            let cost = Cost {
                kib: number(kib, 1024 * 1024)?,
                passes: number(passes, 64)?,
                lanes: number(lanes, 64)?,
            };
            let nonce: [u8; 12] = bytes(nonce)?.try_into().map_err(|_| BAD)?;
            let (salt, sealed) = (bytes(salt)?, bytes(sealed)?);
            let header = &text[..text.rfind(':').ok_or(BAD)?];
            let payload = Payload {
                msg: &sealed,
                aad: header.as_bytes(),
            };
            cipher(&password()?, &salt, cost)?
                .decrypt(&nonce.into(), payload)
                .map_err(|_| "неверный пароль или файл повреждён")?
        }
        _ => return Err(BAD.into()),
    };
    secret.try_into().map_err(|_| BAD.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHEAP: Cost = Cost {
        kib: 64,
        passes: 1,
        lanes: 1,
    };

    fn open(text: &str, password: &str) -> Result<[u8; 32], String> {
        decode(text.as_bytes(), || Ok(password.to_owned()))
    }

    #[test]
    fn round_trip_and_damage() {
        let secret = [9; 32];
        let text = encode(&secret, Some("пароль"), CHEAP).unwrap();
        assert!(!text.contains(&STANDARD.encode(secret)));
        assert_eq!(open(&text, "пароль"), Ok(secret));
        assert!(open(&text, "Пароль").is_err());
        assert!(open(&text, "").is_err());
        // Любой испорченный символ, включая параметры в заголовке.
        for i in 0..text.trim_end().len() {
            let mut t = text.clone().into_bytes();
            t[i] = if t[i] == b'2' { b'3' } else { b'2' };
            assert!(decode(&t, || Ok("пароль".into())).is_err(), "{i}");
        }
        let again = encode(&secret, Some("пароль"), CHEAP).unwrap();
        assert_ne!(text, again);
    }

    #[test]
    fn plain_does_not_ask() {
        let text = encode(&[9; 32], None, CHEAP).unwrap();
        assert_eq!(decode(text.as_bytes(), || panic!("спросил")), Ok([9; 32]));
    }

    #[test]
    fn garbage() {
        for bad in [
            "",
            "x",
            "homectl-key-1:plain:AAAA",
            "homectl-key-1:argon2id:4294967295:1:1:AAAA:AAAA:AAAA",
            "homectl-key-1:argon2id:64:0:1:AAAA:AAAA:AAAA",
        ] {
            assert!(open(bad, "x").is_err(), "{bad}");
        }
    }
}
