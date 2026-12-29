//! Разбор потока H.264, который выдал кодер. Кодеры разных производителей добавляют своё и
//! забывают нужное, а браузер должен получать одно и то же: в ключевом кадре SPS и PPS, в
//! SPS цвет и запрет переставлять кадры, служебных блоков нет.

const SLICE: u8 = 1;
const KEY: u8 = 5;
const SPS: u8 = 7;
const PPS: u8 = 8;
const START: [u8; 4] = [0, 0, 0, 1];

/// Проверяет и приводит к одному виду кадры одного кодера.
pub struct Tidy {
    width: u32,
    height: u32,
    /// Последние: не каждый кодер повторяет их в следующих ключевых кадрах.
    sps: Vec<u8>,
    pps: Vec<u8>,
    pub level: u8,
}

pub struct Frame {
    pub key: bool,
    pub bytes: Vec<u8>,
}

impl Tidy {
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            sps: Vec::new(),
            pps: Vec::new(),
            level: 0,
        }
    }

    pub fn frame(&mut self, stream: &[u8]) -> Result<Frame, &'static str> {
        let (mut sps, mut pps, mut slices) = (Vec::new(), Vec::new(), Vec::new());
        let (mut key, mut plain) = (false, false);
        for unit in units(stream) {
            let kind = unit[0] & 31;
            let to = match kind {
                SPS => {
                    let s = Sps::read(unit).ok_or("SPS не разобрать")?;
                    let fits = |own: u32, want: u32| (want..want + 16).contains(&own);
                    if !fits(s.width, self.width) || !fits(s.height, self.height) {
                        return Err("размер в SPS другой");
                    }
                    self.level = s.level;
                    sps.extend(START);
                    sps.extend(s.bytes);
                    continue;
                }
                PPS => &mut pps,
                SLICE | KEY => {
                    (key, plain) = (key || kind == KEY, plain || kind == SLICE);
                    &mut slices
                }
                _ => continue,
            };
            to.extend(START);
            to.extend(unit);
        }
        if key == plain {
            return Err(if key {
                "кадр смешанный"
            } else {
                "кадр пустой"
            });
        }
        // Новый набор нужен и обычному кадру: с прежним он не раскодируется.
        let mut head = key;
        for (old, new) in [(&mut self.sps, sps), (&mut self.pps, pps)] {
            if !new.is_empty() && *old != new {
                (*old, head) = (new, true);
            }
        }
        let mut bytes = Vec::new();
        if head {
            if self.sps.is_empty() || self.pps.is_empty() {
                return Err("кадр без SPS и PPS");
            }
            bytes.extend(&self.sps);
            bytes.extend(&self.pps);
        }
        bytes.append(&mut slices);
        Ok(Frame { key, bytes })
    }
}

/// Блоки потока Annex B, непустые и без разделителей.
fn units(stream: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut rest = after_start(stream);
    std::iter::from_fn(move || {
        while let Some(now) = rest {
            let end = find_start(now).unwrap_or(now.len());
            rest = after_start(&now[end..]);
            // Нули перед следующим разделителем блоку не принадлежат.
            let len = now[..end]
                .iter()
                .rposition(|&b| b != 0)
                .map_or(0, |i| i + 1);
            if len > 0 {
                return Some(&now[..len]);
            }
        }
        None
    })
}

fn find_start(b: &[u8]) -> Option<usize> {
    b.windows(3).position(|w| w == [0, 0, 1])
}

fn after_start(b: &[u8]) -> Option<&[u8]> {
    find_start(b).map(|i| &b[i + 3..])
}

struct Sps {
    /// Видимые размеры.
    width: u32,
    height: u32,
    level: u8,
    /// Блок целиком, с нашими сведениями о показе вместо прежних.
    bytes: Vec<u8>,
}

impl Sps {
    fn read(unit: &[u8]) -> Option<Self> {
        let body = unescape(unit.get(1..)?);
        let &[profile, limits, level, ..] = body.as_slice() else {
            return None;
        };
        // Только Baseline: в прочих кадры могут переставляться, и поля здесь другие.
        if profile != 66 {
            return None;
        }
        let mut r = Bits {
            bytes: &body,
            at: 24,
        };
        let many = 1 << 16;
        r.ue(31)?;
        r.ue(12)?;
        match r.ue(2)? {
            0 => {
                r.ue(12)?;
            }
            1 => {
                r.bit()?;
                r.ue(u32::MAX - 1)?;
                r.ue(u32::MAX - 1)?;
                for _ in 0..r.ue(255)? {
                    r.ue(u32::MAX - 1)?;
                }
            }
            _ => {}
        }
        let refs = r.ue(16)?;
        r.bit()?;
        let (columns, rows) = (r.ue(many)? + 1, r.ue(many)? + 1);
        // Чересстрочного кадра от этих кодеров не бывает.
        if !r.bit()? {
            return None;
        }
        r.bit()?;
        let mut cut = [0; 4];
        if r.bit()? {
            for c in &mut cut {
                *c = r.ue(many)? * 2;
            }
        }
        let same = r.at;
        let mut w = Writer::default();
        w.byte(unit[0]);
        w.byte(profile);
        // Constrained Baseline: `42E0` в строке кодека обещает именно это.
        w.byte(limits | 0xe0);
        w.byte(level);
        let mut r = Bits {
            bytes: &body,
            at: 24,
        };
        while r.at < same {
            w.bit(r.bit()?);
        }
        w.display(refs.max(1));
        Some(Self {
            width: (columns * 16).checked_sub(cut[0] + cut[1])?,
            height: (rows * 16).checked_sub(cut[2] + cut[3])?,
            level,
            bytes: escape(&w.bytes),
        })
    }
}

