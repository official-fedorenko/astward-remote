//! Захват через GDI.

use crate::{capture::failed, types::Rect};
use homectl_module_sdk::Fail;
use windows::{
    core::Error,
    Win32::Graphics::Gdi::{
        BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GdiFlush, GetDC,
        ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, CAPTUREBLT, DIB_RGB_COLORS,
        HBITMAP, HDC, HGDIOBJ, SRCCOPY,
    },
};

/// Больше двух мониторов 8K: защита от нелепых размеров, а не от настоящих экранов.
const MAX_PIXELS: u64 = 80_000_000;

/// Холст в памяти, к которому есть прямой доступ.
pub struct Canvas {
    dc: HDC,
    bitmap: HBITMAP,
    old: HGDIOBJ,
    bits: *mut u8,
    len: usize,
}

impl Canvas {
    pub fn new(width: u32, height: u32) -> Result<Self, Fail> {
        let pixels = u64::from(width) * u64::from(height);
        if pixels == 0 || pixels > MAX_PIXELS {
            return Err(Fail::internal("размер снимка"));
        }
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width as i32,
                // Минус: строки сверху вниз.
                biHeight: -(height as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        // SAFETY: указатели на локальные переменные; созданное освобождает `Drop` или ветка ошибки.
        unsafe {
            let dc = CreateCompatibleDC(None);
            if dc.is_invalid() {
                return Err(last("CreateCompatibleDC"));
            }
            match CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0) {
                Ok(bitmap) if !bits.is_null() => Ok(Self {
                    dc,
                    bitmap,
                    old: SelectObject(dc, bitmap.into()),
                    bits: bits.cast(),
                    len: pixels as usize * 4,
                }),
                other => {
                    if let Ok(bitmap) = other {
                        let _ = DeleteObject(bitmap.into());
                    }
                    let _ = DeleteDC(dc);
                    Err(last("CreateDIBSection"))
                }
            }
        }
    }

    pub fn dc(&self) -> HDC {
        self.dc
    }

    pub fn pixels(&mut self) -> &mut [u8] {
        // SAFETY: столько байт выделил CreateDIBSection, живут они вместе с `self`; рисование
        // закончено до чтения.
        unsafe {
            let _ = GdiFlush();
            std::slice::from_raw_parts_mut(self.bits, self.len)
        }
    }
}

impl Drop for Canvas {
    fn drop(&mut self) {
        // SAFETY: созданы в `new` и больше не используются.
        unsafe {
            SelectObject(self.dc, self.old);
            let _ = DeleteObject(self.bitmap.into());
            let _ = DeleteDC(self.dc);
        }
    }
}

/// Снимает одну и ту же область, не создавая всё заново.
pub struct Grabber {
    area: Rect,
    canvas: Canvas,
}

impl Grabber {
    pub fn new(area: Rect) -> Result<Self, Fail> {
        let canvas = Canvas::new(area.width, area.height)?;
        Ok(Self { area, canvas })
    }

    /// BGRA без отступов, действительны до следующего вызова.
    pub fn take(&mut self) -> Result<&[u8], Fail> {
        let a = self.area;
        // SAFETY: контекст экрана отдаётся сразу после копирования.
        unsafe {
            let screen = GetDC(None);
            if screen.is_invalid() {
                return Err(last("GetDC"));
            }
            let (width, height) = (a.width as i32, a.height as i32);
            let how = SRCCOPY | CAPTUREBLT;
            let done = BitBlt(
                self.canvas.dc(),
                0,
                0,
                width,
                height,
                Some(screen),
                a.x,
                a.y,
                how,
            );
            ReleaseDC(None, screen);
            done.map_err(|e| failed("BitBlt", &e))?;
        }
        let pixels = self.canvas.pixels();
        opaque(pixels);
        Ok(pixels)
    }
}

/// Четвёртый байт у GDI и DXGI разный и ничего не значит, а снимки сравниваются целиком.
pub fn opaque(bgra: &mut [u8]) {
    for p in bgra.as_chunks_mut::<4>().0.iter_mut() {
        p[3] = 255;
    }
}

fn last(what: &str) -> Fail {
    failed(what, &Error::from_thread())
}
