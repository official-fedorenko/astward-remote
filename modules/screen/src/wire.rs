//! Записи живого потока: `[u32 длина][u8 вид][тело]` (docs/screen.md, раздел 4).

use crate::types::{Button, Rect};
use homectl_module_sdk::{Fail, Value};

/// Предел записи из браузера вместе с видом.
const MAX_IN: usize = 16 * 1024;
const MAX_TEXT: usize = 4096;
/// Предел записи в браузер вместе с видом.
pub const MAX_OUT: usize = 2 * 1024 * 1024;

pub const WHOLE: u8 = 1;
/// За `frame` идёт `video`, а не плитки.
pub const VIDEO: u8 = 2;
/// Курсор на другом мониторе.
pub const ELSEWHERE: (u16, u16) = (u16::MAX, u16::MAX);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Record {
    Ack(u32),
    Move {
        x: u16,
        y: u16,
    },
    Button {
        button: Button,
        down: bool,
        x: u16,
        y: u16,
    },
    Wheel {
        dx: i16,
        dy: i16,
        x: u16,
        y: u16,
    },
    Key {
        vk: u16,
        down: bool,
    },
    Text(String),
    Release,
    Select {
        display: u8,
        max_side: u32,
    },
    Pause(bool),
    /// Нужен ключевой кадр; `false`: видео не показывается.
    Video(bool),
}

/// Собирает записи из кусков любой длины.
#[derive(Default)]
pub struct Parser {
    rest: Vec<u8>,
}

impl Parser {
    pub fn clear(&mut self) {
        self.rest.clear();
    }

    pub fn push(&mut self, bytes: &[u8]) -> Result<Vec<Record>, Fail> {
        self.rest.extend_from_slice(bytes);
        let (mut at, mut all) = (0, Vec::new());
        while let Some(head) = self.rest[at..].first_chunk::<4>() {
            let len = u32::from_le_bytes(*head) as usize;
            if !(1..=MAX_IN).contains(&len) {
                return Err(Fail::bad_args("длина записи"));
            }
            let Some(record) = self.rest.get(at + 4..at + 4 + len) else {
                break;
            };
            all.push(parse(record[0], &record[1..])?);
            at += 4 + len;
        }
        self.rest.drain(..at);
        Ok(all)
    }
}

fn parse(kind: u8, body: &[u8]) -> Result<Record, Fail> {
    // Само содержимое в сообщение не попадает: в нём может быть пароль.
    read(kind, body).ok_or_else(|| Fail::bad_args(format!("запись вида {kind}")))
}

fn read(kind: u8, body: &[u8]) -> Option<Record> {
    let mut b = Body(body);
    let record = match kind {
        1 => Record::Ack(u32::from_le_bytes(b.take()?)),
        2 => Record::Move {
            x: b.u16()?,
            y: b.u16()?,
        },
        3 => Record::Button {
            button: match b.u8()? {
                1 => Button::Left,
                2 => Button::Right,
                3 => Button::Middle,
                4 => Button::X1,
                5 => Button::X2,
                _ => return None,
            },
            down: b.flag()?,
            x: b.u16()?,
            y: b.u16()?,
        },
        4 => Record::Wheel {
            dx: i16::from_le_bytes(b.take()?),
            dy: i16::from_le_bytes(b.take()?),
            x: b.u16()?,
            y: b.u16()?,
        },
        5 => Record::Key {
            vk: b.u16()?,
            down: b.flag()?,
        },
        6 if body.len() <= MAX_TEXT => {
            b.0 = &[];
            Record::Text(std::str::from_utf8(body).ok()?.to_owned())
        }
        7 => Record::Release,
        8 => Record::Select {
            display: b.u8()?,
            max_side: Some(u32::from(b.u16()?)).filter(|&m| side_ok(m.into()))?,
        },
        9 => Record::Pause(b.flag()?),
        10 => Record::Video(b.flag()?),
        _ => return None,
    };
    b.0.is_empty().then_some(record)
}

pub fn side_ok(max_side: u64) -> bool {
    (200..=4096).contains(&max_side)
}

struct Body<'a>(&'a [u8]);

