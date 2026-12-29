//! Полоска «экран смотрят» с кнопкой «Остановить».
//!
//! Это два окна: сквозь полоску щелчки проходят в чужие программы, а так умеет только окно
//! целиком (`WS_EX_TRANSPARENT`), поэтому кнопка отдельно.

use crate::{desktop, input::MARK, types::Rect};
use homectl_module_sdk::{only_system_dlls, Fail, TASK_OF};
use std::{
    cell::Cell,
    os::windows::process::CommandExt,
    process::{Command, Stdio},
    sync::mpsc,
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use windows::{
    core::{w, PCWSTR},
    Win32::{
        Foundation::{
            COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WAIT_TIMEOUT, WPARAM,
        },
        Graphics::Gdi::{
            BeginPaint, CreateFontW, CreateSolidBrush, DeleteObject, DrawTextW, EndPaint, FillRect,
            GetDC, GetMonitorInfoW, InvalidateRect, MonitorFromPoint, ReleaseDC, SelectObject,
            SetBkMode, SetTextColor, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET,
            DRAW_TEXT_FORMAT, DT_CALCRECT, DT_CENTER, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER,
            FW_SEMIBOLD, HDC, MONITORINFO, MONITOR_DEFAULTTONEAREST, OUT_DEFAULT_PRECIS,
            PAINTSTRUCT, TRANSPARENT,
        },
        System::{
            LibraryLoader::GetModuleHandleW,
            Threading::{
                CreateMutexW, WaitForSingleObject, CREATE_BREAKAWAY_FROM_JOB, CREATE_NO_WINDOW,
            },
        },
        UI::{
            HiDpi::GetDpiForWindow,
            Input::KeyboardAndMouse::{
                RegisterHotKey, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, VK_F12,
            },
            WindowsAndMessaging::{
                CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, FindWindowExW,
                GetMessageExtraInfo, GetMessageW, GetWindow, GetWindowRect, IsWindowVisible,
                LoadCursorW, PostMessageW, PostQuitMessage, RegisterClassW, SendMessageTimeoutW,
                SetLayeredWindowAttributes, SetTimer, SetWindowDisplayAffinity, SetWindowPos,
                ShowWindow, CS_HREDRAW, CS_VREDRAW, GW_OWNER, HWND_TOPMOST, IDC_HAND, LWA_ALPHA,
                MA_NOACTIVATE, MSG, SMTO_ABORTIFHUNG, SWP_NOACTIVATE, SW_HIDE, SW_SHOWNOACTIVATE,
                WDA_EXCLUDEFROMCAPTURE, WINDOW_EX_STYLE, WM_APP, WM_CLOSE, WM_DESTROY, WM_HOTKEY,
                WM_LBUTTONDOWN, WM_MOUSEACTIVATE, WM_PAINT, WM_TIMER, WNDCLASSW, WS_EX_LAYERED,
                WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
            },
        },
    },
};

/// Полоска живого сеанса, полоска ассистента, кнопка любой из них.
const LIVE: PCWSTR = w!("homectl-screen-live");
const ASSIST: PCWSTR = w!("homectl-screen-assist");
const BUTTON: PCWSTR = w!("homectl-screen-stop");

/// Действие продолжается, координаты в `LPARAM`: показывать ещё `LINGER` на этом мониторе.
const TOUCH: u32 = WM_APP + 1;
/// Кнопка закрывает место щелчка: перейти на другой край.
const DODGE: u32 = WM_APP + 2;

const LINGER: Duration = Duration::from_secs(15);
const FAREWELL: Duration = Duration::from_secs(3);

#[derive(Clone, Copy)]
struct Strip {
    window: HWND,
    button: HWND,
    assist: bool,
    text: &'static str,
    /// Точка нужного монитора.
    anchor: POINT,
    bottom: bool,
    stopped: bool,
    until: Option<Instant>,
}

thread_local! {
    // `Cell`, а не `RefCell`: вызовы Windows заходят в обработчик повторно.
    static STRIP: Cell<Option<Strip>> = const { Cell::new(None) };
}

/// Полоска живого сеанса в своём потоке; `Drop` убирает.
pub struct Badge {
    window: isize,
    thread: Option<JoinHandle<()>>,
}

impl Badge {
    pub fn show(control: bool, monitor: Rect) -> Result<Self, Fail> {
        let text = if control {
            "Экраном управляют из панели"
        } else {
            "Экран смотрят из панели"
        };
        let (tell, told) = mpsc::channel();
        let thread = thread::spawn(move || {
            let anchor = POINT {
                x: monitor.x,
                y: monitor.y,
            };
            let window = open(false, text, anchor);
            let shown = window.is_ok();
            let _ = tell.send(window.map(|w| w.0 as isize));
            if shown {
                pump();
            }
        });
        match told.recv() {
            Ok(Ok(window)) => Ok(Self {
                window,
                thread: Some(thread),
            }),
            _ => Err(not_shown()),
        }
    }

    /// `false`: полоску закрыли или спрятали.
    pub fn is_alive(&self) -> bool {
        let runs = self.thread.as_ref().is_some_and(|t| !t.is_finished());
        // SAFETY: без указателей.
        runs && unsafe { IsWindowVisible(HWND(self.window as *mut _)) }.as_bool()
    }
}

impl Drop for Badge {
    fn drop(&mut self) {
        if let Some(thread) = self.thread.take() {
            if !thread.is_finished() {
                let window = HWND(self.window as *mut _);
                // SAFETY: окно живёт, пока его поток не получит это сообщение.
                let _ = unsafe { PostMessageW(Some(window), WM_CLOSE, WPARAM(0), LPARAM(0)) };
            }
            let _ = thread.join();
        }
    }
}

/// Программа `screen.exe badge [x y]`.
pub fn main() -> ! {
    only_system_dlls();
    let _ = serve();
    std::process::exit(0)
}

fn serve() -> Result<(), Box<dyn std::error::Error>> {
    if desktop::prepare().is_err() {
        return Ok(());
    }
    // SAFETY: мьютекс не закрывается до конца процесса.
    unsafe {
        let single = CreateMutexW(None, false, w!("Local\\homectl-screen-badge"))?;
        // Ждём, а не выходим сразу: прежняя полоска может как раз закрываться.
        if WaitForSingleObject(single, 2000) == WAIT_TIMEOUT {
            return Ok(());
        }
    }
    let mut at = std::env::args().skip(2).map(|a| a.parse().unwrap_or(0));
    let anchor = POINT {
        x: at.next().unwrap_or(0),
        y: at.next().unwrap_or(0),
    };
    open(true, "Экраном управляет ассистент", anchor)?;
    pump();
    Ok(())
}

/// Показывает полоску ассистента на мониторе с этой точкой или продлевает её.
pub fn touch(x: i32, y: i32) -> Result<(), Fail> {
    if let Some(window) = find(ASSIST, None) {
        let point = (x as u16 as isize) | ((y as u16 as isize) << 16);
        if ask(window, TOUCH, point) {
            return Ok(());
        }
    }
    let program = std::env::current_exe()?;
    let root = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
    let mut badge = Command::new(program);
    badge
        .args(["badge", &x.to_string(), &y.to_string()])
        .current_dir(std::path::Path::new(&root).join("System32"))
        .env_remove(TASK_OF)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // Иначе агент убил бы её вместе с задачей. Агент выход из своего задания разрешает, а
    // чужое (запуск вручную) может и запретить: тогда полоска живёт не дольше него.
    let free = badge.creation_flags((CREATE_BREAKAWAY_FROM_JOB | CREATE_NO_WINDOW).0);
    if free.spawn().is_err() {
        let tied = badge.creation_flags(CREATE_NO_WINDOW.0);
        tied.spawn().map_err(|_| not_shown())?;
    }
    let until = Instant::now() + Duration::from_secs(4);
    while find(ASSIST, None).is_none() {
        if Instant::now() > until {
            return Err(not_shown());
        }
        thread::sleep(Duration::from_millis(5));
    }
    Ok(())
}

fn not_shown() -> Fail {
    Fail::internal("полоска на экране не появилась")
}

/// Уводит полоску, если точка под её кнопкой.
pub fn avoid(x: i32, y: i32) {
    let mut last = None;
    while let Some(button) = find(BUTTON, last) {
        let mut r = RECT::default();
        // SAFETY: указатель на локальную переменную; чужое окно могло уже закрыться.
        let owner = unsafe {
            let _ = GetWindowRect(button, &mut r);
            GetWindow(button, GW_OWNER)
        };
        let under = (r.left..r.right).contains(&x) && (r.top..r.bottom).contains(&y);
        if let (true, Ok(owner)) = (under, owner) {
            ask(owner, DODGE, 0);
        }
        last = Some(button);
    }
}

fn find(class: PCWSTR, after: Option<HWND>) -> Option<HWND> {
    // SAFETY: строка постоянная.
    unsafe { FindWindowExW(None, after, class, None) }
        .ok()
        .filter(|w| !w.is_invalid())
}

fn ask(window: HWND, message: u32, data: isize) -> bool {
    let mut answer = 0;
    // SAFETY: указатель на локальную переменную, срок ограничен.
    let sent = unsafe {
        SendMessageTimeoutW(
            window,
            message,
            WPARAM(0),
            LPARAM(data),
            SMTO_ABORTIFHUNG,
            500,
            Some(&mut answer),
        )
    };
    sent.0 != 0 && answer == 1
}

fn open(assist: bool, text: &'static str, anchor: POINT) -> windows::core::Result<HWND> {
    // SAFETY: строки постоянные, обработчик живёт всё время программы.
    unsafe {
        let instance: HINSTANCE = GetModuleHandleW(None)?.into();
        let class = if assist { ASSIST } else { LIVE };
        for name in [class, BUTTON] {
            // Повторная регистрация откажет, но класс уже есть.
            RegisterClassW(&WNDCLASSW {
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(handle),
                hInstance: instance,
                hCursor: LoadCursorW(None, IDC_HAND)?,
                lpszClassName: name,
                ..Default::default()
            });
        }
        let create = |class, extra: WINDOW_EX_STYLE, owner| {
            let ex = WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED | extra;
            let window = CreateWindowExW(
                ex,
                class,
                None,
                WS_POPUP,
                anchor.x,
                anchor.y,
                1,
                1,
                owner,
                None,
                Some(instance),
                None,
            )?;
            SetLayeredWindowAttributes(window, COLORREF(0), 235, LWA_ALPHA)?;
            // До Windows 10 2004 не умеет: полоска тогда просто попадёт на снимок.
            let _ = SetWindowDisplayAffinity(window, WDA_EXCLUDEFROMCAPTURE);
            Ok::<_, windows::core::Error>(window)
        };
        let window = create(class, WS_EX_TRANSPARENT, None)?;
        let button = create(BUTTON, WINDOW_EX_STYLE(0), Some(window))?;
        let strip = Strip {
            window,
            button,
            assist,
            text,
            anchor,
            bottom: false,
            stopped: false,
            until: assist.then(|| Instant::now() + LINGER),
        };
        STRIP.set(Some(strip));
        place(&strip);
        let _ = ShowWindow(window, SW_SHOWNOACTIVATE);
        let _ = ShowWindow(button, SW_SHOWNOACTIVATE);
        SetTimer(Some(window), 1, 1000, None);
        // Занято другой программой: остаётся кнопка.
        let keys = MOD_CONTROL | MOD_ALT | MOD_SHIFT | MOD_NOREPEAT;
        let _ = RegisterHotKey(Some(window), 1, keys, VK_F12.0.into());
        Ok(window)
    }
}

fn pump() {
    let mut message = MSG::default();
    // SAFETY: указатель на локальную переменную.
    unsafe {
        while GetMessageW(&mut message, None, 0, 0).0 > 0 {
            DispatchMessageW(&message);
        }
    }
}

unsafe extern "system" fn handle(w: HWND, message: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    // SAFETY: система передаёт действующее окно, остальное наше.
    unsafe {
        let Some(mut strip) = STRIP.get() else {
            return DefWindowProcW(w, message, wp, lp);
        };
        match message {
            WM_PAINT => paint(w, &strip),
            WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
            WM_LBUTTONDOWN if w == strip.button => {
                if GetMessageExtraInfo().0 as usize != MARK {
                    stop(strip);
                }
            }
            WM_HOTKEY => stop(strip),
            // Без кнопки полоска не нужна.
            WM_CLOSE if w == strip.button => {
                let _ = DestroyWindow(strip.window);
            }
            TOUCH if strip.assist => {
                if !strip.stopped {
                    strip.anchor = POINT {
                        x: (lp.0 as i16).into(),
                        y: ((lp.0 >> 16) as i16).into(),
                    };
                    strip.until = Some(Instant::now() + LINGER);
                    STRIP.set(Some(strip));
                    place(&strip);
                }
                return LRESULT(1);
            }
            DODGE => {
                strip.bottom = !strip.bottom;
                STRIP.set(Some(strip));
                place(&strip);
                return LRESULT(1);
            }
            WM_TIMER if strip.until.is_some_and(|t| t < Instant::now()) => {
                let _ = DestroyWindow(strip.window);
            }
            // Мониторы могли смениться, а другое окно встать поверх.
            WM_TIMER => place(&strip),
            WM_DESTROY if w == strip.window => PostQuitMessage(0),
            _ => return DefWindowProcW(w, message, wp, lp),
        }
        LRESULT(0)
    }
}

fn stop(mut strip: Strip) {
    let written = desktop::stop().is_ok();
    strip.stopped = true;
    if strip.assist {
        // Запрет не записался: его держит сам этот процесс.
        let stay = if written { FAREWELL } else { desktop::STOP_FOR };
        strip.until = Some(Instant::now() + stay);
    }
    strip.text = if written || strip.assist {
        "Остановлено на 10 минут"
    } else {
        "Остановлено"
    };
    STRIP.set(Some(strip));
    // SAFETY: окна этого потока.
    unsafe {
        let _ = ShowWindow(strip.button, SW_HIDE);
        place(&strip);
        let _ = InvalidateRect(Some(strip.window), None, false);
    }
}

fn place(strip: &Strip) {
    // SAFETY: окна этого потока, указатели на локальные переменные.
    unsafe {
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let monitor = MonitorFromPoint(strip.anchor, MONITOR_DEFAULTTONEAREST);
        if !GetMonitorInfoW(monitor, &mut info).as_bool() {
            return;
        }
        let dpi = GetDpiForWindow(strip.window).max(96) as i32;
        let height = 28 * dpi / 96;
        let dc = GetDC(Some(strip.window));
        let width = |text| draw(dc, text, dpi, None) + 24 * dpi / 96;
        let label = width(strip.text);
        let button = if strip.stopped { 0 } else { width(STOP_TEXT) };
        ReleaseDC(Some(strip.window), dc);

        let area = info.rcMonitor;
        let x = (area.left + area.right - label - button) / 2;
        // Ниже полоски живого сеанса, если есть и она.
        let shift = if strip.assist && find(LIVE, None).is_some() {
            height
        } else {
            0
        };
        let y = if strip.bottom {
            info.rcWork.bottom - height - shift
        } else {
            area.top + shift
        };
        let top = Some(HWND_TOPMOST);
        let _ = SetWindowPos(strip.window, top, x, y, label, height, SWP_NOACTIVATE);
        let x = x + label;
        let _ = SetWindowPos(strip.button, top, x, y, button, height, SWP_NOACTIVATE);
    }
}

const STOP_TEXT: &str = "Остановить";

/// # Safety
/// `w` — окно этого потока, внутри `WM_PAINT`.
unsafe fn paint(w: HWND, strip: &Strip) {
    let (text, color) = if w == strip.button {
        (STOP_TEXT, COLORREF(0x2a2ac8))
    } else {
        (strip.text, COLORREF(0x302820))
    };
    // SAFETY: кисть удаляется после рисования.
    unsafe {
        let mut p = PAINTSTRUCT::default();
        let dc = BeginPaint(w, &mut p);
        let mut r = RECT::default();
        let _ = windows::Win32::UI::WindowsAndMessaging::GetClientRect(w, &mut r);
        let brush = CreateSolidBrush(color);
        FillRect(dc, &r, brush);
        let _ = DeleteObject(brush.into());
        draw(dc, text, GetDpiForWindow(w).max(96) as i32, Some(r));
        let _ = EndPaint(w, &p);
    }
}

/// Рисует текст посередине `area`, а без неё только меряет ширину.
fn draw(dc: HDC, text: &str, dpi: i32, area: Option<RECT>) -> i32 {
    let mut text: Vec<u16> = text.encode_utf16().collect();
    // SAFETY: шрифт возвращается на место до удаления.
    unsafe {
        let font = CreateFontW(
            -14 * dpi / 96,
            0,
            0,
            0,
            FW_SEMIBOLD.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            0,
            w!("Segoe UI"),
        );
        let old = SelectObject(dc, font.into());
        SetBkMode(dc, TRANSPARENT);
        SetTextColor(dc, COLORREF(0xffffff));
        let mode = if area.is_some() {
            DRAW_TEXT_FORMAT(0)
        } else {
            DT_CALCRECT
        };
        let mut r = area.unwrap_or_default();
        let how = DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | mode;
        DrawTextW(dc, &mut text, &mut r, how);
        SelectObject(dc, old);
        let _ = DeleteObject(font.into());
        r.right - r.left
    }
}
