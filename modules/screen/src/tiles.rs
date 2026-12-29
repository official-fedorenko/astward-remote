//! Какие места картинки изменились и какими прямоугольниками их послать.

use crate::types::{Image, Rect};
use std::time::{Duration, Instant};

/// Сторона клетки, по которым ведётся учёт.
const CELL: u32 = 64;
const MAX_HEIGHT: u32 = 256;
/// Столько область стоит без изменений, прежде чем её дошлют чётко.
const REST: Duration = Duration::from_millis(400);
/// Чёткие клетки одного кадра (около 0,4 млн точек): полный экран занял бы канал надолго.
pub const SHARP_CELLS: usize = 100;
/// Столько же вдобавок к изменениям: иначе ролик в углу не дал бы дослать текст рядом.
pub const SHARP_BESIDE: usize = 12;

#[derive(Clone, Copy, PartialEq)]
enum Cell {
    Changed,
    /// Послана грубо, такой и осталась с этого времени.
    Rough(Instant),
    Sharp,
}

pub struct Cells {
    width: u32,
    height: u32,
    columns: u32,
    cells: Vec<Cell>,
}

impl Cells {
    /// Всё считается изменившимся.
    pub fn new(width: u32, height: u32) -> Self {
        let columns = width.div_ceil(CELL);
        let count = columns as usize * height.div_ceil(CELL) as usize;
        Self {
            width,
            height,
            columns,
            cells: vec![Cell::Changed; count],
        }
    }

    /// Область картинки, может выходить за края.
    pub fn mark(&mut self, r: Rect) {
        self.set(r, Cell::Changed);
    }

    /// Область показана грубо, даже если в ней ничего не менялось.
    pub fn blur(&mut self, r: Rect, now: Instant) {
        self.set(r, Cell::Rough(now));
    }

    fn set(&mut self, r: Rect, new: Cell) {
        let span = |from: i32, len: u32, side: u32| {
            let end = (i64::from(from) + i64::from(len)).clamp(0, side.into()) as u32;
            let from = from.max(0) as u32;
            match from < end {
                true => from / CELL..end.div_ceil(CELL),
                false => 0..0,
            }
        };
        for y in span(r.y, r.height, self.height) {
            for x in span(r.x, r.width, self.width) {
                self.cells[(y * self.columns + x) as usize] = new;
            }
        }
    }

    /// Что послать сейчас, и дальше это считается посланным.
    pub fn take_changed(&mut self, now: Instant) -> Vec<Rect> {
        self.take(usize::MAX, Cell::Rough(now), |c| c == Cell::Changed)
    }

    pub fn take_rested(&mut self, now: Instant, limit: usize) -> Vec<Rect> {
        self.take(limit, Cell::Sharp, |c| match c {
            Cell::Rough(since) => now.saturating_duration_since(since) >= REST,
            _ => false,
        })
    }

    fn take(&mut self, limit: usize, new: Cell, want: impl Fn(Cell) -> bool) -> Vec<Rect> {
        let mut mask = vec![false; self.cells.len()];
        let chosen = self.cells.iter_mut().zip(&mut mask);
        for (cell, m) in chosen.filter(|(c, _)| want(**c)).take(limit) {
            *cell = new;
            *m = true;
        }
        self.merge(&mask)
    }

    /// Соседние клетки строки одним прямоугольником, одинаковые строки друг под другом тоже.
    fn merge(&self, mask: &[bool]) -> Vec<Rect> {
        let mut out: Vec<Rect> = Vec::new();
        for (row, line) in (0..).zip(mask.chunks(self.columns.max(1) as usize)) {
            let y = row * CELL;
            let height = CELL.min(self.height - y);
            let mut x = 0;
            while x < line.len() {
                let run = line[x..].iter().take_while(|m| **m).count();
                if run == 0 {
                    x += 1;
                    continue;
                }
                let left = x as u32 * CELL;
                let width = (run as u32 * CELL).min(self.width - left);
                x += run;
                let above = out.iter_mut().rev().find(|r| {
                    (r.x as u32, r.width, r.y as u32 + r.height) == (left, width, y)
                        && r.height + height <= MAX_HEIGHT
                });
                match above {
                    Some(r) => r.height += height,
                    None => out.push(Rect {
                        x: left as i32,
                        y: y as i32,
                        width,
                        height,
                    }),
                }
            }
        }
        out
    }
}

/// Отличия двух снимков одного размера, клетками.
pub fn differ(old: &[u8], new: &[u8], width: u32, height: u32) -> Vec<Rect> {
    let cells = Cells::new(width, height);
    let line = (width as usize * 4).max(1);
    let step = CELL as usize * 4;
    let mut mask = vec![false; cells.cells.len()];
    let rows = old.chunks(line).zip(new.chunks(line));
    for (y, (a, b)) in rows.enumerate().filter(|(_, (a, b))| a != b) {
        let from = y / CELL as usize * cells.columns as usize;
        let parts = a.chunks(step).zip(b.chunks(step));
        for (m, (a, b)) in mask.iter_mut().skip(from).zip(parts) {
            *m |= a != b;
        }
    }
    cells.merge(&mask)
}