struct Bits<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl Bits<'_> {
    fn bit(&mut self) -> Option<bool> {
        let b = *self.bytes.get(self.at / 8)? >> (7 - self.at % 8) & 1;
        self.at += 1;
        Some(b == 1)
    }

    /// Число Exp-Golomb не больше `max`.
    fn ue(&mut self, max: u32) -> Option<u32> {
        let mut zeros = 0;
        while !self.bit()? {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        let mut v = 1u64;
        for _ in 0..zeros {
            v = v << 1 | u64::from(self.bit()?);
        }
        u32::try_from(v - 1).ok().filter(|&v| v <= max)
    }
}

#[derive(Default)]
struct Writer {
    bytes: Vec<u8>,
    used: u32,
}

impl Writer {
    fn bit(&mut self, on: bool) {
        if self.used % 8 == 0 {
            self.bytes.push(0);
        }
        if let Some(last) = self.bytes.last_mut() {
            *last |= u8::from(on) << (7 - self.used % 8);
        }
        self.used += 1;
    }

    fn bits(&mut self, v: u32, count: u32) {
        for i in (0..count).rev() {
            self.bit(v >> i & 1 == 1);
        }
    }

    fn byte(&mut self, v: u8) {
        self.bits(v.into(), 8);
    }

    fn ue(&mut self, v: u32) {
        let len = (v + 1).ilog2();
        self.bits(0, len);
        self.bits(v + 1, len + 1);
    }

    /// Сведения о показе (VUI) и конец блока.
    fn display(&mut self, refs: u32) {
        self.bit(true);
        self.bits(0, 2);
        // Обычный видеосигнал, 16–235, цвета и матрица BT.709, яркость как у экрана (sRGB):
        // без этого браузер угадывает матрицу по размеру.
        self.bit(true);
        self.bits(5, 3);
        self.bit(false);
        self.bit(true);
        self.byte(1);
        self.byte(13);
        self.byte(1);
        // Ни места цвета, ни времени, ни буферов, ни полей.
        self.bits(0, 5);
        // Кадры не переставляются: декодер не должен придерживать их.
        self.bit(true);
        self.bit(true);
        for v in [0, 0, 16, 16, 0, refs] {
            self.ue(v);
        }
        self.bit(true);
    }
}

fn unescape(b: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(b.len());
    let mut zeros = 0;
    for &v in b {
        if zeros >= 2 && v == 3 {
            zeros = 0;
            continue;
        }
        zeros = if v == 0 { zeros + 1 } else { 0 };
        out.push(v);
    }
    out
}

fn escape(b: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(b.len() + 4);
    let mut zeros = 0;
    for &v in b {
        if zeros >= 2 && v <= 3 {
            out.push(3);
            zeros = 0;
        }
        zeros = if v == 0 { zeros + 1 } else { 0 };
        out.push(v);
    }
    out
}

