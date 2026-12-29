//! Координаты: общий стол, снятая область, картинка, живой поток.

use crate::types::{Display, Rect};
use homectl_module_sdk::{json, Fail, Value};
use std::fmt;

/// Больше этого `max_side` не бывает, значит, и сторон картинки тоже.
pub const MAX_SIDE: u32 = 4096;

pub fn display_json(all: &[Display]) -> Value {
    let one = |d: &Display| {
        json!({"display": d.number, "x": d.rect.x, "y": d.rect.y, "width": d.rect.width,
               "height": d.rect.height, "scale": d.scale, "primary": d.primary})
    };
    all.iter().map(one).collect()
}

/// Размер картинки при пределе `max_side`.
pub fn fit(width: u32, height: u32, max_side: u32) -> (u32, u32) {
    let (big, max) = (u64::from(width.max(height)), u64::from(max_side));
    if big <= max {
        return (width.max(1), height.max(1));
    }
    let side = |s: u32| ((2 * u64::from(s) * max + big) / (2 * big)).max(1) as u32;
    (side(width), side(height))
}

/// Середина точки `x` из `from`, пересчитанная на отрезок `to`.
fn middle(x: i64, from: u32, to: u32) -> i64 {
    (2 * x + 1) * i64::from(to) / (2 * i64::from(from))
}

fn inside(x: i64, size: u32) -> bool {
    (0..i64::from(size)).contains(&x)
}

/// Точка монитора по координатам живого потока.
pub fn from_unit(display: &Display, x: u16, y: u16) -> (i32, i32) {
    let r = display.rect;
    let at = |unit: u16, size: u32| (i64::from(unit) * i64::from(size) / 65536) as i32;
    (r.x + at(x, r.width), r.y + at(y, r.height))
}

/// `None`: точка на другом мониторе.
pub fn to_unit(display: &Display, x: i32, y: i32) -> Option<(u16, u16)> {
    let r = display.rect;
    let at = |x: i32, from: i32, size: u32| {
        let x = i64::from(x) - i64::from(from);
        // 65535 в потоке значит «на другом мониторе».
        inside(x, size).then(|| middle(x, size, 65536).min(65534) as u16)
    };
    Some((at(x, r.x, r.width)?, at(y, r.y, r.height)?))
}

/// Что снято и в каком размере: строка `view` из docs/screen.md, 2.1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct View {
    display: u32,
    monitor: Rect,
    /// От угла монитора.
    area: Rect,
    pub width: u32,
    pub height: u32,
}

impl View {
    pub fn whole(display: &Display, max_side: u32) -> Self {
        let monitor = display.rect;
        let area = Rect {
            x: 0,
            y: 0,
            ..monitor
        };
        Self {
            display: display.number,
            monitor,
            area,
            width: 0,
            height: 0,
        }
        .scaled(max_side)
    }

    pub fn scaled(self, max_side: u32) -> Self {
        let (width, height) = fit(self.area.width, self.area.height, max_side);
        Self {
            width,
            height,
            ..self
        }
    }

    pub fn parse(text: &str) -> Result<Self, Fail> {
        Self::read(text).ok_or_else(|| Fail::bad_args("view: строка неверна"))
    }

    fn read(text: &str) -> Option<Self> {
        let mut parts = text.split(':');
        if parts.next()? != "1" {
            return None;
        }
        let display = parts.next()?.parse().ok()?;
        let monitor = rect(parts.next()?)?;
        let area = rect(parts.next()?)?;
        let (width, height) = parts.next()?.split_once(',')?;
        let (width, height) = (width.parse().ok()?, height.parse().ok()?);
        let fits = parts.next().is_none()
            && within(area, monitor.width, monitor.height)
            && (1..=area.width.min(MAX_SIDE)).contains(&width)
            && (1..=area.height.min(MAX_SIDE)).contains(&height);
        fits.then_some(Self {
            display,
            monitor,
            area,
            width,
            height,
        })
    }

    /// Такой монитор всё ещё есть.
    pub fn check(&self, all: &[Display]) -> Result<(), Fail> {
        let same = |d: &Display| d.number == self.display && d.rect == self.monitor;
        if all.iter().any(same) {
            return Ok(());
        }
        Err(Fail::new("view_changed", "мониторы изменились"))
    }

