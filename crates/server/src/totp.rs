//! TOTP по RFC 6238: SHA-1, 6 цифр, 30 с, окно ±1.

use hmac::{Hmac, Mac};
use sha1::Sha1;
use subtle::ConstantTimeEq;

const PERIOD: i64 = 30;

pub fn code(secret: &[u8], step: i64) -> Option<String> {
    let mut mac = Hmac::<Sha1>::new_from_slice(secret).ok()?;
    mac.update(&step.to_be_bytes());
    let hash = mac.finalize().into_bytes();
    let at = (hash.last()? & 15) as usize;
    let word = u32::from_be_bytes(hash.get(at..at + 4)?.try_into().ok()?) & 0x7fff_ffff;
    Some(format!("{:06}", word % 1_000_000))
}

pub fn step_at(now: i64) -> i64 {
    now / PERIOD
}

/// Шаг, которому соответствует код. Шаги до `last_used` включительно уже потрачены.
pub fn verify(secret: &[u8], given: &str, now: i64, last_used: i64) -> Option<i64> {
    let step = step_at(now);
    let mut found = None;
    for s in step - 1..=step + 1 {
        let same = bool::from(code(secret, s)?.as_bytes().ct_eq(given.as_bytes()));
        if same && s > last_used {
            found = Some(s);
        }
    }
    found
}

pub fn base32(data: &[u8]) -> String {
    const ABC: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
    let (mut out, mut acc, mut bits) = (String::new(), 0u32, 0);
    for &b in data {
        acc = (acc << 8) | u32::from(b);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            out.push(ABC[(acc >> bits) as usize & 31] as char);
        }
    }
    if bits > 0 {
        out.push(ABC[(acc << (5 - bits)) as usize & 31] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &[u8] = b"12345678901234567890";

    #[test]
    fn rfc6238_vectors() {
        for (time, want) in [
            (59, "287082"),
            (1111111109, "081804"),
            (20000000000, "353130"),
        ] {
            assert_eq!(code(SECRET, step_at(time)).unwrap(), want);
        }
    }

    #[test]
    fn window_and_replay() {
        let now = 1_000_000;
        let step = step_at(now);
        let at = |s| code(SECRET, s).unwrap();
        for s in step - 1..=step + 1 {
            assert_eq!(verify(SECRET, &at(s), now, 0), Some(s));
        }
        assert_eq!(verify(SECRET, &at(step + 2), now, 0), None);
        assert_eq!(verify(SECRET, &at(step), now, step), None);
        assert_eq!(verify(SECRET, &at(step - 1), now, step), None);
        assert_eq!(verify(SECRET, "", now, 0), None);
    }

    #[test]
    fn base32_rfc4648() {
        assert_eq!(base32(b"foobar"), "MZXW6YTBOI");
        assert_eq!(base32(b"foob"), "MZXW6YQ");
    }
}
