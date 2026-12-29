//! Мониторы и одиночные снимки. Всё через GDI: DXGI создаётся четверть секунды.

use crate::{
    gdi::Grabber,
    tiles::Shrinker,
    types::{Display, Image, Rect},
};
use homectl_module_sdk::Fail;
use windows::{
    core::BOOL,
    Win32::{
        Foundation::{LPARAM, RECT},
        Graphics::Gdi::{EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO},
        UI::{
            HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI},
            WindowsAndMessaging::MONITORINFOF_PRIMARY,
        },
    },
};

pub fn displays() -> Result<Vec<Display>, Fail> {
    let mut all: Vec<Display> = Vec::new();
    // SAFETY: `add` вызывается только внутри этого вызова, пока `all` жив.
    let ok = unsafe { EnumDisplayMonitors(None, None, Some(add), LPARAM(&raw mut all as isize)) };
    ok.ok().map_err(|e| failed("EnumDisplayMonitors", &e))?;
    if all.is_empty() {
        return Err(Fail::new("no_display", "мониторов нет"));
    }
    Ok(all)
}

unsafe extern "system" fn add(monitor: HMONITOR, _: HDC, _: *mut RECT, all: LPARAM) -> BOOL {
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    let (mut dpi, mut same) = (96, 96);
    // SAFETY: `all` передан из `displays`, остальное локальные переменные верного размера.
    unsafe {
        if !GetMonitorInfoW(monitor, &mut info).as_bool() {
            return true.into();
        }
        // Ошибка оставляет 96, то есть 100 %.
        let _ = GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi, &mut same);
        let all = &mut *(all.0 as *mut Vec<Display>);
        all.push(Display {
            number: all.len() as u32 + 1,
            rect: rect(&info.rcMonitor),
            scale: (dpi * 100 + 48) / 96,
            primary: info.dwFlags & MONITORINFOF_PRIMARY != 0,
        });
    }
    true.into()
}

pub fn rect(r: &RECT) -> Rect {
    Rect {
        x: r.left,
        y: r.top,
        width: r.right.abs_diff(r.left),
        height: r.bottom.abs_diff(r.top),
    }
}

/// Область общего стола.
pub fn grab(area: Rect) -> Result<Image, Fail> {
    let mut grabber = Grabber::new(area)?;
    let bgra = grabber.take()?.to_vec();
    Ok(Image {
        width: area.width,
        height: area.height,
        bgra,
    })
}

pub fn shrink(image: Image, width: u32, height: u32) -> Image {
    let Some(s) = Shrinker::new((image.width, image.height), (width, height)) else {
        return image;
    };
    let mut to = Image {
        width,
        height,
        bgra: vec![0; width as usize * height as usize * 4],
    };
    let all = Rect {
        x: 0,
        y: 0,
        width,
        height,
    };
    s.apply(&image, &mut to, all);
    to
}

pub fn failed(what: &str, e: &windows::core::Error) -> Fail {
    Fail::internal(format!("{what}: {}", e.message()))
}