    /// Часть картинки `"x,y,ширина,высота"` как новый снимок в полном размере.
    pub fn zoom(&self, area: &str) -> Result<Self, Fail> {
        let part = rect(area).filter(|r| within(*r, self.width, self.height));
        let part = part.ok_or_else(|| Fail::bad_args("area: нужна часть картинки view"))?;
        // Наружу: точка картинки, задетая краем, входит целиком.
        let cut = |x: i32, len: u32, image: u32, real: u32| {
            let (x, image, real) = (x as u64, u64::from(image), u64::from(real));
            let from = x * real / image;
            let to = ((x + u64::from(len)) * real).div_ceil(image);
            (from as i32, (to - from) as u32)
        };
        let (x, width) = cut(part.x, part.width, self.width, self.area.width);
        let (y, height) = cut(part.y, part.height, self.height, self.area.height);
        let area = Rect {
            x: self.area.x + x,
            y: self.area.y + y,
            width,
            height,
        };
        Ok(Self { area, ..*self }.scaled(MAX_SIDE))
    }

    pub fn monitor(&self) -> Rect {
        self.monitor
    }

    pub fn is_whole(&self) -> bool {
        (self.area.width, self.area.height) == (self.monitor.width, self.monitor.height)
    }

    /// Снятая область на общем столе.
    pub fn region(&self) -> Rect {
        Rect {
            x: self.monitor.x + self.area.x,
            y: self.monitor.y + self.area.y,
            ..self.area
        }
    }

    /// Точка стола под точкой картинки.
    pub fn point(&self, x: u32, y: u32) -> Option<(i32, i32)> {
        let r = self.region();
        (x < self.width && y < self.height).then(|| {
            (
                r.x + middle(x.into(), self.width, r.width) as i32,
                r.y + middle(y.into(), self.height, r.height) as i32,
            )
        })
    }

    /// Точка картинки над точкой стола; `None`: вне картинки.
    pub fn image_point(&self, x: i32, y: i32) -> Option<(u32, u32)> {
        let r = self.region();
        let (x, y) = (i64::from(x) - i64::from(r.x), i64::from(y) - i64::from(r.y));
        (inside(x, r.width) && inside(y, r.height)).then(|| {
            (
                middle(x, r.width, self.width) as u32,
                middle(y, r.height, self.height) as u32,
            )
        })
    }
}

impl fmt::Display for View {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (m, a) = (self.monitor, self.area);
        write!(
            f,
            "1:{}:{},{},{},{}:{},{},{},{}:{},{}",
            self.display,
            m.x,
            m.y,
            m.width,
            m.height,
            a.x,
            a.y,
            a.width,
            a.height,
            self.width,
            self.height
        )
    }
}

/// Стол Windows не выходит за ±32768: с такими числами дальше ничего не переполнится.
fn rect(text: &str) -> Option<Rect> {
    let mut parts = text.split(',');
    let mut next = |range: std::ops::RangeInclusive<i32>| {
        let n: i32 = parts.next()?.parse().ok()?;
        range.contains(&n).then_some(n)
    };
    let r = Rect {
        x: next(-32768..=32768)?,
        y: next(-32768..=32768)?,
        width: next(1..=65536)? as u32,
        height: next(1..=65536)? as u32,
    };
    parts.next().is_none().then_some(r)
}

fn within(r: Rect, width: u32, height: u32) -> bool {
    r.x >= 0 && r.y >= 0 && r.x as u32 + r.width <= width && r.y as u32 + r.height <= height
}

#[cfg(test)]
mod tests {
    use super::*;

    fn display(number: u32, x: i32, y: i32, width: u32, height: u32) -> Display {
        Display {
            number,
            rect: Rect {
                x,
                y,
                width,
                height,
            },
            scale: 100,
            primary: number == 1,
        }
    }

    #[test]
    fn sizes() {
        assert_eq!(fit(1920, 1080, 1568), (1568, 882));
        assert_eq!(fit(1080, 1920, 1568), (882, 1568));
        // Не увеличивает и не теряет сторону.
        assert_eq!(fit(800, 600, 1568), (800, 600));
        assert_eq!(fit(5000, 1, 200), (200, 1));
    }

