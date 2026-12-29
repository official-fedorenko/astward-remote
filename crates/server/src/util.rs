use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use sha2::{Digest, Sha256};
use std::{
    io,
    sync::{Mutex, MutexGuard},
    time::{SystemTime, UNIX_EPOCH},
};

macro_rules! log {
    ($($arg:tt)*) => {{
        // Не `eprintln!`: он паникует, если читатель stderr ушёл, и уронил бы весь сервер.
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr(), $($arg)*);
    }};
}
pub(crate) use log;

/// Секунды Unix. i64, потому что таков целый тип SQLite.
pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

pub fn random<const N: usize>() -> io::Result<[u8; N]> {
    let mut buf = [0u8; N];
    getrandom::fill(&mut buf).map_err(|_| io::Error::other("нет источника случайных чисел"))?;
    Ok(buf)
}

/// Случайный секрет для cookie и токенов; в базе хранится только его хеш.
pub fn random_token() -> io::Result<String> {
    Ok(URL_SAFE_NO_PAD.encode(random::<32>()?))
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn sha256(data: &[u8]) -> Vec<u8> {
    Sha256::digest(data).to_vec()
}

pub fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// Укорачивает до `max` байт, не разрезая символ.
pub fn clip(s: &mut String, max: usize) {
    if s.len() > max {
        let mut end = max;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        s.truncate(end);
    }
}

/// Текст, который машина прислала о себе, для показа владельцу: без управляющих и невидимых
/// знаков и без смены направления письма, которой можно подделать вид имени.
pub fn clean(s: &str, max: usize) -> String {
    let hidden = |c: char| {
        c.is_control()
            || matches!(c, '\u{ad}' | '\u{61c}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}'
                | '\u{2060}'..='\u{206f}' | '\u{feff}')
    };
    let mut out: String = s.chars().filter(|c| !hidden(*c)).collect();
    clip(&mut out, max);
    out.trim().to_owned()
}

/// Имя машины или группы, которое вводит владелец.
pub fn valid_label(s: &str) -> bool {
    !s.trim().is_empty() && s.len() <= 128 && !s.chars().any(char::is_control)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clip_keeps_char_boundary() {
        let mut s = "яя".to_owned();
        clip(&mut s, 3);
        assert_eq!(s, "я");
    }

    #[test]
    fn clean_removes_hidden() {
        assert_eq!(clean(" a\u{202e}b\n\u{200b}я ", 100), "abя");
        assert_eq!(clean("яя", 3), "я");
    }

    #[test]
    fn labels() {
        assert!(valid_label("Ноутбук 1"));
        assert!(!valid_label("  ") && !valid_label("a\nb") && !valid_label(&"x".repeat(129)));
    }
}