impl Body<'_> {
    fn take<const N: usize>(&mut self) -> Option<[u8; N]> {
        let (head, rest) = self.0.split_first_chunk::<N>()?;
        self.0 = rest;
        Some(*head)
    }
    fn u8(&mut self) -> Option<u8> {
        self.take::<1>().map(|b| b[0])
    }
    fn u16(&mut self) -> Option<u16> {
        self.take().map(u16::from_le_bytes)
    }
    fn flag(&mut self) -> Option<bool> {
        match self.u8()? {
            0 => Some(false),
            1 => Some(true),
            _ => None,
        }
    }
}

fn record(kind: u8, parts: &[&[u8]]) -> Vec<u8> {
    let len = 1 + parts.iter().map(|p| p.len()).sum::<usize>();
    let mut v = Vec::with_capacity(4 + len);
    v.extend((len as u32).to_le_bytes());
    v.push(kind);
    for p in parts {
        v.extend_from_slice(p);
    }
    v
}

/// Стороны картинки не больше 4096, поэтому в u16 всё помещается.
fn short(v: u32) -> [u8; 2] {
    (v as u16).to_le_bytes()
}

pub fn hello(v: &Value) -> Vec<u8> {
    record(1, &[v.to_string().as_bytes()])
}

pub fn frame(number: u32, ms: u32, size: (u32, u32), flags: u8, tiles: usize) -> Vec<u8> {
    let (number, ms) = (number.to_le_bytes(), ms.to_le_bytes());
    let (width, height) = (short(size.0), short(size.1));
    record(
        2,
        &[
            &number,
            &ms,
            &width,
            &height,
            &[flags],
            &short(tiles as u32),
        ],
    )
}

pub fn tile(number: u32, r: Rect, jpeg: &[u8]) -> Vec<u8> {
    let place = [r.x as u32, r.y as u32, r.width, r.height].map(short);
    record(3, &[&number.to_le_bytes(), place.as_flattened(), jpeg])
}

/// Областей не больше, чем помещается в u16: см. `video::areas`.
pub fn video(number: u32, key: bool, areas: &[Rect], h264: &[u8]) -> Vec<u8> {
    let places = areas
        .iter()
        .flat_map(|r| [r.x as u32, r.y as u32, r.width, r.height].map(short))
        .collect::<Vec<_>>();
    let count = short(areas.len() as u32);
    record(
        4,
        &[
            &number.to_le_bytes(),
            &[key.into()],
            &count,
            places.as_flattened(),
            h264,
        ],
    )
}

pub fn cursor_shape(size: (u32, u32), hot: (u32, u32), rgba: &[u8]) -> Vec<u8> {
    let head = [size.0, size.1, hot.0, hot.1].map(short);
    record(5, &[head.as_flattened(), rgba])
}

pub fn cursor_pos(at: (u16, u16)) -> Vec<u8> {
    record(6, &[&at.0.to_le_bytes(), &at.1.to_le_bytes()])
}

