//! Место и вид курсора. Способ один при любом захвате: в снимок GDI курсор не попадает,
//! а DXGI отдаёт его форму по-своему.

use crate::{
    gdi::Canvas,
    tiles::Shrinker,
    types::{Image, Rect},
    wire,
};
use windows::Win32::{
    Foundation::RECT,
    Graphics::Gdi::{
        DeleteObject, FillRect, GetObjectW, GetStockObject, BITMAP, BLACK_BRUSH, HBRUSH,
        WHITE_BRUSH,
    },
    UI::WindowsAndMessaging::{
        CopyIcon, DestroyIcon, DrawIconEx, GetCursorInfo, GetIconInfo, CURSORINFO, CURSOR_SHOWING,
        DI_NORMAL, HCURSOR, HICON, ICONINFO,
    },
};

const MAX_SIDE: u32 = 128;

pub struct Cursor {
    pub x: i32,
    pub y: i32,
    /// Ноль: скрыт. Меняется вместе с видом.
    pub handle: isize,
}

pub fn now() -> Option<Cursor> {
    let mut info = CURSORINFO {
        cbSize: size_of::<CURSORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: указатель на локальную переменную верного размера.
    unsafe { GetCursorInfo(&mut info) }.ok()?;
    let shown = info.flags.0 & CURSOR_SHOWING.0 != 0;
    Some(Cursor {
        x: info.ptScreenPos.x,
        y: info.ptScreenPos.y,
        handle: if shown { info.hCursor.0 as isize } else { 0 },
    })
}

/// Готовая запись потока; не разобрать вид: курсор считается скрытым.
pub fn shape(handle: isize) -> Vec<u8> {
    let hidden = || wire::cursor_shape((0, 0), (0, 0), &[]);
    if handle == 0 {
        return hidden();
    }
    draw(HCURSOR(handle as *mut _)).unwrap_or_else(hidden)
}

fn draw(cursor: HCURSOR) -> Option<Vec<u8>> {
    // SAFETY: рисуем свою копию (чужой курсор могут удалить), растры из GetIconInfo удаляем.
    let (width, height, hot, black, white) = unsafe {
        let copy = Icon(CopyIcon(cursor.into()).ok()?);
        let mut info = ICONINFO::default();
        GetIconInfo(copy.0, &mut info).ok()?;
        let mut size = BITMAP::default();
        let coloured = !info.hbmColor.is_invalid();
        let bitmap = if coloured {
            info.hbmColor
        } else {
            info.hbmMask
        };
        let got = GetObjectW(
            bitmap.into(),
            size_of::<BITMAP>() as i32,
            Some((&raw mut size).cast()),
        );
        let _ = DeleteObject(info.hbmMask.into());
        if coloured {
            let _ = DeleteObject(info.hbmColor.into());
        }
        if got == 0 || !(1..=1024).contains(&size.bmWidth) || !(1..=2048).contains(&size.bmHeight) {
            return None;
        }
        // У одноцветного две маски одна под другой.
        let height = size.bmHeight as u32 / if coloured { 1 } else { 2 };
        let width = size.bmWidth as u32;
        let on = |brush| -> Option<Vec<u8>> {
            let mut canvas = Canvas::new(width, height).ok()?;
            let all = RECT {
                left: 0,
                top: 0,
                right: width as i32,
                bottom: height as i32,
            };
            FillRect(canvas.dc(), &all, HBRUSH(GetStockObject(brush).0));
            DrawIconEx(
                canvas.dc(),
                0,
                0,
                copy.0,
                width as i32,
                height as i32,
                0,
                None,
                DI_NORMAL,
            )
            .ok()?;
            Some(canvas.pixels().to_vec())
        };
        let hot = (info.xHotspot, info.yHotspot);
        (width, height, hot, on(BLACK_BRUSH)?, on(WHITE_BRUSH)?)
    };
    let mut rgba = blend(&black, &white, width as usize);
    let (mut size, mut hot) = ((width, height), hot);
    let side = width.max(height);
    if side > MAX_SIDE {
        let less = |v: u32| (v * MAX_SIDE / side).max(1);
        let to = (less(width), less(height));
        rgba = reduce(rgba, size, to)?;
        hot = (hot.0 * MAX_SIDE / side, hot.1 * MAX_SIDE / side);
        size = to;
    }
    let hot = (hot.0.min(size.0 - 1), hot.1.min(size.1 - 1));
    Some(wire::cursor_shape(size, hot, &rgba))
}

struct Icon(HICON);
impl Drop for Icon {
    fn drop(&mut self) {
        // SAFETY: своя копия, больше не используется.
        let _ = unsafe { DestroyIcon(self.0) };
    }
}

/// Прозрачность из двух рисунков: на чёрном и на белом. Точки, которые переворачивают цвет
/// под собой, браузеру не передать: они чёрные с белым ободком, видны на любом фоне.
fn blend(black: &[u8], white: &[u8], width: usize) -> Vec<u8> {
    let mut rgba = vec![0; black.len()];
    let mut turned = Vec::new();
    let pairs = black
        .as_chunks::<4>()
        .0
        .iter()
        .zip(white.as_chunks::<4>().0.iter());
    for (i, (p, (b, w))) in rgba
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(pairs)
        .enumerate()
    {
        if b[1] > w[1] {
            p[3] = 255;
            turned.push(i);
            continue;
        }
        let alpha = 255 - (0..3).map(|c| w[c].saturating_sub(b[c])).max().unwrap_or(0);
        let full = |v: u8| (u32::from(v) * 255 / u32::from(alpha.max(1))).min(255) as u8;
        p.copy_from_slice(&[full(b[2]), full(b[1]), full(b[0]), alpha]);
    }
    let height = rgba.len() / 4 / width.max(1);
    for i in turned {
        let (x, y) = (i % width, i / width);
        for ny in y.saturating_sub(1)..(y + 2).min(height) {
            for nx in x.saturating_sub(1)..(x + 2).min(width) {
                let at = (ny * width + nx) * 4;
                if rgba[at + 3] == 0 {
                    rgba[at..at + 4].fill(255);
                }
            }
        }
    }
    rgba
}

/// Крупный курсор уменьшается: цвет и прозрачность отдельно, потому что усреднение
/// четвёртый байт не трогает.
fn reduce(rgba: Vec<u8>, from: (u32, u32), to: (u32, u32)) -> Option<Vec<u8>> {
    let shrinker = Shrinker::new(from, to)?;
    let run = |bgra: Vec<u8>| {
        let source = Image {
            width: from.0,
            height: from.1,
            bgra,
        };
        let mut small = Image {
            width: to.0,
            height: to.1,
            bgra: vec![0; to.0 as usize * to.1 as usize * 4],
        };
        let all = Rect {
            x: 0,
            y: 0,
            width: to.0,
            height: to.1,
        };
        shrinker.apply(&source, &mut small, all);
        small.bgra
    };
    let alpha = rgba
        .as_chunks::<4>()
        .0
        .iter()
        .flat_map(|p| [p[3]; 4])
        .collect();
    let (mut colour, alpha) = (run(rgba), run(alpha));
    for (c, a) in colour
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(alpha.as_chunks::<4>().0.iter())
    {
        c[3] = a[0];
    }
    Some(colour)
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::WindowsAndMessaging::{LoadCursorW, IDC_ARROW, IDC_IBEAM};

    #[test]
    fn blending() {
        // Прозрачная, белая, полупрозрачная красная, переворачивающая, прозрачная.
        let black = [[0; 4], [255; 4], [0, 0, 127, 0], [255; 4], [0; 4]].concat();
        let white = [[255; 4], [255; 4], [128, 128, 255, 0], [0; 4], [255; 4]].concat();
        let rgba = blend(&black, &white, 5);
        let points: Vec<&[u8]> = rgba.chunks(4).collect();
        assert_eq!(points[0][3], 0);
        assert_eq!(points[1], [255; 4]);
        assert_eq!(points[2], [255, 0, 0, 127]);
        assert_eq!(points[3], [0, 0, 0, 255]);
        assert_eq!(points[4], [255; 4]);
    }

    #[test]
    fn system_cursors() {
        for name in [IDC_ARROW, IDC_IBEAM] {
            // SAFETY: встроенные курсоры, освобождать не надо.
            let cursor = unsafe { LoadCursorW(None, name) }.unwrap();
            let r = shape(cursor.0 as isize);
            let side = |i: usize| u32::from(u16::from_le_bytes([r[i], r[i + 1]]));
            let (width, height) = (side(5), side(7));
            assert!((8..=128).contains(&width) && (8..=128).contains(&height));
            assert!(side(9) < width && side(11) < height);
            assert_eq!(r.len(), 13 + (width * height * 4) as usize);
            let solid = r[13..].chunks(4).filter(|p| p[3] == 255).count();
            assert!(solid > 5 && solid < (width * height / 2) as usize);
        }
        assert_eq!(shape(0).len(), 13);
    }
}
