//! Захват через GDI.

use crate::{Display, Image};
use homectl_module_sdk::Fail;
use std::{io, mem::zeroed, ptr};
use windows_sys::Win32::{
    Foundation::{HANDLE, LPARAM, RECT},
    Graphics::Gdi::{
        BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, EnumDisplayMonitors,
        GdiFlush, GetDC, GetMonitorInfoW, ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER,
        BI_RGB, CAPTUREBLT, DIB_RGB_COLORS, HDC, HMONITOR, MONITORINFOEXW, SRCCOPY,
    },
    System::{
        RemoteDesktop::ProcessIdToSessionId,
        StationsAndDesktops::{
            CloseDesktop, GetUserObjectInformationW, OpenInputDesktop, DESKTOP_READOBJECTS,
            UOI_NAME,
        },
    },
    UI::{
        HiDpi::{SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2},
        WindowsAndMessaging::MONITORINFOF_PRIMARY,
    },
};

pub struct Screen(());

impl Screen {
    pub fn open() -> Result<Self, Fail> {
        let mut session = 0;
        // SAFETY: указатель на локальную переменную.
        let known = unsafe { ProcessIdToSessionId(std::process::id(), &mut session) } != 0;
        if known && session == 0 {
            return Err(Fail::new(
                "no_user_session",
                "у служб нет экрана: снимок делается только из сессии пользователя",
            ));
        }
        if !on_user_desktop() {
            return Err(Fail::new(
                "screen_locked",
                "экран заблокирован или показывает запрос прав администратора",
            ));
        }
        // Иначе при масштабе не 100% Windows отдаёт уменьшенные размеры и часть экрана.
        // SAFETY: нет указателей; отказ на старых Windows не мешает снимку.
        unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        Ok(Self(()))
    }

    pub fn displays(&self) -> Result<Vec<Display>, Fail> {
        let mut all: Vec<Display> = Vec::new();
        // SAFETY: `add` вызывается только внутри этого вызова, пока `all` жив.
        let ok = unsafe {
            EnumDisplayMonitors(
                ptr::null_mut(),
                ptr::null(),
                Some(add),
                &raw mut all as LPARAM,
            )
        };
        if ok == 0 {
            return Err(failed("EnumDisplayMonitors"));
        }
        Ok(all)
    }

    pub fn grab(&self, area: &Display) -> Result<Image, Fail> {
        let (width, height) = (area.width as i32, area.height as i32);
        // SAFETY: у каждого вызова проверяется результат, `Drop` освобождает созданное,
        // `bits` указывает на width * height * 4 байт, пока жива картинка.
        unsafe {
            let screen = ScreenDc(GetDC(ptr::null_mut()));
            if screen.0.is_null() {
                return Err(failed("GetDC"));
            }
            let memory = MemoryDc(CreateCompatibleDC(screen.0));
            if memory.0.is_null() {
                return Err(failed("CreateCompatibleDC"));
            }
            let mut info: BITMAPINFO = zeroed();
            info.bmiHeader = BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                // Минус: строки сверху вниз.
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                ..zeroed()
            };
            let mut bits = ptr::null_mut();
            let bitmap = Bitmap(CreateDIBSection(
                screen.0,
                &info,
                DIB_RGB_COLORS,
                &mut bits,
                ptr::null_mut(),
                0,
            ));
            if bitmap.0.is_null() || bits.is_null() {
                return Err(failed("CreateDIBSection"));
            }
            let old = SelectObject(memory.0, bitmap.0);
            let copied = BitBlt(
                memory.0,
                0,
                0,
                width,
                height,
                screen.0,
                area.x,
                area.y,
                SRCCOPY | CAPTUREBLT,
            );
            let error = failed("BitBlt");
            GdiFlush();
            SelectObject(memory.0, old);
            if copied == 0 {
                return Err(error);
            }
            let len = area.width as usize * area.height as usize * 4;
            let bgrx = std::slice::from_raw_parts(bits.cast::<u8>(), len);
            Ok(Image {
                width: area.width,
                height: area.height,
                rgb: bgrx
                    .chunks_exact(4)
                    .flat_map(|p| [p[2], p[1], p[0]])
                    .collect(),
            })
        }
    }
}

fn failed(what: &str) -> Fail {
    Fail::internal(format!("{what}: {}", io::Error::last_os_error()))
}

unsafe extern "system" fn add(monitor: HMONITOR, _: HDC, _: *mut RECT, all: LPARAM) -> i32 {
    // SAFETY: `all` передан из `displays`, структура обнулена и с верным размером.
    unsafe {
        let mut info: MONITORINFOEXW = zeroed();
        info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        if GetMonitorInfoW(monitor, (&raw mut info).cast()) != 0 {
            let r = info.monitorInfo.rcMonitor;
            let end = info.szDevice.iter().position(|&c| c == 0);
            let name = &info.szDevice[..end.unwrap_or(info.szDevice.len())];
            (*(all as *mut Vec<Display>)).push(Display {
                name: String::from_utf16_lossy(name),
                x: r.left,
                y: r.top,
                width: r.right.abs_diff(r.left),
                height: r.bottom.abs_diff(r.top),
                primary: info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0,
            });
        }
    }
    1
}

/// Ввод сейчас у обычного рабочего стола, а не у `Winlogon` (блокировка, запрос UAC).
/// Обычному процессу чужой стол не открыть вовсе, службе он виден по имени.
fn on_user_desktop() -> bool {
    // SAFETY: буфер и его размер в байтах согласованы, дескриптор закрывается.
    unsafe {
        let desktop = OpenInputDesktop(0, 0, DESKTOP_READOBJECTS);
        if desktop.is_null() {
            return false;
        }
        let mut name = [0u16; 64];
        let ok = GetUserObjectInformationW(
            desktop as HANDLE,
            UOI_NAME,
            name.as_mut_ptr().cast(),
            size_of_val(&name) as u32,
            ptr::null_mut(),
        );
        CloseDesktop(desktop);
        ok != 0 && String::from_utf16_lossy(&name).trim_end_matches('\0') == "Default"
    }
}

struct ScreenDc(HDC);
impl Drop for ScreenDc {
    fn drop(&mut self) {
        // SAFETY: получен из GetDC и больше не используется.
        unsafe { ReleaseDC(ptr::null_mut(), self.0) };
    }
}

struct MemoryDc(HDC);
impl Drop for MemoryDc {
    fn drop(&mut self) {
        // SAFETY: создан нами и больше не используется.
        unsafe { DeleteDC(self.0) };
    }
}

struct Bitmap(windows_sys::Win32::Graphics::Gdi::HBITMAP);
impl Drop for Bitmap {
    fn drop(&mut self) {
        // SAFETY: создан нами и уже не выбран в контекст.
        unsafe { DeleteObject(self.0) };
    }
}
