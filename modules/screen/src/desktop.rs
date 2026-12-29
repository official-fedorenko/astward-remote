//! Состояние рабочего стола: блокировка, запрос UAC, права активного окна, остановка на месте.

use crate::types::Desktop;
use homectl_module_sdk::Fail;
use std::{
    fs, io,
    path::PathBuf,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, SystemTime},
};
use windows::{
    core::{w, PCWSTR},
    Win32::{
        Foundation::{CloseHandle, HANDLE, HWND, POINT, WAIT_OBJECT_0},
        Security::{
            GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TokenIntegrityLevel,
            TOKEN_MANDATORY_LABEL, TOKEN_QUERY,
        },
        System::{
            RemoteDesktop::{
                ProcessIdToSessionId, WTSFreeMemory, WTSQuerySessionInformationW, WTSSessionInfoEx,
                WTSINFOEXW, WTS_CURRENT_SESSION,
            },
            StationsAndDesktops::{
                CloseDesktop, GetUserObjectInformationW, OpenInputDesktop, DESKTOP_CONTROL_FLAGS,
                DESKTOP_READOBJECTS, UOI_NAME,
            },
            Threading::{
                CreateEventW, GetCurrentProcess, OpenEventW, OpenProcess, OpenProcessToken,
                SetEvent, WaitForSingleObject, PROCESS_QUERY_LIMITED_INFORMATION,
                SYNCHRONIZATION_SYNCHRONIZE,
            },
        },
        UI::{
            HiDpi::{SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2},
            WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId, WindowFromPoint},
        },
    },
};

pub const STOP_FOR: Duration = Duration::from_secs(600);

/// Остановка видна и без файла: этому процессу по признаку, остальным по событию. Событие
/// живёт, пока жив процесс, где нажали кнопку.
static STOPPED: AtomicBool = AtomicBool::new(false);
const STOP_EVENT: PCWSTR = w!("Local\\homectl-screen-stop");

/// Сеанс 0: `no_user_session`. Включает настоящие точки вместо масштабированных.
pub fn prepare() -> Result<(), Fail> {
    let mut session = 0;
    // SAFETY: указатель на локальную переменную.
    let known = unsafe { ProcessIdToSessionId(std::process::id(), &mut session) }.is_ok();
    if known && session == 0 {
        return Err(Fail::new("no_user_session", "у служб нет экрана"));
    }
    // SAFETY: без указателей; отказ на старых Windows не мешает.
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    Ok(())
}

pub fn state() -> Desktop {
    if locked() {
        Desktop::Locked
    } else if on_user_desktop() {
        Desktop::Normal
    } else {
        Desktop::Secure
    }
}

fn locked() -> bool {
    const WTS_SESSIONSTATE_LOCK: i32 = 0;
    let (mut data, mut len) = (windows::core::PWSTR::null(), 0);
    // SAFETY: система выделяет `len` байт, они читаются до освобождения.
    unsafe {
        let got = WTSQuerySessionInformationW(
            None,
            WTS_CURRENT_SESSION,
            WTSSessionInfoEx,
            &mut data,
            &mut len,
        );
        if got.is_err() || data.is_null() {
            return false;
        }
        let info = data.0.cast::<WTSINFOEXW>();
        let locked = len as usize >= size_of::<WTSINFOEXW>()
            && (*info).Level == 1
            && (*info).Data.WTSInfoExLevel1.SessionFlags == WTS_SESSIONSTATE_LOCK;
        WTSFreeMemory(data.0.cast());
        locked
    }
}

/// Стол запроса UAC обычному процессу не открыть вовсе.
fn on_user_desktop() -> bool {
    // SAFETY: буфер и его размер в байтах согласованы, дескриптор закрывается.
    unsafe {
        let Ok(desktop) = OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS)
        else {
            return false;
        };
        let mut name = [0u16; 64];
        let got = GetUserObjectInformationW(
            HANDLE(desktop.0),
            UOI_NAME,
            Some(name.as_mut_ptr().cast()),
            size_of_val(&name) as u32,
            None,
        );
        let _ = CloseDesktop(desktop);
        got.is_ok() && String::from_utf16_lossy(&name).trim_end_matches('\0') == "Default"
    }
}

