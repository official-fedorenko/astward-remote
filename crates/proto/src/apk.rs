//! Настройки подключения внутри готового APK.
//!
//! Лежат своей записью в блоке подписи: подписи v2 и v3 защищают весь файл, кроме этого блока,
//! а незнакомые записи Android пропускает. Поэтому сервер дописывает их, не имея ключа APK.
//! Доверять им можно не больше, чем месту, откуда скачан файл.

use crate::setup::{decode, encode, Setup};

/// Номер нашей записи.
const OURS: u32 = 0x4843_5331;
/// Запись, которой apksigner дополняет блок до целых страниц.
const PADDING: u32 = 0x4272_6577;
const PAGE: usize = 4096;
const MAGIC: &[u8; 16] = b"APK Sig Block 42";
const END: &[u8; 4] = b"PK\x05\x06";
const END_LEN: usize = 22;

struct Layout<'a> {
    /// Записи блока подписи: номер и содержимое.
    pairs: Vec<(u32, &'a [u8])>,
    /// Где блок начинается и где кончается: за ним оглавление ZIP.
    block: usize,
    directory: usize,
    /// Последняя запись ZIP, в ней адрес оглавления.
    end: usize,
}

fn u32_at(b: &[u8], at: usize) -> Option<usize> {
    let raw = b.get(at..at.checked_add(4)?)?;
    Some(u32::from_le_bytes(raw.try_into().ok()?) as usize)
}

fn u64_at(b: &[u8], at: usize) -> Option<usize> {
    let raw = b.get(at..at.checked_add(8)?)?;
    usize::try_from(u64::from_le_bytes(raw.try_into().ok()?)).ok()
}

fn layout(apk: &[u8]) -> Option<Layout<'_>> {
    // Комментария у APK не бывает: последняя запись стоит в самом конце.
    let end = apk.len().checked_sub(END_LEN)?;
    if !apk[end..].starts_with(END) || apk[apk.len() - 2..] != [0, 0] {
        return None;
    }
    let directory = u32_at(apk, end + 16)?;
    if directory > end || !apk[..directory].ends_with(MAGIC) {
        return None;
    }
    let sizes = directory.checked_sub(MAGIC.len() + 8)?;
    let size = u64_at(apk, sizes)?;
    let block = directory.checked_sub(size.checked_add(8)?)?;
    if u64_at(apk, block)? != size {
        return None;
    }
    let mut rest = apk.get(block + 8..sizes)?;
    let mut pairs = Vec::new();
    while !rest.is_empty() {
        let len = u64_at(rest, 0)?;
        let pair = rest.get(8..len.checked_add(8)?)?;
        pairs.push((u32_at(pair, 0)? as u32, &pair[4..]));
        rest = &rest[8 + len..];
    }
    Some(Layout {
        pairs,
        block,
        directory,
        end,
    })
}

/// Тот же APK с этими настройками вместо прежних. `None`: это не подписанный APK.
pub fn stamp(apk: &[u8], setup: &Setup) -> Option<Vec<u8>> {
    let l = layout(apk)?;
    let value = encode(setup)?;
    let mut body = Vec::new();
    let mut add = |id: u32, value: &[u8]| {
        body.extend((value.len() as u64 + 4).to_le_bytes());
        body.extend(id.to_le_bytes());
        body.extend(value);
        body.len()
    };
    let kept = l
        .pairs
        .iter()
        .filter(|(id, _)| ![OURS, PADDING].contains(id));
    kept.for_each(|(id, value)| {
        add(*id, value);
    });
    let len = add(OURS, &value);
    // Целые страницы: сдвиг оглавления не портит выравнивание, которое просит fs-verity.
    let whole = 8 + len + 12 + 8 + MAGIC.len();
    add(PADDING, &vec![0; whole.next_multiple_of(PAGE) - whole]);
    let size = (body.len() + 8 + MAGIC.len()) as u64;

    let mut out = Vec::with_capacity(apk.len() + 2 * PAGE);
    out.extend(&apk[..l.block]);
    out.extend(size.to_le_bytes());
    out.extend(body);
    out.extend(size.to_le_bytes());
    out.extend(MAGIC);
    let directory = u32::try_from(out.len()).ok()?;
    out.extend(&apk[l.directory..l.end + 16]);
    out.extend(directory.to_le_bytes());
    out.extend(&apk[l.end + 20..]);
    Some(out)
}

/// Настройки из APK. `Ok(None)`: их туда не вписывали.
pub fn read(apk: &[u8]) -> Result<Option<Setup>, &'static str> {
    let l = layout(apk).ok_or("файл приложения не разобран")?;
    let Some((_, value)) = l.pairs.iter().find(|(id, _)| *id == OURS) else {
        return Ok(None);
    };
    Ok(decode(value)?.map(|(setup, _)| setup))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::setup::Endpoint;

    fn setup(token: Option<&str>) -> Setup {
        Setup {
            e: vec![Endpoint {
                u: "wss://node.example.com/agent".into(),
                k: "a2V5".into(),
                p: 10,
            }],
            t: token.map(Into::into),
        }
    }

    /// «Файлы», блок подписи с одной записью, оглавление и конец.
    fn apk() -> Vec<u8> {
        let mut pair = 10u64.to_le_bytes().to_vec();
        pair.extend(0x7109_871au32.to_le_bytes());
        pair.extend(b"signed");
        let size = (pair.len() + 24) as u64;
        let mut out = b"PK\x03\x04 files".to_vec();
        out.extend(size.to_le_bytes());
        out.extend(pair);
        out.extend(size.to_le_bytes());
        out.extend(MAGIC);
        let directory = out.len() as u32;
        out.extend(b"directory");
        out.extend(END);
        out.extend([0; 12]);
        out.extend(directory.to_le_bytes());
        out.extend([0; 2]);
        out
    }

    #[test]
    fn stamped_twice_keeps_everything_else() {
        let plain = apk();
        assert!(read(&plain).unwrap().is_none());
        let once = stamp(&plain, &setup(Some("one"))).unwrap();
        let twice = stamp(&once, &setup(None)).unwrap();
        assert!(read(&once).unwrap() == Some(setup(Some("one"))));
        assert!(read(&twice).unwrap() == Some(setup(None)));
        assert!(!twice.windows(3).any(|w| w == b"one"));
        let (a, b) = (layout(&plain).unwrap(), layout(&twice).unwrap());
        assert_eq!(a.pairs[0], b.pairs[0]);
        assert_eq!(plain[..a.block], twice[..b.block]);
        assert_eq!(plain[a.directory..a.end], twice[b.directory..b.end]);
        assert_eq!((b.directory - b.block) % PAGE, 0);
    }

    #[test]
    fn broken_files_are_refused() {
        let good = stamp(&apk(), &setup(Some("t"))).unwrap();
        for cut in 0..good.len() {
            assert!(read(&good[..cut]).is_err(), "{cut}");
        }
        // Испорченный байт может дать отказ или другие настройки, но не панику.
        for at in 0..good.len() {
            let mut bad = good.clone();
            bad[at] ^= 0xff;
            let _ = read(&bad);
            let _ = stamp(&bad, &setup(None));
        }
        assert!(stamp(b"MZ", &setup(None)).is_none());
    }
}
