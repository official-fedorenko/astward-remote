//! Данные, дописанные к программе: `[программа][JSON][u32 LE длина JSON][8 байт метки]`.

use serde::{de::DeserializeOwned, Serialize};

pub const MAX_JSON: usize = 4096;
/// Столько байт с конца файла достаточно прочитать, чтобы найти данные.
pub const MAX_TAIL: usize = MAX_JSON + 12;

pub(crate) fn pack<T: Serialize>(magic: &[u8; 8], value: &T) -> Option<Vec<u8>> {
    let mut out = serde_json::to_vec(value).ok()?;
    if out.len() > MAX_JSON {
        return None;
    }
    out.extend_from_slice(&(out.len() as u32).to_le_bytes());
    out.extend_from_slice(magic);
    Some(out)
}

/// Данные и длина хвоста. `Ok(None)`: метки нет. `Err`: метка есть, но содержимое испорчено.
pub(crate) fn unpack<T: DeserializeOwned>(
    magic: &[u8; 8],
    tail: &[u8],
) -> Result<Option<(T, usize)>, ()> {
    let Some(rest) = tail.strip_suffix(magic) else {
        return Ok(None);
    };
    let (rest, len) = rest.split_last_chunk::<4>().ok_or(())?;
    let len = u32::from_le_bytes(*len) as usize;
    if len > MAX_JSON || len > rest.len() {
        return Err(());
    }
    let value = serde_json::from_slice(&rest[rest.len() - len..]).map_err(|_| ())?;
    Ok(Some((value, len + 12)))
}