/// Ввод в активное окно не дойдёт: его программа работает с большими правами.
pub fn elevated_window() -> bool {
    // SAFETY: без указателей.
    elevated(unsafe { GetForegroundWindow() })
}

/// То же для окна под точкой: щелчок достаётся ему, а не активному.
pub fn elevated_at(x: i32, y: i32) -> bool {
    // SAFETY: без указателей.
    elevated(unsafe { WindowFromPoint(POINT { x, y }) })
}

fn elevated(window: HWND) -> bool {
    if window.is_invalid() {
        return false;
    }
    // SAFETY: указатель на локальную переменную, дескриптор закрывается.
    unsafe {
        let mut pid = 0;
        GetWindowThreadProcessId(window, Some(&mut pid));
        let theirs = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid)
            .ok()
            .and_then(|process| {
                let level = integrity(process);
                let _ = CloseHandle(process);
                level
            });
        // Уровень не узнать: считаем выше.
        theirs.is_none_or(|level| integrity(GetCurrentProcess()).is_none_or(|ours| level > ours))
    }
}

/// # Safety
/// `process` — действующий дескриптор.
unsafe fn integrity(process: HANDLE) -> Option<u32> {
    // SAFETY: буфер выровнен и с запасом вмещает метку с её SID.
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(process, TOKEN_QUERY, &mut token).ok()?;
        let mut buf = [0u64; 16];
        let got = GetTokenInformation(
            token,
            TokenIntegrityLevel,
            Some(buf.as_mut_ptr().cast()),
            size_of_val(&buf) as u32,
            &mut 0,
        );
        let _ = CloseHandle(token);
        got.ok()?;
        let sid = (*buf.as_ptr().cast::<TOKEN_MANDATORY_LABEL>()).Label.Sid;
        let count = *GetSidSubAuthorityCount(sid);
        Some(*GetSidSubAuthority(sid, u32::from(count).checked_sub(1)?))
    }
}

fn stop_file() -> Option<PathBuf> {
    let dir = std::env::var_os("LOCALAPPDATA")?;
    Some(PathBuf::from(dir).join("homectl").join("screen-stop"))
}

/// Останавливает всё сразу и запрещает экран на 10 минут. Ошибка: запрет не записан и
/// кончится вместе с этим процессом.
pub fn stop() -> io::Result<()> {
    STOPPED.store(true, Ordering::Relaxed);
    // SAFETY: событие нарочно не закрывается, пока процесс жив.
    unsafe {
        if let Ok(event) = CreateEventW(None, true, true, STOP_EVENT) {
            let _ = SetEvent(event);
        }
    }
    let file = stop_file().ok_or(io::ErrorKind::NotFound)?;
    if let Some(dir) = file.parent() {
        fs::create_dir_all(dir)?;
    }
    // Не пустой: перезапись пустого файла могла бы не обновить его время.
    fs::write(file, "1")
}

fn stop_event() -> bool {
    // SAFETY: дескриптор закрывается.
    unsafe {
        OpenEventW(SYNCHRONIZATION_SYNCHRONIZE, false, STOP_EVENT).is_ok_and(|event| {
            let set = WaitForSingleObject(event, 0) == WAIT_OBJECT_0;
            let _ = CloseHandle(event);
            set
        })
    }
}

pub fn stopped() -> bool {
    if STOPPED.load(Ordering::Relaxed) || stop_event() {
        return true;
    }
    let changed = stop_file().and_then(|f| fs::metadata(f).ok()?.modified().ok());
    changed.is_some_and(|t| {
        let now = SystemTime::now();
        // Часы могли перевести назад: время из будущего не должно запретить экран навсегда.
        let age = now.duration_since(t).unwrap_or_else(|e| e.duration());
        age < STOP_FOR
    })
}
