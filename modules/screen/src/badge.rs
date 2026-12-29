//! Значок «экран смотрят» в области уведомлений (возле часов) с меню «Остановить».
//!
//! Держит его невидимое окно. Оно обычное, а не `HWND_MESSAGE`: только такие получают
//! `TaskbarCreated`, когда Проводник запустился заново.

use crate::desktop;
use homectl_module_sdk::{only_system_dlls, Fail, TASK_OF};
use std::{
    cell::Cell,
    os::windows::process::CommandExt,
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use windows::{
    core::{w, PCWSTR},
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, WAIT_TIMEOUT, WPARAM},
        System::{
            LibraryLoader::GetModuleHandleW,
            Threading::{
                CreateMutexW, WaitForSingleObject, CREATE_BREAKAWAY_FROM_JOB, CREATE_NO_WINDOW,
            },
        },
        UI::{
            HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi},
            Input::KeyboardAndMouse::{
                RegisterHotKey, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN, VK_F12,
            },
            Shell::{
                Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIM_ADD,
                NIM_DELETE, NIM_MODIFY, NIM_SETVERSION, NIN_SELECT, NOTIFYICONDATAW,
                NOTIFYICONDATAW_0, NOTIFYICON_VERSION_4, NOTIFY_ICON_DATA_FLAGS,
                NOTIFY_ICON_MESSAGE,
            },
            WindowsAndMessaging::{
                AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyIcon,
                DestroyMenu, DestroyWindow, DispatchMessageW, EndMenu, FindWindowW, GetMessageW,
                LoadImageW, PostMessageW, PostQuitMessage, RegisterClassW, RegisterWindowMessageW,
                SendMessageTimeoutW, SetForegroundWindow, SetTimer, TrackPopupMenuEx, HICON,
                IMAGE_ICON, LR_DEFAULTCOLOR, MF_GRAYED, MF_STRING, MSG, SMTO_ABORTIFHUNG,
                SM_CXSMICON, TPM_BOTTOMALIGN, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON, WM_APP,
                WM_CLOSE, WM_CONTEXTMENU, WM_DESTROY, WM_HOTKEY, WM_TIMER, WM_USER, WNDCLASSW,
                WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
            },
        },
    },
};

/// Окно живого сеанса и окно ассистента.
const LIVE: PCWSTR = w!("homectl-screen-live");
const ASSIST: PCWSTR = w!("homectl-screen-assist");

/// Действие продолжается: показывать ещё `LINGER`. Ответ 1: значок на месте.
const TOUCH: u32 = WM_APP + 1;
/// Щелчок по значку.
const CLICK: u32 = WM_APP + 2;
/// Enter и пробел на значке; в `windows` этого числа нет.
const NIN_KEYSELECT: u32 = WM_USER + 1;

const LINGER: Duration = Duration::from_secs(15);
/// Столько ждём Проводник, который перезапускается.
const GRACE: Duration = Duration::from_secs(30);
/// Меню закрывается само: пока оно открыто, ввод из панели не проходит, а открыть его мог и он.
const MENU: Duration = Duration::from_secs(10);

/// Значок на месте или Проводник вот-вот вернётся. Больше одного значка в процессе не бывает.
static PRESENT: AtomicBool = AtomicBool::new(false);
static MENU_OPEN: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy)]
struct Tray {
    window: HWND,
    text: &'static str,
    /// Когда значок видели в последний раз.
    seen: Instant,
    /// Срок есть только у значка ассистента.
    until: Option<Instant>,
    /// Когда открыли меню.
    menu: Option<Instant>,
    /// Сообщение `TaskbarCreated`.
    created: u32,
}

thread_local! {
    // `Cell`, а не `RefCell`: вызовы Windows заходят в обработчик повторно.
    static TRAY: Cell<Option<Tray>> = const { Cell::new(None) };
}

/// Значок живого сеанса в своём потоке; `Drop` убирает.
pub struct Badge {
    window: isize,
    thread: Option<JoinHandle<()>>,
}