/// Уменьшает снимок усреднением. Каждая точка зависит только от своего места в исходном,
/// поэтому пересчитать можно и одну область: итог тот же, что у целого.
pub struct Shrinker {
    x: Vec<Span>,
    y: Vec<Span>,
}

/// Точки исходного снимка, которые покрывает одна точка картинки; доли крайних из 256.
struct Span {
    first: usize,
    last: usize,
    head: u32,
    tail: u32,
}

impl Span {
    fn weight(&self, i: usize) -> u32 {
        if i == self.first {
            self.head
        } else if i == self.last {
            self.tail
        } else {
            256
        }
    }
}

fn spans(from: u32, to: u32) -> Vec<Span> {
    let edge = |i: u32| u64::from(i) * u64::from(from) * 256 / u64::from(to);
    (0..to)
        .map(|i| {
            let (a, b) = (edge(i), edge(i + 1));
            let (first, last) = (a / 256, (b - 1) / 256);
            Span {
                first: first as usize,
                last: last as usize,
                head: (b.min((first + 1) * 256) - a) as u32,
                tail: (b - last * 256) as u32,
            }
        })
        .collect()
}

impl Shrinker {
    /// `None`: размер тот же. Увеличивать модуль не умеет.
    pub fn new(from: (u32, u32), to: (u32, u32)) -> Option<Self> {
        let fits = to.0 > 0 && to.1 > 0 && to.0 <= from.0 && to.1 <= from.1;
        (from != to && fits).then(|| Self {
            x: spans(from.0, to.0),
            y: spans(from.1, to.1),
        })
    }

    /// Область картинки, на которую влияет область снимка.
    pub fn affected(&self, r: Rect) -> Rect {
        let find = |spans: &[Span], from: i32, len: u32| {
            let (a, b) = (from.max(0) as usize, from.max(0) as usize + len as usize);
            let start = spans.partition_point(|s| s.last < a);
            let end = spans.partition_point(|s| s.first < b);
            (start as i32, end.saturating_sub(start) as u32)
        };
        let (x, width) = find(&self.x, r.x, r.width);
        let (y, height) = find(&self.y, r.y, r.height);
        Rect {
            x,
            y,
            width,
            height,
        }
    }