    #[test]
    fn view_round_trip() {
        let text = "1:1:0,0,1920,1080:0,0,1920,1080:1568,882";
        let main = display(1, 0, 0, 1920, 1080);
        let view = View::whole(&main, 1568);
        assert_eq!(view.to_string(), text);
        assert_eq!(View::parse(text).unwrap(), view);
        assert_eq!(view.point(512, 300), Some((627, 367)));
        assert_eq!(view.point(1567, 881), Some((1919, 1079)));
        assert_eq!((view.point(1568, 0), view.point(0, 882)), (None, None));

        view.check(&[main]).unwrap();
        for other in [display(2, 0, 0, 1920, 1080), display(1, 0, 0, 1600, 900)] {
            assert_eq!(view.check(&[other]).unwrap_err().code, "view_changed");
        }
    }

    #[test]
    fn view_left_of_main() {
        let view = View::whole(&display(2, -2560, -300, 2560, 1440), 1280);
        assert_eq!((view.width, view.height), (1280, 720));
        assert_eq!(view.point(0, 0), Some((-2559, -299)));
        assert_eq!(view.point(1279, 719), Some((-1, 1139)));
        assert_eq!(view.image_point(-1, 1139), Some((1279, 719)));
        assert_eq!(view.image_point(0, 0), None);
        assert_eq!(view.image_point(-2561, 0), None);
        for (x, y) in [(0, 0), (17, 333), (1279, 719)] {
            let (a, b) = view.point(x, y).unwrap();
            assert_eq!(view.image_point(a, b), Some((x, y)));
        }

        let part = view.zoom("100,200,300,20").unwrap();
        assert_eq!(
            part.to_string(),
            "1:2:-2560,-300,2560,1440:200,400,600,40:600,40"
        );
        assert_eq!(part.point(0, 0), Some((-2360, 100)));
        assert!(view.is_whole() && !part.is_whole());
        // Область внутри области.
        let deep = part.zoom("599,39,1,1").unwrap();
        assert_eq!(deep.point(0, 0), Some((-1761, 139)));
    }

    #[test]
    fn zoom_covers_touched_points() {
        let view = View::whole(&display(1, 0, 0, 1920, 1080), 1568);
        let part = view.zoom("1567,881,1,1").unwrap().region();
        assert_eq!(
            (part.x, part.y, part.width, part.height),
            (1918, 1078, 2, 2)
        );
        for bad in [
            "",
            "0,0,0,1",
            "0,0,1569,1",
            "-1,0,5,5",
            "1,1,1",
            "1,1,1,1,1",
            "a,0,1,1",
        ] {
            assert_eq!(view.zoom(bad).unwrap_err().code, "bad_args", "{bad}");
        }
    }

    #[test]
    fn bad_views() {
        for bad in [
            "",
            "2:1:0,0,1920,1080:0,0,1920,1080:1568,882",
            "1:1:0,0,1920,1080:0,0,1920,1080:1568",
            "1:1:0,0,1920,1080:0,0,1920,1080:1568,882:1",
            "1:1:0,0,1920,1080:0,0,1920,1080:0,882",
            "1:1:0,0,1920,1080:0,0,1920,1080:1921,1080",
            "1:1:0,0,1920,1080:1,0,1920,1080:1568,882",
            "1:1:0,0,1920,1080:-1,0,10,10:10,10",
            "1:1:0,0,99999999,1080:0,0,10,10:10,10",
            "1:1:2147483647,0,1920,1080:0,0,10,10:10,10",
            "1:-1:0,0,1920,1080:0,0,10,10:10,10",
        ] {
            assert_eq!(View::parse(bad).unwrap_err().code, "bad_args", "{bad}");
        }
    }

    #[test]
    fn units() {
        let d = display(2, -1920, -5, 1920, 1080);
        for (x, y) in [(-1920, -5), (-1, 1074), (-777, 500)] {
            let (a, b) = to_unit(&d, x, y).unwrap();
            assert_eq!(from_unit(&d, a, b), (x, y));
        }
        assert_eq!(from_unit(&d, 65535, 65535), (-1, 1074));
        assert_eq!(to_unit(&d, 0, 0), None);
        assert_eq!(to_unit(&d, -1, 1075), None);
        // Самый широкий возможный стол: признак «другой монитор» не получается.
        let wide = display(1, 0, 0, 65536, 1);
        assert_eq!(to_unit(&wide, 65535, 0).unwrap().0, 65534);
    }

    #[test]
    fn json_of_displays() {
        assert_eq!(
            display_json(&[display(1, 0, 0, 1920, 1080)]),
            json!([{"display": 1, "x": 0, "y": 0, "width": 1920, "height": 1080,
                    "scale": 100, "primary": true}])
        );
    }
}