impl Badge {
    pub fn show(control: bool) -> Result<Self, Fail> {
        let text = if control {
            "Экраном управляют из панели"
        } else {
            "Экран смотрят из панели"
        };
        let (tell, told) = mpsc::channel();
        let thread = thread::spawn(move || {
            let window = open(LIVE, text, None);
            let shown = window.is_some();
            let _ = tell.send(window.map(|w| w.0 as isize));
            if shown {
                pump();
            }
        });
        match told.recv() {
            Ok(Some(window)) => Ok(Self {
                window,
                thread: Some(thread),
            }),
            _ => Err(not_shown()),
        }
    }

    /// `false`: окно закрыли или значка нет дольше `GRACE`. Сам значок раз в секунду проверяет
    /// его поток: зависший Проводник отвечает секундами, а ввод ждать не должен.
    pub fn is_alive(&self) -> bool {
        let runs = self.thread.as_ref().is_some_and(|t| !t.is_finished());
        runs && PRESENT.load(Ordering::Relaxed)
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

/// Хозяин открыл меню значка: ввод из панели закрыл бы его или выбрал бы не то.
pub fn menu_open() -> bool {
    MENU_OPEN.load(Ordering::Relaxed)
}

/// Программа `screen.exe badge`.
pub fn main() -> ! {
    only_system_dlls();
    let _ = serve();
    std::process::exit(0)
}

fn serve() -> windows::core::Result<()> {
    if desktop::prepare().is_err() {
        return Ok(());
    }
    // SAFETY: мьютекс не закрывается до конца процесса.
    unsafe {
        let single = CreateMutexW(None, false, w!("Local\\homectl-screen-badge"))?;
        // Ждём, а не выходим сразу: прежний значок может как раз уходить.
        if WaitForSingleObject(single, 2000) == WAIT_TIMEOUT {
            return Ok(());
        }
    }
    let until = Some(Instant::now() + LINGER);
    if open(ASSIST, "Экраном управляет ассистент", until).is_some() {
        pump();
    }
    Ok(())
}

/// Показывает значок ассистента или продлевает его.
pub fn touch() -> Result<(), Fail> {
    if touched() {
        return Ok(());
    }
    let program = std::env::current_exe()?;
    let root = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
    let mut badge = Command::new(program);
    badge
        .arg("badge")
        .current_dir(std::path::Path::new(&root).join("System32"))
        .env_remove(TASK_OF)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // Иначе агент убил бы его вместе с задачей. Агент выход из своего задания разрешает, а
    // чужое (запуск вручную) может и запретить: тогда значок живёт не дольше него.
    let free = badge.creation_flags((CREATE_BREAKAWAY_FROM_JOB | CREATE_NO_WINDOW).0);
    if free.spawn().is_err() {
        let tied = badge.creation_flags(CREATE_NO_WINDOW.0);
        tied.spawn().map_err(|_| not_shown())?;
    }
    let until = Instant::now() + Duration::from_secs(4);
    while !touched() {
        if Instant::now() > until {
            return Err(not_shown());
        }
        thread::sleep(Duration::from_millis(5));
    }
    Ok(())
}

fn touched() -> bool {
    let mut answer = 0;
    // SAFETY: строка постоянная, указатель на локальную переменную, срок ограничен.
    unsafe {
        FindWindowW(ASSIST, None).is_ok_and(|window| {
            let (none, wait) = ((WPARAM(0), LPARAM(0)), SMTO_ABORTIFHUNG);
            SendMessageTimeoutW(window, TOUCH, none.0, none.1, wait, 500, Some(&mut answer));
            answer == 1
        })
    }
}

fn not_shown() -> Fail {
    Fail::internal(
        "значок в области уведомлений не появился (Проводник не запущен или не отвечает), \
         а без него экран не показывается",
    )
}

/// `None`: значка нет, окна тоже.
fn open(class: PCWSTR, text: &'static str, until: Option<Instant>) -> Option<HWND> {
    PRESENT.store(false, Ordering::Relaxed);
    // SAFETY: строки постоянные, обработчик живёт всё время программы.
    unsafe {
        let instance = GetModuleHandleW(None).ok()?.into();
        // Повторная регистрация откажет, но класс уже есть.
        RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(handle),
            hInstance: instance,
            lpszClassName: class,
            ..Default::default()
        });
        let window = hidden(class)?;
        let tray = Tray {
            window,
            text,
            seen: Instant::now(),
            until,
            menu: None,
            created: RegisterWindowMessageW(w!("TaskbarCreated")),
        };
        TRAY.set(Some(tray));
        if !tray.put() {
            let _ = DestroyWindow(window);
            return None;
        }
        PRESENT.store(true, Ordering::Relaxed);
        SetTimer(Some(window), 1, 1000, None);
        // Занято другой программой: остаётся меню.
        let keys = MOD_CONTROL | MOD_ALT | MOD_SHIFT | MOD_NOREPEAT;
        let _ = RegisterHotKey(Some(window), 1, keys, VK_F12.0.into());
        // Из панели могли зажать и Win.
        let _ = RegisterHotKey(Some(window), 2, keys | MOD_WIN, VK_F12.0.into());
        Some(window)
    }
}