/// Наименьший уровень, в который помещается картинка; `None`: больше, чем умеют кодеры.
pub fn level(width: u32, height: u32, fps: u32) -> Option<u8> {
    let (columns, rows) = (width.div_ceil(16), height.div_ceil(16));
    let blocks = columns * rows;
    [
        (30, 40_500, 1620),
        (31, 108_000, 3600),
        (32, 216_000, 5120),
        (40, 245_760, 8192),
        (42, 522_240, 8704),
        (50, 589_824, 22_080),
        (51, 983_040, 36_864),
        (52, 2_073_600, 36_864),
    ]
    .into_iter()
    .find(|&(_, speed, size)| {
        let side = columns.max(rows);
        blocks <= size && blocks * fps <= speed && side * side <= size * 8
    })
    .map(|(level, ..)| level)
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// SPS без сведений о показе и с ними; PPS.
    pub fn head(width: u32, height: u32, level: u8) -> Vec<u8> {
        let mut w = Writer::default();
        for b in [0x67, 66, 0xc0, level] {
            w.byte(b);
        }
        for v in [0, 0, 2, 1] {
            w.ue(v);
        }
        w.bit(false);
        let (columns, rows) = (width.div_ceil(16), height.div_ceil(16));
        w.ue(columns - 1);
        w.ue(rows - 1);
        w.bit(true);
        w.bit(true);
        w.bit(true);
        for v in [0, columns * 8 - width / 2, 0, rows * 8 - height / 2] {
            w.ue(v);
        }
        w.bit(false);
        w.bit(true);
        [
            &START[..],
            &escape(&w.bytes),
            &START,
            &[0x68, 0xce, 0x3c, 0x80],
        ]
        .concat()
    }

    #[test]
    fn tidy() {
        let mut t = Tidy::new(1920, 1080);
        let slice = |kind: u8| [&[0, 0, 1][..], &[0x60 | kind, 0xb8, 0, 0, 3, 1, 9]].concat();
        // Разделитель, SEI, заполнитель и нули в конце пропадают.
        let junk = [0, 0, 0, 1, 9, 0x10, 0, 0, 1, 6, 5, 1, 0x80];
        let first = [
            &junk[..],
            &head(1920, 1080, 40),
            &slice(5),
            &[0, 0, 0, 1, 12, 255, 128, 0, 0],
        ];
        let f = t.frame(&first.concat()).unwrap();
        assert!(f.key);
        let kinds = |b: &[u8]| units(b).map(|u| u[0] & 31).collect::<Vec<_>>();
        assert_eq!((kinds(&f.bytes), t.level), (vec![7, 8, 5], 40));
        assert!(f.bytes.ends_with(&slice(5)));
        // Второй раз SPS тот же: повторное приведение ничего не меняет.
        let sps = units(&f.bytes).next().unwrap();
        assert_eq!(sps[1..4], [66, 0xe0, 40]);
        assert_eq!(Sps::read(sps).unwrap().bytes, sps);

        let f = t.frame(&slice(1)).unwrap();
        assert!(!f.key && f.bytes == [&[0], &slice(1)[..]].concat());
        // Ключевой без своих SPS и PPS получает прежние.
        let f = t.frame(&slice(5)).unwrap();
        assert!(f.key && kinds(&f.bytes) == [7, 8, 5]);

        // Новый PPS в обычном кадре: тот же SPS, но старый набор больше не годится.
        let pps = [0, 0, 1, 0x68, 0xce, 0x3c, 0xc0];
        let f = t.frame(&[&pps[..], &slice(1)].concat()).unwrap();
        assert!(!f.key && kinds(&f.bytes) == [7, 8, 1]);
        assert!(units(&f.bytes).any(|u| u == &pps[3..]));
        let f = t.frame(&[&pps[..], &slice(1)].concat()).unwrap();
        assert_eq!(kinds(&f.bytes), [1], "повтор прежнего не нужен");
        let f = t.frame(&slice(5)).unwrap();
        assert!(units(&f.bytes).any(|u| u == &pps[3..]));
        let f = t.frame(&[head(1920, 1080, 41), slice(1)].concat()).unwrap();
        assert!(kinds(&f.bytes) == [7, 8, 1] && units(&f.bytes).next().unwrap()[3] == 41);

        for bad in [
            vec![],
            vec![0; 50],
            junk.to_vec(),
            [slice(1), slice(5)].concat(),
            [head(1280, 720, 40), slice(5)].concat(),
        ] {
            assert!(t.frame(&bad).is_err(), "{bad:?}");
        }
        assert!(Tidy::new(64, 64).frame(&slice(5)).is_err());
        // Любой обрезок SPS: отказ, а не паника.
        let whole = head(1920, 1080, 40);
        let sps = units(&whole).next().unwrap();
        for n in 0..sps.len() - 1 {
            assert!(Sps::read(&sps[..n]).is_none());
        }
        assert!(Sps::read(&[0x67, 77, 0, 40, 255, 255]).is_none());
    }

    #[test]
    fn numbers() {
        let mut w = Writer::default();
        let all = [0, 1, 2, 7, 8, 254, 255, 65_535];
        all.iter().for_each(|v| w.ue(*v));
        let mut r = Bits {
            bytes: &w.bytes,
            at: 0,
        };
        assert_eq!(all.map(|_| r.ue(65_535).unwrap()), all);
        let raw = [0, 0, 0, 0, 1, 0, 0, 2, 0, 0, 3, 7];
        assert_eq!(unescape(&escape(&raw)), raw);
        assert!(find_start(&escape(&raw)).is_none());
    }

    #[test]
    fn levels() {
        assert_eq!(level(1920, 1080, 30), Some(40));
        assert_eq!(level(1920, 1080, 60), Some(42));
        assert_eq!(level(1280, 720, 30), Some(31));
        assert_eq!(level(3840, 2160, 60), Some(52));
        assert_eq!(level(4096, 4096, 30), None);
        assert_eq!(level(200, 112, 30), Some(30));
    }
}
