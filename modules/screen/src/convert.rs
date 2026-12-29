//! BGRA → NV12: BT.709, яркость 16–235. Те же цвета названы в SPS (`avc.rs`).

use crate::{
    tiles::Cells,
    types::{Image, Rect},
};
use std::time::Instant;

/// Картинка для кодера. Помнит, что в ней устарело, и пересчитывает только это.
pub struct Nv12 {
    /// Чётные: лишняя точка повторяет край.
    pub width: u32,
    pub height: u32,
    stale: Cells,
    /// Пуста, пока картинку не просили или пока она у кодера.
    pub bytes: Vec<u8>,
}

impl Nv12 {
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            width: width.next_multiple_of(2),
            height: height.next_multiple_of(2),
            stale: Cells::new(width, height),
            bytes: Vec::new(),
        }
    }

    pub fn mark(&mut self, r: Rect) {
        self.stale.mark(r);
    }

    /// Всё устарело.
    pub fn forget(&mut self) {
        self.bytes = Vec::new();
    }

    /// Размеры `image` те же, что в `new`.
    pub fn update(&mut self, image: &Image) {
        let size = self.width as usize * self.height as usize * 3 / 2;
        if self.bytes.len() != size {
            self.bytes = vec![0; size];
            self.stale = Cells::new(image.width, image.height);
        }
        for r in self.stale.take_changed(Instant::now()) {
            convert(image, r, self.width as usize, &mut self.bytes);
        }
    }
}

/// Угол области на чётном месте: клетки по 64 точки.
fn convert(image: &Image, area: Rect, width: usize, out: &mut [u8]) {
    let line = image.width as usize * 4;
    let (x, y) = (area.x as usize, area.y as usize);
    let (columns, rows) = (area.width as usize, area.height as usize);
    // Лишняя точка есть только у правого края картинки нечётной ширины.
    let end = match x + columns == image.width as usize {
        true => width,
        false => x + columns,
    };
    let split = out.len() / 3 * 2;
    let (luma, colour) = out.split_at_mut(split);
    let row = |y: usize| {
        let from = y * line + x * 4;
        image
            .bgra
            .get(from..from + columns * 4)
            .unwrap_or_default()
            .as_chunks::<4>()
            .0
    };
    for y in (y..y + rows).step_by(2) {
        let (a, b) = (row(y), row((y + 1).min(image.height as usize - 1)));
        for (y, p) in [(y, a), (y + 1, b)] {
            let to = &mut luma[y * width + x..y * width + end];
            for (to, p) in to.iter_mut().zip(p) {
                *to = bright(p);
            }
            if let (Some(last), Some(to)) = (p.last(), to.get_mut(p.len())) {
                *to = bright(last);
            }
        }
        let to = &mut colour[y / 2 * width + x..y / 2 * width + end];
        let to = to.as_chunks_mut::<2>().0;
        let ((a, a1), (b, b1)) = (a.as_chunks::<2>(), b.as_chunks::<2>());
        for ((to, a), b) in to.iter_mut().zip(a).zip(b) {
            *to = tint(&a[0], &a[1], &b[0], &b[1]);
        }
        if let ([a1], [b1], Some(to)) = (a1, b1, to.get_mut(a.len())) {
            *to = tint(a1, a1, b1, b1);
        }
    }
}

fn bright(p: &[u8; 4]) -> u8 {
    let [b, g, r, _] = p.map(u32::from);
    // 16,5 · 256: сдвиг яркости и половина для округления.
    ((47 * r + 157 * g + 16 * b + 4224) >> 8) as u8
}

/// Один цвет на четыре точки.
fn tint(a: &[u8; 4], b: &[u8; 4], c: &[u8; 4], d: &[u8; 4]) -> [u8; 2] {
    let sum = |i: usize| i32::from(a[i]) + i32::from(b[i]) + i32::from(c[i]) + i32::from(d[i]);
    let (b, g, r) = (sum(0), sum(1), sum(2));
    // 128,5 · 1024.
    let u = (112 * b - 87 * g - 25 * r + 131_584) >> 10;
    let v = (112 * r - 102 * g - 10 * b + 131_584) >> 10;
    [u as u8, v as u8]
}

#[cfg(test)]
pub mod tests {
    use super::*;

    fn image(width: u32, height: u32, point: impl Fn(u32, u32) -> [u8; 3]) -> Image {
        let one = |i: u32| {
            let [b, g, r] = point(i % width, i / width);
            [b, g, r, 255]
        };
        Image {
            width,
            height,
            bgra: (0..width * height).flat_map(one).collect(),
        }
    }

    #[test]
    fn colours() {
        // B, G, R → Y, U, V по BT.709.
        for (bgr, want) in [
            ([0, 0, 0], [16, 128, 128]),
            ([255, 255, 255], [235, 128, 128]),
            ([128, 128, 128], [126, 128, 128]),
            ([0, 0, 255], [63, 102, 240]),
            ([0, 255, 0], [173, 42, 26]),
            ([255, 0, 0], [32, 240, 118]),
        ] {
            let mut n = Nv12::new(2, 2);
            n.update(&image(2, 2, |_, _| bgr));
            let near = n.bytes.iter().zip([0, 0, 0, 0, 1, 2]);
            for (got, i) in near {
                assert!(got.abs_diff(want[i]) <= 1, "{bgr:?}: {:?}", n.bytes);
            }
        }
    }

    #[test]
    fn odd_sides_repeat_edge() {
        let i = image(3, 3, |x, y| [(x * 40 + y * 90) as u8; 3]);
        let mut n = Nv12::new(3, 3);
        n.update(&i);
        assert_eq!((n.width, n.height, n.bytes.len()), (4, 4, 24));
        let y = |x: usize, y: usize| n.bytes[y * 4 + x];
        for k in 0..4 {
            assert_eq!((y(3, k), y(k, 3)), (y(2, k), y(k, 2)));
        }
        assert!(y(0, 0) < y(1, 0) && y(0, 0) < y(0, 1));
        assert!(n.bytes[16..].iter().all(|c| *c == 128));
    }

    #[test]
    fn only_marked_is_converted() {
        let (black, white) = (
            image(200, 130, |_, _| [0; 3]),
            image(200, 130, |_, _| [255; 3]),
        );
        let mut n = Nv12::new(200, 130);
        n.update(&black);
        n.update(&white);
        assert!(n.bytes[..200 * 130].iter().all(|y| *y == 16));
        n.mark(Rect {
            x: 199,
            y: 129,
            width: 1,
            height: 1,
        });
        n.update(&white);
        for (i, y) in n.bytes[..200 * 130].iter().enumerate() {
            let inside = i % 200 >= 192 && i / 200 >= 128;
            assert_eq!(*y, if inside { 235 } else { 16 }, "{i}");
        }
        // Клетка посередине: соседи не задеты.
        let mut n = Nv12::new(200, 130);
        n.update(&black);
        n.mark(Rect {
            x: 70,
            y: 70,
            width: 1,
            height: 1,
        });
        n.update(&white);
        for (i, y) in n.bytes[..200 * 130].iter().enumerate() {
            let inside = (64..128).contains(&(i % 200)) && (64..128).contains(&(i / 200));
            assert_eq!(
                *y,
                if inside { 235 } else { 16 },
                "{}, {}",
                i % 200,
                i / 200
            );
        }
        // Пропавшая картинка считается заново целиком.
        n.forget();
        n.update(&white);
        assert!(n.bytes[..200 * 130].iter().all(|y| *y == 235));
    }
}