fn hidden(class: PCWSTR) -> Option<HWND> {
    let ex = WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE;
    // SAFETY: строка постоянная.
    unsafe {
        CreateWindowExW(
            ex, class, None, WS_POPUP, 0, 0, 0, 0, None, None, None, None,
        )
    }
    .ok()
}

fn pump() {
    let mut message = MSG::default();
    // SAFETY: указатель на локальную переменную.
    unsafe {
        // `TRAY` пуст: окно закрыли при открытом меню, и `WM_QUIT` могло достаться ему.
        while TRAY.get().is_some() && GetMessageW(&mut message, None, 0, 0).0 > 0 {
            DispatchMessageW(&message);
        }
    }
}

unsafe extern "system" fn handle(w: HWND, message: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    // SAFETY: система передаёт действующее окно, остальное наше.
    unsafe {
        let Some(mut tray) = TRAY.get() else {
            return DefWindowProcW(w, message, wp, lp);
        };
        match message {
            CLICK if tray.menu.is_none() => {
                let event = lp.0 as u32 & 0xffff;
                if [NIN_SELECT, NIN_KEYSELECT, WM_CONTEXTMENU].contains(&event) {
                    let (x, y) = (wp.0 as i16, (wp.0 >> 16) as i16);
                    menu(tray, x.into(), y.into());
                }
            }
            WM_HOTKEY => stop(tray),
            TOUCH => {
                // Запрет, который держит этот процесс, не укорачиваем.
                tray.until = tray.until.max(Some(Instant::now() + LINGER));
                TRAY.set(Some(tray));
                return LRESULT(PRESENT.load(Ordering::Relaxed).into());
            }
            // Открытое меню не отнимаем: хозяин как раз собрался остановить.
            WM_TIMER if tray.menu.is_none() && tray.until.is_some_and(|t| t < Instant::now()) => {
                let _ = DestroyWindow(w);
            }
            WM_TIMER => {
                if tray.menu.is_some_and(|t| t.elapsed() > MENU) {
                    let _ = EndMenu();
                }
                watch(tray, tray.tell(NIM_MODIFY, NOTIFY_ICON_DATA_FLAGS(0)));
            }
            // Проводник запустился заново или сменился масштаб экрана.
            m if m == tray.created => watch(tray, false),
            WM_DESTROY => {
                let _ = EndMenu();
                TRAY.set(None);
                tray.tell(NIM_DELETE, NOTIFY_ICON_DATA_FLAGS(0));
                PostQuitMessage(0);
            }
            _ => return DefWindowProcW(w, message, wp, lp),
        }
        LRESULT(0)
    }
}

/// Возвращает пропавший значок и запоминает, есть ли он.
fn watch(tray: Tray, there: bool) {
    let there = there || tray.put();
    // Пока Проводник отвечал, `TRAY` могли изменить.
    if let Some(mut now) = TRAY.get() {
        if there {
            now.seen = Instant::now();
            TRAY.set(Some(now));
        }
        PRESENT.store(there || now.seen.elapsed() < GRACE, Ordering::Relaxed);
    }
}

