//! Ввод из панели, переведённый на язык телефона: касания, прокрутка, кнопки и текст.

use homectl_module_sdk::{json, Value};
use screen::{types::Button, wire::Record};
use std::{collections::VecDeque, time::Duration};

/// Дрожание пальца: ближе это ещё не движение. В точках экрана.
const STILL: i32 = 16;
/// Столько на месте перед движением значит «взять и тащить».
const GRAB_MS: u64 = 400;
/// Столько на месте в конце значит «остановился», а не «бросил».
const REST_MS: u64 = 150;
const TAP_MS: u64 = 50;
const LONG_PRESS_MS: u64 = 700;
const MAX_TOUCH_MS: u64 = 10_000;
const MAX_POINTS: usize = 100;
/// Один щелчок колеса в точках экрана.
const NOTCH: i32 = 220;
/// Короче этого Android счёл бы прокрутку касанием и нажал бы на то, что под пальцем.
const MIN_SWIPE: i32 = 60;
/// После такой паузы недобранная прокрутка забывается.
const SCROLL_MS: u64 = 400;
/// Очередь на случай, когда телефон не успевает: лишнее теряется, а не копится.
const MAX_QUEUE: usize = 64;

type Point = (i32, i32);

/// Часть касания: путь с постоянной скоростью. Одна точка значит «держать».
#[derive(Debug, Clone, PartialEq)]
pub struct Stroke {
    pub points: Vec<Point>,
    pub ms: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Op {
    Touch(Vec<Stroke>),
    Scroll { at: Point, dx: i32, dy: i32 },
    Key(&'static str),
    Text(String),
    Erase(u32),
}

impl Op {
    /// Имя просьбы, её аргументы и сколько ждать.
    pub fn ask(&self, screen: (u32, u32)) -> (&'static str, Value, Duration) {
        let strokes = |all: &[Stroke]| {
            let ms: u64 = all.iter().map(|s| s.ms).sum();
            let all: Vec<_> = all
                .iter()
                .map(|s| json!({"points": s.points, "ms": s.ms}))
                .collect();
            (
                "touch",
                json!({ "strokes": all }),
                Duration::from_millis(ms + 5_000),
            )
        };
        let quick = Duration::from_secs(5);
        match self {
            Self::Touch(all) => strokes(all),
            Self::Scroll { at, dx, dy } => strokes(&[swipe(*at, *dx, *dy, screen)]),
            Self::Key(name) => ("key", json!({ "key": name }), quick),
            Self::Text(text) => ("text", json!({ "text": text }), quick),
            Self::Erase(count) => ("erase", json!({ "count": count }), quick),
        }
    }
}

/// Содержимое идёт против колеса, как под пальцем. Палец не выходит за экран.
fn swipe((x, y): Point, dx: i32, dy: i32, (width, height): (u32, u32)) -> Stroke {
    // От самого края Android понимает движение как «Назад» или шторку.
    let fit = |from: i32, by: i32, size: u32| {
        let (low, high) = (size as i32 / 12, size as i32 * 11 / 12);
        let by = by.clamp(low - high, high - low);
        let from = from.clamp(low, high);
        // Места в нужную сторону может не хватить: начинаем дальше от края.
        let from = from.clamp((low - by).max(low), (high - by).min(high));
        (from, from + by)
    };
    let (x0, x1) = fit(x, -dx.saturating_mul(NOTCH) / 120, width);
    let (y0, y1) = fit(y, -dy.saturating_mul(NOTCH) / 120, height);
    let far = (x1 - x0).abs().max((y1 - y0).abs()) as u64;
    Stroke {
        points: vec![(x0, y0), (x1, y1)],
        ms: (far / 3).clamp(120, 400),
    }
}

/// Разбивает след пальца на «подержать», «провести» и «подержать».
fn strokes(path: &[(Point, u64)]) -> Vec<Stroke> {
    let (Some(&(start, t0)), Some(&(_, end))) = (path.first(), path.last()) else {
        return Vec::new();
    };
    let near = |a: Point, b: Point| (a.0 - b.0).abs() <= STILL && (a.1 - b.1).abs() <= STILL;
    let Some(moved) = path.iter().position(|(p, _)| !near(*p, start)) else {
        return vec![Stroke {
            points: vec![start],
            ms: (end - t0).clamp(TAP_MS, MAX_TOUCH_MS),
        }];
    };
    let last = path[path.len() - 1].0;
    // Время последнего заметного движения.
    let still = path.iter().rposition(|(p, _)| !near(*p, last));
    let stopped = path[(still.unwrap_or(0) + 1).min(path.len() - 1)].1;
    let began = path[moved].1;
    let held = began - t0 >= GRAB_MS;
    let rested = end - stopped >= REST_MS;
    let mut all = Vec::new();
    if held {
        all.push(Stroke {
            points: vec![start],
            ms: (began - t0).min(MAX_TOUCH_MS),
        });
    }
    let way = &path[if held { moved } else { 0 }..];
    let step = way.len().div_ceil(MAX_POINTS).max(1);
    let mut points = vec![start];
    points.extend(way.iter().step_by(step).map(|(p, _)| *p));
    points.push(last);
    points.dedup();
    let from = if held { began } else { t0 };
    let to = if rested { stopped } else { end };
    all.push(Stroke {
        points,
        ms: to.saturating_sub(from).clamp(TAP_MS, MAX_TOUCH_MS),
    });
    if rested {
        all.push(Stroke {
            points: vec![last],
            ms: (end - stopped).min(1_000),
        });
    }
    all
}

/// Записи браузера превращает в действия.
#[derive(Default)]
pub struct Hand {
    /// Палец на экране: точки и время в миллисекундах.
    path: Vec<(Point, u64)>,
    /// Прокрутка, которой ещё мало для смахивания, и время последней.
    wheel: (i32, i32, u64),
    queue: VecDeque<Op>,
}

fn key(vk: u16) -> Option<&'static str> {
    Some(match vk {
        0x09 => "tab",
        0x0d => "enter",
        0x23 => "end",
        0x24 => "start",
        0x25 => "left",
        0x26 => "up",
        0x27 => "right",
        0x28 => "down",
        0x2e => "delete",
        // Esc и Win, а также коды кнопок «назад» и «домой».
        0x1b | 0xa6 => "back",
        0x5b | 0xac => "home",
        // F13–F16: на телефоне таких клавиш нет, панель шлёт их своими кнопками.
        0x7c => "recents",
        0x7d => "shade",
        0x7e => "wake",
        0x7f => "lock",
        _ => return None,
    })
}

impl Hand {
    /// `ms`: сейчас, `screen`: настоящий размер экрана.
    pub fn record(&mut self, r: Record, ms: u64, screen: (u32, u32)) {
        let at = |x: u16, y: u16| {
            let part = |v: u16, size: u32| (u64::from(v) * u64::from(size) / 65536) as i32;
            (part(x, screen.0), part(y, screen.1))
        };
        match r {
            Record::Button {
                button: Button::Left,
                down,
                x,
                y,
            } => {
                if down {
                    self.path.clear();
                    self.path.push((at(x, y), ms));
                } else if !self.path.is_empty() {
                    self.path.push((at(x, y), ms));
                    let all = strokes(&std::mem::take(&mut self.path));
                    self.push(Op::Touch(all));
                }
            }
            Record::Move { x, y } if !self.path.is_empty() => {
                // Часы могли не сдвинуться, а очень долгое касание память занимать не должно.
                if self.path.len() < 10_000 {
                    self.path.push((at(x, y), ms));
                }
            }
            Record::Button {
                button,
                down: true,
                x,
                y,
            } => match button {
                Button::Right => self.push(Op::Touch(vec![Stroke {
                    points: vec![at(x, y)],
                    ms: LONG_PRESS_MS,
                }])),
                Button::Middle => self.push(Op::Key("home")),
                _ => self.push(Op::Key("back")),
            },
            Record::Wheel { dx, dy, x, y } => {
                let (had_x, had_y, last) = self.wheel;
                let is_fresh = ms.saturating_sub(last) < SCROLL_MS;
                let add = |had: i32, d: i16| i32::from(d) + if is_fresh { had } else { 0 };
                let (dx, dy) = (add(had_x, dx), add(had_y, dy));
                if dx.abs().max(dy.abs()) * NOTCH / 120 < MIN_SWIPE {
                    self.wheel = (dx, dy, ms);
                } else {
                    self.wheel = (0, 0, ms);
                    let at = at(x, y);
                    self.push(Op::Scroll { at, dx, dy });
                }
            }
            Record::Key {
                vk: 0x08,
                down: true,
            } => self.push(Op::Erase(1)),
            Record::Key { vk, down: true } => {
                if let Some(name) = key(vk) {
                    self.push(Op::Key(name));
                }
            }
            Record::Text(t) => self.push(Op::Text(t)),
            Record::Release => self.path.clear(),
            _ => {}
        }
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }

    pub fn next(&mut self) -> Option<Op> {
        self.queue.pop_front()
    }

    /// Пока телефон занят, одинаковое складывается: иначе каждая буква это отдельная просьба.
    fn push(&mut self, op: Op) {
        let is_room = self.queue.len() < MAX_QUEUE;
        match (self.queue.back_mut(), &op) {
            (Some(Op::Text(a)), Op::Text(b)) if a.len() + b.len() <= 4096 => a.push_str(b),
            (Some(Op::Erase(a)), Op::Erase(b)) => *a += b,
            (
                Some(Op::Scroll { at, dx, dy }),
                Op::Scroll {
                    at: to,
                    dx: x,
                    dy: y,
                },
            ) => {
                *at = *to;
                *dx = dx.saturating_add(*x);
                *dy = dy.saturating_add(*y);
            }
            _ if is_room => self.queue.push_back(op),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCREEN: (u32, u32) = (1000, 2000);

    fn hold(p: Point, ms: u64) -> Stroke {
        Stroke {
            points: vec![p],
            ms,
        }
    }

    #[test]
    fn touches_keep_their_meaning() {
        assert_eq!(strokes(&[]), []);
        // Касание, долгое касание, дрожание.
        assert_eq!(strokes(&[((5, 5), 0), ((5, 5), 3)]), [hold((5, 5), 50)]);
        let shaky = [((5, 5), 10), ((9, 1), 500), ((5, 5), 810)];
        assert_eq!(strokes(&shaky), [hold((5, 5), 800)]);
        // Смахивание.
        let flick = [((0, 900), 0), ((0, 500), 60), ((0, 100), 120)];
        let whole = Stroke {
            points: vec![(0, 900), (0, 500), (0, 100)],
            ms: 120,
        };
        assert_eq!(strokes(&flick), std::slice::from_ref(&whole));
        // Взять, перетащить и остановиться.
        let drag = [
            ((0, 900), 0),
            ((0, 900), 600),
            ((0, 500), 700),
            ((0, 100), 800),
            ((0, 100), 1100),
        ];
        let way = Stroke { ms: 100, ..whole };
        assert_eq!(
            strokes(&drag),
            [hold((0, 900), 700), way, hold((0, 100), 300)]
        );
        let long: Vec<_> = (0..5000).map(|i| ((i, i), i as u64)).collect();
        let s = strokes(&long);
        assert!(s.len() == 1 && s[0].points.len() <= MAX_POINTS + 2);
        assert_eq!(s[0].points.last(), Some(&(4999, 4999)));
    }

    #[test]
    fn scroll_stays_on_the_screen() {
        for at in [(0, 0), (999, 1999), (500, 1000)] {
            for d in [-32768, -120, 0, 120, 32767] {
                let s = swipe(at, d, d, SCREEN);
                for (x, y) in &s.points {
                    assert!((83..=917).contains(x) && (166..=1834).contains(y), "{s:?}");
                }
                let moved = s.points[1].1 - s.points[0].1;
                assert_eq!(moved.signum(), -d.signum());
            }
        }
        assert_eq!(
            swipe((500, 1000), 0, 120, SCREEN).points,
            [(500, 1000), (500, 780)]
        );
    }

    #[test]
    fn short_scroll_is_not_a_tap() {
        let wheel = |dy| Record::Wheel {
            dx: 0,
            dy,
            x: 32768,
            y: 32768,
        };
        for dy in 1..=30 {
            let mut h = Hand::default();
            h.record(wheel(dy), 1000, SCREEN);
            assert_eq!(h.next(), None, "{dy}");
            // Остаток после паузы к новой прокрутке не прибавляется.
            h.record(wheel(dy), 5000, SCREEN);
            assert_eq!(h.next(), None, "{dy}");
        }
        let mut h = Hand::default();
        for i in 0..20 {
            h.record(wheel(4), i * 16, SCREEN);
        }
        let all: Vec<_> = std::iter::from_fn(|| h.next()).collect();
        let at = (500, 1000);
        assert_eq!(all, [Op::Scroll { at, dx: 0, dy: 72 }]);
    }

    #[test]
    fn records_become_actions() {
        let mut h = Hand::default();
        let button = |button, down, x, y| Record::Button { button, down, x, y };
        // Движение без нажатия телефону ничего не говорит.
        h.record(Record::Move { x: 1, y: 1 }, 0, SCREEN);
        h.record(button(Button::Left, false, 1, 1), 0, SCREEN);
        assert_eq!(h.next(), None);
        h.record(button(Button::Left, true, 32768, 32768), 0, SCREEN);
        h.record(button(Button::Left, false, 32768, 32768), 80, SCREEN);
        assert_eq!(h.next(), Some(Op::Touch(vec![hold((500, 1000), 80)])));
        h.record(button(Button::Right, true, 65535, 0), 0, SCREEN);
        h.record(button(Button::Right, false, 65535, 0), 0, SCREEN);
        assert_eq!(h.next(), Some(Op::Touch(vec![hold((999, 0), 700)])));
        for t in ["а", "б"] {
            h.record(Record::Text(t.into()), 0, SCREEN);
        }
        for down in [true, false, true] {
            h.record(Record::Key { vk: 8, down }, 0, SCREEN);
        }
        for vk in [0x11, 0x1b] {
            h.record(Record::Key { vk, down: true }, 0, SCREEN);
        }
        let all: Vec<_> = std::iter::from_fn(|| h.next()).collect();
        assert_eq!(all, [Op::Text("аб".into()), Op::Erase(2), Op::Key("back")]);
        // Вкладка ушла посреди касания: палец не остаётся на экране.
        h.record(button(Button::Left, true, 0, 0), 0, SCREEN);
        h.record(Record::Release, 0, SCREEN);
        h.record(button(Button::Left, false, 0, 0), 0, SCREEN);
        assert_eq!(h.next(), None);
    }
}