    pub fn apply(&self, from: &Image, to: &mut Image, area: Rect) {
        let line = from.width as usize * 4;
        let columns = area.x as usize..(area.x as usize + area.width as usize).min(self.x.len());
        let rows = area.y as usize..(area.y as usize + area.height as usize).min(self.y.len());
        let mut sums = vec![[0u32; 3]; columns.len()];
        for row in rows {
            let span = &self.y[row];
            let total: u32 = (span.first..=span.last).map(|y| span.weight(y)).sum();
            sums.fill([0; 3]);
            for y in span.first..=span.last {
                let Some(source) = from.bgra.get(y * line..(y + 1) * line) else {
                    return;
                };
                let wy = span.weight(y);
                for (sum, s) in sums.iter_mut().zip(&self.x[columns.clone()]) {
                    let mut part = [0u32; 3];
                    let mut wide = 0;
                    let points = source[s.first * 4..(s.last + 1) * 4]
                        .as_chunks::<4>()
                        .0
                        .iter();
                    for (x, p) in (s.first..).zip(points) {
                        let w = s.weight(x);
                        wide += w;
                        for c in 0..3 {
                            part[c] += u32::from(p[c]) * w;
                        }
                    }
                    for c in 0..3 {
                        // Сначала среднее по строке с запасом в 4 бита: суммы остаются в u32.
                        sum[c] += (part[c] * 16 / wide.max(1)) * wy;
                    }
                }
            }
            let at = (row * to.width as usize + columns.start) * 4;
            let Some(line) = to.bgra.get_mut(at..at + sums.len() * 4) else {
                return;
            };
            for (p, sum) in line.as_chunks_mut::<4>().0.iter_mut().zip(&sums) {
                for c in 0..3 {
                    p[c] = ((sum[c] / total.max(1) + 8) / 16).min(255) as u8;
                }
                p[3] = 255;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: i32, y: i32, width: u32, height: u32) -> Rect {
        Rect {
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn whole_screen() {
        let now = Instant::now();
        let mut c = Cells::new(1920, 1080);
        let all = c.take_changed(now);
        let want: Vec<_> = [(0, 256), (256, 256), (512, 256), (768, 256), (1024, 56)]
            .map(|(y, h)| rect(0, y, 1920, h))
            .into();
        assert_eq!(all, want);
        assert!(c.take_changed(now).is_empty());
    }

    #[test]
    fn edges() {
        let now = Instant::now();
        let mut c = Cells::new(200, 130);
        c.take_changed(now);
        for (r, want) in [
            (rect(63, 63, 2, 2), rect(0, 0, 128, 128)),
            (rect(64, 64, 64, 64), rect(64, 64, 64, 64)),
            (rect(199, 129, 1, 1), rect(192, 128, 8, 2)),
            (rect(-50, -50, 51, 51), rect(0, 0, 64, 64)),
            (rect(190, 0, 5000, 1), rect(128, 0, 72, 64)),
        ] {
            c.mark(r);
            assert_eq!(c.take_changed(now), [want], "{r:?}");
        }
        for r in [
            rect(200, 0, 5, 5),
            rect(-9, 0, 9, 9),
            rect(5, 5, 0, 0),
            rect(i32::MAX, i32::MIN, u32::MAX, 1),
        ] {
            c.mark(r);
            assert!(c.take_changed(now).is_empty(), "{r:?}");
        }
        // Две отдельные клетки в строке не склеиваются.
        c.mark(rect(0, 0, 1, 1));
        c.mark(rect(130, 0, 1, 1));
        assert_eq!(c.take_changed(now).len(), 2);
    }

    #[test]
    fn sharp_after_rest() {
        let now = Instant::now();
        let mut c = Cells::new(128, 64);
        c.take_changed(now);
        assert!(c.take_rested(now + REST / 2, SHARP_CELLS).is_empty());
        c.mark(rect(0, 0, 1, 1));
        c.take_changed(now + REST / 2);
        assert_eq!(
            c.take_rested(now + REST, SHARP_CELLS),
            [rect(64, 0, 64, 64)]
        );
        assert_eq!(
            c.take_rested(now + REST * 2, SHARP_CELLS),
            [rect(0, 0, 64, 64)]
        );
        assert!(c.take_rested(now + REST * 9, SHARP_CELLS).is_empty());
        c.mark(rect(0, 0, 128, 64));
        c.take_changed(now);
        assert_eq!(c.take_rested(now + REST, 1), [rect(0, 0, 64, 64)]);
        // Большой экран по частям, но весь.
        let mut c = Cells::new(1920, 1080);
        c.take_changed(now);
        let mut area = 0;
        for _ in 0..6 {
            let part = c.take_rested(now + REST, SHARP_CELLS);
            area += part.iter().map(|r| r.width * r.height).sum::<u32>();
        }
        assert_eq!(area, 1920 * 1080);
    }

    fn picture(width: u32, height: u32) -> Image {
        let mut seed = 1u32;
        let mut next = || {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
            (seed >> 16) as u8
        };
        let bgra = (0..width * height)
            .flat_map(|_| [next(), next(), next(), 255])
            .collect();
        Image {
            width,
            height,
            bgra,
        }
    }

    #[test]
    fn differences() {
        let a = picture(130, 70);
        let mut b = picture(130, 70);
        assert!(differ(&a.bgra, &b.bgra, 130, 70).is_empty());
        b.bgra[(65 * 130 + 129) * 4] ^= 1;
        let found = differ(&a.bgra, &b.bgra, 130, 70);
        assert_eq!(found, [rect(128, 64, 2, 6)]);
    }

    #[test]
    fn shrinking() {
        assert!(Shrinker::new((10, 10), (10, 10)).is_none());
        assert!(Shrinker::new((10, 10), (20, 5)).is_none());
        let flat = Image {
            width: 7,
            height: 5,
            bgra: [10, 200, 255, 0].repeat(35),
        };
        let mut to = Image {
            width: 3,
            height: 2,
            bgra: vec![0; 24],
        };
        let s = Shrinker::new((7, 5), (3, 2)).unwrap();
        s.apply(&flat, &mut to, rect(0, 0, 3, 2));
        assert_eq!(to.bgra, [10, 200, 255, 255].repeat(6));
        // Ровно вдвое: простое среднее четырёх.
        let from = Image {
            width: 2,
            height: 2,
            bgra: [[0; 4], [100; 4], [40; 4], [60; 4]].concat(),
        };
        let mut to = Image {
            width: 1,
            height: 1,
            bgra: vec![0; 4],
        };
        let s = Shrinker::new((2, 2), (1, 1)).unwrap();
        s.apply(&from, &mut to, rect(0, 0, 1, 1));
        assert_eq!(to.bgra, [50, 50, 50, 255]);
    }

    #[test]
    fn part_equals_whole() {
        let (from, to) = ((301, 173), (200, 115));
        let s = Shrinker::new(from, to).unwrap();
        let blank = || Image {
            width: to.0,
            height: to.1,
            bgra: vec![0; (to.0 * to.1 * 4) as usize],
        };
        let mut image = picture(from.0, from.1);
        let mut kept = blank();
        s.apply(&image, &mut kept, rect(0, 0, to.0, to.1));
        for (x, y) in [(0, 0), (300, 172), (77, 91)] {
            image.bgra[(y * from.0 as usize + x) * 4] ^= 0x80;
            let area = s.affected(rect(x as i32, y as i32, 1, 1));
            assert!(area.width <= 2 && area.height <= 2);
            s.apply(&image, &mut kept, area);
        }
        let mut whole = blank();
        s.apply(&image, &mut whole, rect(0, 0, to.0, to.1));
        assert!(kept.bgra == whole.bgra);
    }
}
