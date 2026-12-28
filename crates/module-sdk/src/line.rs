//! Строки протокола модулей: общие для модуля и агента.

use base64::{engine::general_purpose::STANDARD, Engine};
use std::io::{self, BufRead};

/// Предел строки без завершающего `\n`.
pub const MAX_LINE: usize = 64 * 1024;
/// Предел двоичных данных в одной строке до base64.
pub const MAX_DATA: usize = 32 * 1024;
/// Предел `result` в JSON; больше отдаётся потоком 3.
pub const MAX_RESULT: usize = 32 * 1024;

/// Читает одну строку в `buf` (без `\n`). `Ok(false)`: конец потока.
/// Слишком длинная строка и обрыв посередине строки: `InvalidData`.
pub fn read_line(r: &mut impl BufRead, buf: &mut Vec<u8>) -> io::Result<bool> {
    buf.clear();
    loop {
        let chunk = match r.fill_buf() {
            Ok(c) => c,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if chunk.is_empty() {
            return if buf.is_empty() {
                Ok(false)
            } else {
                Err(bad("обрыв посередине строки"))
            };
        }
        let end = chunk.iter().position(|&b| b == b'\n');
        let part = &chunk[..end.unwrap_or(chunk.len())];
        if buf.len() + part.len() > MAX_LINE {
            return Err(bad("строка длиннее 64 КиБ"));
        }
        buf.extend_from_slice(part);
        let used = part.len() + usize::from(end.is_some());
        r.consume(used);
        if end.is_some() {
            return Ok(true);
        }
    }
}

/// Строка `data` с `\n`. `stream: None` для направления «агент → модуль».
pub fn data_line(stream: Option<u8>, bytes: &[u8]) -> Vec<u8> {
    let mut s = String::with_capacity(48 + bytes.len() * 4 / 3);
    s.push_str(r#"{"t":"data","#);
    if let Some(n) = stream {
        s.push_str(r#""stream":"#);
        s.push_str(&n.to_string());
        s.push(',');
    }
    s.push_str(r#""b64":""#);
    STANDARD.encode_string(bytes, &mut s);
    s.push_str("\"}\n");
    s.into_bytes()
}

pub fn decode_data(b64: &str) -> io::Result<Vec<u8>> {
    let bytes = STANDARD.decode(b64).map_err(|_| bad("неверный base64"))?;
    if bytes.len() > MAX_DATA {
        return Err(bad("больше 32 КиБ данных в строке"));
    }
    Ok(bytes)
}

pub(crate) fn bad(text: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_line_length() {
        let mut buf = Vec::new();
        let mut ok = vec![b'a'; MAX_LINE];
        ok.push(b'\n');
        ok.extend_from_slice(b"b\n");
        let mut r = &ok[..];
        assert!(read_line(&mut r, &mut buf).unwrap());
        assert_eq!(buf.len(), MAX_LINE);
        assert!(read_line(&mut r, &mut buf).unwrap());
        assert_eq!(buf, b"b");
        assert!(!read_line(&mut r, &mut buf).unwrap());

        let long = vec![b'a'; MAX_LINE + 1];
        assert!(read_line(&mut &long[..], &mut buf).is_err());
        assert!(read_line(&mut &b"cut"[..], &mut buf).is_err());
    }

    #[test]
    fn data_roundtrip_fits_line() {
        let bytes = vec![0xff; MAX_DATA];
        let line = data_line(Some(255), &bytes);
        assert!(line.len() <= MAX_LINE);
        let v: serde_json::Value = serde_json::from_slice(&line).unwrap();
        assert_eq!(v["stream"], 255);
        assert_eq!(decode_data(v["b64"].as_str().unwrap()).unwrap(), bytes);
        assert_eq!(
            data_line(None, b"hi"),
            b"{\"t\":\"data\",\"b64\":\"aGk=\"}\n"
        );
    }
}