fn menu(tray: Tray, x: i32, y: i32) {
    const STOP: usize = 1;
    // Своё окно на один раз: меню закроется щелчком мимо, только если его окно впереди, а
    // удаление переднего окна возвращает клавиатуру прежней программе.
    let Some(owner) = hidden(w!("STATIC")) else {
        return;
    };
    let set = |menu: Option<Instant>| {
        MENU_OPEN.store(menu.is_some(), Ordering::Relaxed);
        TRAY.set(TRAY.get().map(|t| Tray { menu, ..t }));
    };
    set(Some(Instant::now()));
    // SAFETY: строки постоянные или живут до конца вызова, меню и окно удаляются.
    let chosen = unsafe {
        let menu = CreatePopupMenu().unwrap_or_default();
        let text = wide(tray.text);
        let _ = AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, PCWSTR(text.as_ptr()));
        let _ = AppendMenuW(menu, MF_STRING, STOP, w!("Остановить на 10 минут"));
        let _ = SetForegroundWindow(owner);
        let how = TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN;
        let chosen = TrackPopupMenuEx(menu, how.0, x, y, owner, None);
        let _ = DestroyMenu(menu);
        let _ = DestroyWindow(owner);
        chosen.0 as usize
    };
    set(None);
    if chosen == STOP {
        stop(tray);
    }
}

fn stop(tray: Tray) {
    let written = desktop::stop().is_ok();
    // Живой сеанс увидит остановку и уберёт значок сам.
    let Some(mut now) = TRAY.get().filter(|t| t.until.is_some()) else {
        return;
    };
    if written {
        // SAFETY: окно этого потока.
        let _ = unsafe { DestroyWindow(tray.window) };
        return;
    }
    // Запрет не записался: его держит сам этот процесс.
    now.until = Some(Instant::now() + desktop::STOP_FOR);
    now.text = "Экран остановлен на 10 минут";
    TRAY.set(Some(now));
    now.put();
}

impl Tray {
    /// Добавляет значок или рисует его заново.
    fn put(&self) -> bool {
        let all = NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP;
        // Занятый Проводник может добавить значок и всё равно ответить отказом.
        (self.tell(NIM_ADD, all) || self.tell(NIM_MODIFY, all))
            && self.tell(NIM_SETVERSION, NOTIFY_ICON_DATA_FLAGS(0))
    }