pub fn state(state: u8) -> Vec<u8> {
    record(7, &[&[state]])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn samples() -> (Vec<u8>, Vec<Record>) {
        let mut b = vec![5, 0, 0, 0, 1, 7, 0, 0, 0];
        b.extend([5, 0, 0, 0, 2, 1, 0, 0xff, 0xff]);
        b.extend([7, 0, 0, 0, 3, 5, 1, 2, 0, 3, 0]);
        b.extend([9, 0, 0, 0, 4, 0x88, 0xff, 120, 0, 2, 0, 3, 0]);
        b.extend([4, 0, 0, 0, 5, 0x0d, 0, 0]);
        b.extend([5, 0, 0, 0, 6]);
        b.extend("яё".as_bytes());
        b.extend([1, 0, 0, 0, 7]);
        b.extend([4, 0, 0, 0, 8, 2, 0x80, 0x07]);
        b.extend([2, 0, 0, 0, 9, 1]);
        b.extend([2, 0, 0, 0, 10, 1, 2, 0, 0, 0, 10, 0]);
        let all = vec![
            Record::Ack(7),
            Record::Move { x: 1, y: 65535 },
            Record::Button {
                button: Button::X2,
                down: true,
                x: 2,
                y: 3,
            },
            Record::Wheel {
                dx: -120,
                dy: 120,
                x: 2,
                y: 3,
            },
            Record::Key {
                vk: 13,
                down: false,
            },
            Record::Text("яё".into()),
            Record::Release,
            Record::Select {
                display: 2,
                max_side: 1920,
            },
            Record::Pause(true),
            Record::Video(true),
            Record::Video(false),
        ];
        (b, all)
    }

    #[test]
    fn any_pieces() {
        let (bytes, all) = samples();
        for size in 1..=bytes.len() {
            let mut p = Parser::default();
            let mut got = Vec::new();
            for part in bytes.chunks(size) {
                got.extend(p.push(part).unwrap());
            }
            assert_eq!(got, all, "по {size}");
            assert!(p.rest.is_empty());
        }
    }

    #[test]
    fn clear_forgets_half() {
        let (bytes, all) = samples();
        let mut p = Parser::default();
        assert!(p.push(&bytes[..7]).unwrap().is_empty());
        p.clear();
        assert_eq!(p.push(&bytes).unwrap(), all);
    }

    #[test]
    fn refusals() {
        let bad: &[&[u8]] = &[
            &[0, 0, 0, 0],
            &[1, 0x40, 0, 0],
            &[255, 255, 255, 255],
            &[1, 0, 0, 0, 10],
            &[2, 0, 0, 0, 10, 2],
            &[1, 0, 0, 0, 11],
            &[4, 0, 0, 0, 1, 7, 0, 0],
            &[6, 0, 0, 0, 1, 7, 0, 0, 0, 0],
            &[7, 0, 0, 0, 3, 0, 1, 2, 0, 3, 0],
            &[7, 0, 0, 0, 3, 6, 1, 2, 0, 3, 0],
            &[7, 0, 0, 0, 3, 1, 2, 2, 0, 3, 0],
            &[2, 0, 0, 0, 6, 0xff],
            &[2, 0, 0, 0, 7, 0],
            &[4, 0, 0, 0, 8, 1, 199, 0],
            &[4, 0, 0, 0, 8, 1, 1, 0x10],
            &[2, 0, 0, 0, 9, 2],
        ];
        for b in bad {
            let e = Parser::default().push(b).unwrap_err();
            assert_eq!(e.code, "bad_args", "{b:?}");
        }
        let text = |n: usize| record(6, &["x".repeat(n).as_bytes()]);
        assert_eq!(Parser::default().push(&text(4096)).unwrap().len(), 1);
        let e = Parser::default().push(&text(4097)).unwrap_err();
        assert!(!e.message.contains('x'));
    }

    #[test]
    fn layout() {
        assert_eq!(state(2), [2, 0, 0, 0, 7, 2]);
        assert_eq!(cursor_pos(ELSEWHERE), [5, 0, 0, 0, 6, 255, 255, 255, 255]);
        assert_eq!(
            frame(7, 258, (1920, 1080), WHOLE, 3),
            [16, 0, 0, 0, 2, 7, 0, 0, 0, 2, 1, 0, 0, 0x80, 7, 0x38, 4, 1, 3, 0]
        );
        let r = Rect {
            x: 64,
            y: 256,
            width: 32,
            height: 8,
        };
        assert_eq!(
            tile(1, r, b"JJ"),
            [15, 0, 0, 0, 3, 1, 0, 0, 0, 64, 0, 0, 1, 32, 0, 8, 0, b'J', b'J']
        );
        let areas = [r, Rect { x: 0, ..r }];
        assert_eq!(
            video(7, true, &areas, b"HH"),
            [
                26, 0, 0, 0, 4, 7, 0, 0, 0, 1, 2, 0, 64, 0, 0, 1, 32, 0, 8, 0, 0, 0, 0, 1, 32, 0,
                8, 0, b'H', b'H'
            ]
        );
        assert_eq!(video(7, false, &[], b"")[4..], [4, 7, 0, 0, 0, 0, 0, 0]);
        assert_eq!(
            cursor_shape((1, 1), (0, 0), &[1, 2, 3, 4])[..5],
            [13, 0, 0, 0, 5]
        );
    }
}
