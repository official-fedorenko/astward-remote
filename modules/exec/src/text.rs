//! Перевод вывода в UTF-8 (docs/protocol.md, раздел 13).

pub type Convert = fn(&[u8]) -> Vec<u8>;

/// Пока вывод похож на UTF-8, отдаёт его как есть. После первой ошибки
/// считает остаток потока текстом в OEM-кодировке.
pub struct Decoder {
    /// Начало символа, конец которого ещё не пришёл.
    tail: Vec<u8>,
    oem: bool,
    /// `None`: перекодировать не нужно (Linux), байты идут без изменений.
    convert: Option<Convert>,
}

impl Decoder {
    pub fn new(convert: Option<Convert>) -> Self {
        Self {
            tail: Vec::new(),
            oem: false,
            convert,
        }
    }

    pub fn push(&mut self, chunk: &[u8]) -> Vec<u8> {
        let Some(convert) = self.convert else {
            return chunk.to_vec();
        };
        if self.oem {
            return convert(chunk);
        }
        let mut all = std::mem::take(&mut self.tail);
        all.extend_from_slice(chunk);
        let Err(e) = std::str::from_utf8(&all) else {
            return all;
        };
        let rest = all.split_off(e.valid_up_to());
        if e.error_len().is_none() {
            self.tail = rest;
        } else {
            self.oem = true;
            all.extend(convert(&rest));
        }
        all
    }

    /// Поток кончился на середине символа: значит, это был не UTF-8.
    pub fn finish(&mut self) -> Vec<u8> {
        let tail = std::mem::take(&mut self.tail);
        self.convert.map_or(Vec::new(), |f| f(&tail))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Вместо настоящей таблицы: каждый не-ASCII байт становится `?`.
    fn fake(b: &[u8]) -> Vec<u8> {
        b.iter().map(|&c| if c < 128 { c } else { b'?' }).collect()
    }

    #[test]
    fn utf8_symbol_on_chunk_border() {
        let text = "Привет, €𝄞!".as_bytes();
        for cut in 0..=text.len() {
            let mut d = Decoder::new(Some(fake));
            let mut out = d.push(&text[..cut]);
            assert!(std::str::from_utf8(&out).is_ok());
            out.extend(d.push(&text[cut..]));
            out.extend(d.finish());
            assert_eq!(out, text, "{cut}");
        }
        let mut d = Decoder::new(Some(fake));
        let mut out: Vec<u8> = text.iter().flat_map(|b| d.push(&[*b])).collect();
        out.extend(d.finish());
        assert_eq!(out, text);
    }

    #[test]
    fn oem_until_the_end() {
        let mut d = Decoder::new(Some(fake));
        assert_eq!(d.push("да ".as_bytes()), "да ".as_bytes());
        // cp866 «Пр»: 0x8F не начинает символ UTF-8.
        assert_eq!(d.push(b"\x8f\xe0 a"), b"?? a");
        assert_eq!(d.push("я".as_bytes()), b"??");
        // Начало похоже на UTF-8, но продолжения нет.
        let mut d = Decoder::new(Some(fake));
        assert_eq!(d.push(b"a\xd0"), b"a");
        assert_eq!(d.push(b"\n"), b"?\n");
        let mut d = Decoder::new(Some(fake));
        assert_eq!(d.push(b"\xe2"), b"");
        assert_eq!(d.finish(), b"?");
    }

    #[test]
    fn untouched_without_conversion() {
        let mut d = Decoder::new(None);
        assert_eq!(d.push(b"\xff\x00"), b"\xff\x00");
        assert!(d.finish().is_empty());
    }
}