    fn tell(&self, what: NOTIFY_ICON_MESSAGE, flags: NOTIFY_ICON_DATA_FLAGS) -> bool {
        let mut data = NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.window,
            uID: 1,
            uFlags: flags,
            uCallbackMessage: CLICK,
            Anonymous: NOTIFYICONDATAW_0 {
                uVersion: NOTIFYICON_VERSION_4,
            },
            ..Default::default()
        };
        for (to, from) in data.szTip.iter_mut().zip(wide(self.text)) {
            *to = from;
        }
        // SAFETY: длины согласованы, картинку Проводник копирует, свою удаляем.
        unsafe {
            if flags.contains(NIF_ICON) {
                // Масштаб самой панели задач: у нашего невидимого окна он может отстать.
                let bar = FindWindowW(w!("Shell_TrayWnd"), None).unwrap_or_default();
                let size = GetSystemMetricsForDpi(SM_CXSMICON, GetDpiForWindow(bar).max(96));
                data.hIcon = logo(size).unwrap_or_default();
            }
            let done = Shell_NotifyIconW(what, &data).as_bool();
            let _ = DestroyIcon(data.hIcon);
            done
        }
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

/// Тот же знак, что в панели и у файла программы (`crates/module-sdk/win/homectl.ico`).
fn logo(size: i32) -> Option<HICON> {
    // SAFETY: номер ресурса вместо имени, картинка своя и удаляется после вызова.
    unsafe {
        let me = GetModuleHandleW(None).ok()?;
        let name = PCWSTR(std::ptr::without_provenance(1));
        let image = LoadImageW(
            Some(me.into()),
            name,
            IMAGE_ICON,
            size,
            size,
            LR_DEFAULTCOLOR,
        );
        image.ok().map(|i| HICON(i.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::SystemInformation::GetTickCount;
    use windows::Win32::UI::{
        Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO},
        Shell::{Shell_NotifyIconGetRect, NOTIFYICONIDENTIFIER},
        WindowsAndMessaging::{
            GetForegroundWindow, SetWindowPos, HWND_NOTOPMOST, SWP_NOMOVE, SWP_NOSIZE,
            WS_EX_TOPMOST, WS_VISIBLE,
        },
    };

    fn there(badge: isize) -> bool {
        let id = NOTIFYICONIDENTIFIER {
            cbSize: size_of::<NOTIFYICONIDENTIFIER>() as u32,
            hWnd: HWND(badge as *mut _),
            uID: 1,
            ..Default::default()
        };
        // SAFETY: указатель на локальную переменную.
        unsafe { Shell_NotifyIconGetRect(&id) }.is_ok()
    }

    #[test]
    fn logo_is_in_the_program() {
        for size in [16, 20, 24, 32, 48] {
            let icon = logo(size).expect("нет значка в ресурсах");
            // SAFETY: картинка создана здесь.
            unsafe { DestroyIcon(icon) }.unwrap();
        }
    }

    /// Открытое меню не мешает закончить сеанс и не уносит с собой клавиатуру.
    #[test]
    #[ignore = "показывает значок и его меню"]
    fn session_ends_under_open_menu() {
        desktop::prepare().unwrap();
        let mut last = LASTINPUTINFO {
            cbSize: size_of::<LASTINPUTINFO>() as u32,
            dwTime: 0,
        };
        // SAFETY: размер структуры указан.
        let idle = unsafe {
            let _ = GetLastInputInfo(&mut last);
            GetTickCount().wrapping_sub(last.dwTime)
        };
        assert!(idle > 60_000, "за компьютером работают, фокус не трогаем");
        // SAFETY: окно этого потока.
        let mine = unsafe {
            let how = WS_POPUP | WS_VISIBLE;
            let at = (WS_EX_TOPMOST, w!("STATIC"), w!("Проверка значка"), how);
            let mine = CreateWindowExW(
                at.0, at.1, at.2, at.3, 100, 100, 200, 100, None, None, None, None,
            )
            .unwrap();
            let _ = SetForegroundWindow(mine);
            // Дальше среди обычных: Windows ищет, кому отдать клавиатуру, под удалённым окном.
            let same = SWP_NOMOVE | SWP_NOSIZE;
            SetWindowPos(mine, Some(HWND_NOTOPMOST), 0, 0, 0, 0, same).unwrap();
            thread::sleep(Duration::from_millis(300));
            mine
        };
        for control in [false, true] {
            let badge = Badge::show(control).unwrap();
            let window = badge.window;
            assert!(badge.is_alive() && there(window));
            let click = LPARAM(WM_CONTEXTMENU as isize);
            // SAFETY: без указателей.
            unsafe {
                assert!(GetForegroundWindow() == mine, "окно не в фокусе");
                let at = WPARAM(40 | 200 << 16);
                PostMessageW(Some(HWND(window as *mut _)), CLICK, at, click).unwrap();
                thread::sleep(Duration::from_millis(1500));
                assert!(FindWindowW(w!("#32768"), None).is_ok(), "нет меню");
                assert!(GetForegroundWindow() != mine, "меню не впереди");
                assert!(badge.is_alive() && there(window) && menu_open());
                let began = Instant::now();
                drop(badge);
                assert!(began.elapsed() < Duration::from_millis(500));
                assert!(!there(window) && !menu_open(), "значок остался");
                thread::sleep(Duration::from_millis(100));
                assert!(GetForegroundWindow() == mine, "клавиатура не вернулась");
            }
        }
        // SAFETY: окно этого потока.
        let _ = unsafe { DestroyWindow(mine) };
    }
}
