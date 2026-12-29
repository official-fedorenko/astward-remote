//! Окно установщика Windows. Своих элементов нет: обычные надписи и кнопки читает экранный диктор,
//! а клавиши Tab, Enter и Esc работают как в любом диалоге.
//!
//! Окном владеет главный поток, установка идёт в другом. Он кладёт в `VIEW`, что показать,
//! и ждёт ответа. Замок держится коротко: почти любой вызов Windows может вернуться в `proc`.

use crate::{
    installer::Ui,
    win::{check_bool, wide, Elevated},
    PRODUCT,
};
use std::{
    io,
    ptr::{null, null_mut},
    sync::{
        atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering::SeqCst},
        mpsc::{sync_channel, Receiver, RecvTimeoutError, SyncSender},
        Mutex, MutexGuard,
    },
    thread,
    time::Duration,
};
use windows_sys::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
    Graphics::Gdi::{
        CreateFontIndirectW, DeleteObject, DrawTextW, GetDC, GetDeviceCaps, GetMonitorInfoW,
        GetSysColor, GetSysColorBrush, InvalidateRect, MonitorFromWindow, RedrawWindow, ReleaseDC,
        SelectObject, SetBkColor, SetTextColor, COLOR_WINDOW, COLOR_WINDOWTEXT, DT_CALCRECT,
        DT_EDITCONTROL, DT_NOPREFIX, DT_WORDBREAK, HFONT, LOGPIXELSY, MONITORINFO,
        MONITOR_DEFAULTTONEAREST, RDW_ALLCHILDREN, RDW_UPDATENOW,
    },
    System::LibraryLoader::{
        GetModuleHandleW, GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32,
    },
    UI::{Accessibility::NotifyWinEvent, WindowsAndMessaging::*},
};

/// Сколько видно «Готово».
const DONE: Duration = Duration::from_secs(3);
const HEADING: i32 = 1001;
const CODE: i32 = 1002;
const TEXT: i32 = 1003;
/// Номера кнопок: 101 и 102. 1 и 2 у диалогов заняты под Enter и Esc.
const BUTTON: i32 = 101;
const REFRESH: u32 = WM_APP;
const FINISH: u32 = WM_APP + 1;
/// Спрятать окно до следующего сообщения.
const HIDE: u32 = WM_APP + 2;
/// Код выхода: не вышло, и человек об этом уже прочёл. Единицу даёт и диспетчер задач.
pub const TOLD: u8 = 3;

#[derive(Clone, Copy)]
enum Act {
    Answer(usize),
    /// Прервать подключение. На диске в это время ещё ничего нет.
    Quit,
}

#[derive(Clone, Default)]
struct View {
    heading: String,
    code: String,
    text: String,
    /// Первая слева. Не больше двух.
    buttons: Vec<(&'static str, Act)>,
    default: usize,
    /// Крестик и Esc. `None`: сейчас закрывать нельзя.
    close: Option<Act>,
}

static VIEW: Mutex<Option<View>> = Mutex::new(None);
static ANSWER: Mutex<Option<SyncSender<usize>>> = Mutex::new(None);
static FONTS: Mutex<[isize; 3]> = Mutex::new([0; 3]);
static DIALOG: AtomicIsize = AtomicIsize::new(0);
static DPI: AtomicU32 = AtomicU32::new(96);
static SHOWN: AtomicBool = AtomicBool::new(false);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Показывает окно, пока работает `work`. До первого сообщения окно скрыто.
pub fn run(work: impl FnOnce(&mut Window) -> bool + Send + 'static) -> io::Result<bool> {
    let hwnd = create()?;
    DIALOG.store(hwnd as isize, SeqCst);
    let worker = thread::Builder::new().spawn(move || {
        // И после паники: иначе окно осталось бы навсегда.
        struct End;
        impl Drop for End {
            fn drop(&mut self) {
                post(FINISH);
            }
        }
        let _end = End;
        work(&mut Window { closed: false })
    })?;
    // SAFETY: обычный цикл сообщений своего потока.
    unsafe {
        let mut m: MSG = std::mem::zeroed();
        while GetMessageW(&mut m, null_mut(), 0, 0) > 0 {
            if IsDialogMessageW(hwnd, &m) == 0 {
                TranslateMessage(&m);
                DispatchMessageW(&m);
            }
        }
    }
    worker
        .join()
        .map_err(|_| io::Error::other("сбой установки"))
}

/// Видимое окно, к которому Windows привяжет свой запрос.
pub fn owner() -> HWND {
    if SHOWN.load(SeqCst) {
        DIALOG.load(SeqCst) as HWND
    } else {
        null_mut()
    }
}

/// Последнее средство, когда своего окна нет.
pub fn alert(text: &str) {
    let flags = MB_OK | MB_ICONERROR | MB_SETFOREGROUND;
    // SAFETY: строки живут до конца вызова.
    unsafe {
        MessageBoxW(
            null_mut(),
            wide(text).as_ptr(),
            wide(PRODUCT).as_ptr(),
            flags,
        )
    };
}

/// Видимое окно процесса.
fn window_of(pid: u32) -> Option<HWND> {
    unsafe extern "system" fn check(h: HWND, l: LPARAM) -> i32 {
        let want = &mut *(l as *mut (u32, HWND));
        let mut pid = 0;
        GetWindowThreadProcessId(h, &mut pid);
        if pid != want.0 || IsWindowVisible(h) == 0 {
            return 1;
        }
        want.1 = h;
        0
    }
    let mut want: (u32, HWND) = (pid, null_mut());
    // SAFETY: указатель живёт до конца перебора.
    unsafe { EnumWindows(Some(check), &raw mut want as LPARAM) };
    (!want.1.is_null()).then_some(want.1)
}

/// Ждёт, пока окно обработает сообщение.
fn send(message: u32) {
    // SAFETY: без указателей. Поток окна отвечает всегда: сам он ничего не ждёт.
    unsafe { SendMessageW(DIALOG.load(SeqCst) as HWND, message, 0, 0) };
}

fn post(message: u32) {
    // SAFETY: без указателей; закрытое окно даст ошибку, она безвредна.
    unsafe { PostMessageW(DIALOG.load(SeqCst) as HWND, message, 0, 0) };
}

pub struct Window {
    /// Человек уже прочёл об ошибке и закрыл окно.
    pub closed: bool,
}

impl Window {
    fn show(&mut self, view: View) {
        *lock(&VIEW) = Some(view);
        post(REFRESH);
    }

    fn wait(&mut self, view: View) -> Receiver<usize> {
        let (tx, rx) = sync_channel(1);
        *lock(&ANSWER) = Some(tx);
        self.show(view);
        rx
    }

    fn question(&mut self, heading: &str, text: &str, yes: &'static str, no: &'static str) -> bool {
        // По умолчанию «нет»: случайный Enter ничего не меняет.
        let rx = self.wait(View {
            heading: heading.into(),
            text: text.into(),
            buttons: vec![(yes, Act::Answer(0)), (no, Act::Answer(1))],
            default: 1,
            close: Some(Act::Answer(1)),
            ..View::default()
        });
        rx.recv() == Ok(0)
    }
}

const CLOSE: &str = "Закрыть";

impl Ui for Window {
    fn is_window(&self) -> bool {
        true
    }

    /// Подробности текстового режима: в окне вместо них `status`.
    fn say(&mut self, _: &str) {}

    fn confirm(&mut self, question: &str) -> bool {
        let (text, heading) = question.rsplit_once('\n').unwrap_or(("", question));
        self.question(heading, text, "Да", "Нет")
    }

    fn again(&mut self, error: &str) -> bool {
        let rx = self.wait(View {
            heading: "Не получилось".into(),
            text: error.into(),
            buttons: vec![("Повторить", Act::Answer(0)), (CLOSE, Act::Answer(1))],
            close: Some(Act::Answer(1)),
            ..View::default()
        });
        self.closed = rx.recv() != Ok(0);
        !self.closed
    }

    fn status(&mut self, text: &str, detail: &str, can_cancel: bool) {
        let cancel = can_cancel.then_some(Act::Quit);
        self.show(View {
            heading: text.into(),
            text: detail.into(),
            buttons: cancel.map(|c| ("Отмена", c)).into_iter().collect(),
            close: cancel,
            ..View::default()
        });
    }

    fn before_rights(&mut self) {
        self.status("Windows просит разрешение", "Нажмите «Да».", false);
        // Запросу нужен видимый владелец, иначе он остаётся свёрнутым на панели задач.
        send(REFRESH);
    }

    fn hand_over(&mut self, to: &Elevated) {
        self.status("Продолжение в новом окне", "Сейчас оно откроется.", false);
        // SAFETY: без указателей.
        unsafe { AllowSetForegroundWindow(to.pid()) };
        // До появления второго окна первое остаётся: на экране всегда что-то есть.
        while !to.wait(30) {
            let Some(other) = window_of(to.pid()) else {
                continue;
            };
            // SAFETY: без указателей.
            unsafe {
                if GetForegroundWindow() == DIALOG.load(SeqCst) as HWND {
                    SetForegroundWindow(other);
                }
            }
            send(HIDE);
            return;
        }
    }

    fn code(&mut self, code: &str, hostname: &str, minutes: u64) {
        self.show(View {
            heading: "Подтвердите в панели".into(),
            code: code.into(),
            text: format!(
                "Компьютер: {hostname}\nОткройте панель {PRODUCT}, сверьте код и подтвердите \
                 подключение. Код действует {minutes} мин."
            ),
            buttons: vec![("Отмена", Act::Quit)],
            close: Some(Act::Quit),
            ..View::default()
        });
    }

    fn done(&mut self, text: &str) {
        let rx = self.wait(View {
            heading: text.into(),
            text: "Окно закроется само.".into(),
            buttons: vec![(CLOSE, Act::Answer(0))],
            close: Some(Act::Answer(0)),
            ..View::default()
        });
        let _: Result<usize, RecvTimeoutError> = rx.recv_timeout(DONE);
    }

    fn tell(&mut self, heading: &str, text: &str) {
        let rx = self.wait(View {
            heading: heading.into(),
            text: text.into(),
            buttons: vec![(CLOSE, Act::Answer(0))],
            close: Some(Act::Answer(0)),
            ..View::default()
        });
        let _ = rx.recv();
    }

    fn wants_removal(&mut self, state: &str, _: &str) -> bool {
        let rx = self.wait(View {
            heading: state.into(),
            buttons: vec![
                ("Удалить программу", Act::Answer(1)),
                (CLOSE, Act::Answer(0)),
            ],
            default: 1,
            close: Some(Act::Answer(0)),
            ..View::default()
        });
        rx.recv() == Ok(1)
            && self.question(
                "Удалить программу с этого компьютера?",
                "Вместе с ней удалятся её ключ и настройки. Из панели компьютером управлять \
                 будет нельзя.",
                "Удалить",
                "Отмена",
            )
    }
}

fn act(a: Option<Act>) {
    match a {
        Some(Act::Answer(i)) => {
            // Второе нажатие отвечать уже некому.
            if let Some(tx) = lock(&ANSWER).take() {
                let _ = tx.try_send(i);
            }
        }
        Some(Act::Quit) => {
            // Замок не даёт установке начаться, пока программа завершается.
            let view = lock(&VIEW);
            if matches!(&*view, Some(v) if matches!(v.close, Some(Act::Quit))) {
                std::process::exit(TOLD.into());
            }
        }
        None => {}
    }
}

fn create() -> io::Result<HWND> {
    let style = WS_POPUP | WS_CAPTION | WS_SYSMENU;
    // DLGTEMPLATE: стиль, расширенный стиль, число элементов, место, размер, затем пустые меню,
    // класс и заголовок. Элементы добавляются ниже.
    let mut template = [0u32; 8];
    template[0] = style;
    // SAFETY: шаблон выровнен и длиннее заголовка, строки завершены нулём, дочерние окна
    // принадлежат диалогу.
    unsafe {
        // Кнопки в обычном виде рисует шестая версия, её задаёт манифест приложения.
        let lib = LoadLibraryExW(
            wide("comctl32.dll").as_ptr(),
            null_mut(),
            LOAD_LIBRARY_SEARCH_SYSTEM32,
        );
        if !lib.is_null() {
            if let Some(f) = GetProcAddress(lib, c"InitCommonControls".as_ptr().cast()) {
                type Init = unsafe extern "system" fn();
                std::mem::transmute::<unsafe extern "system" fn() -> isize, Init>(f)();
            }
        }
        let instance = GetModuleHandleW(null());
        let hwnd = CreateDialogIndirectParamW(
            instance,
            template.as_ptr().cast(),
            null_mut(),
            Some(proc),
            0,
        );
        check_bool(i32::from(!hwnd.is_null()))?;
        SetWindowTextW(hwnd, wide(PRODUCT).as_ptr());
        for (size, kind) in [(SM_CXICON, ICON_BIG), (SM_CXSMICON, ICON_SMALL)] {
            let size = GetSystemMetrics(size);
            // Ресурс номер 1.
            let icon = LoadImageW(instance, 1 as _, IMAGE_ICON, size, size, LR_SHARED);
            SendMessageW(hwnd, WM_SETICON, kind as usize, icon as isize);
        }
        // SS_NOPREFIX и SS_EDITCONTROL.
        const LABEL: u32 = 0x80 | 0x2000;
        for id in [HEADING, CODE, TEXT] {
            child(hwnd, "STATIC", LABEL, id)?;
        }
        for i in 0..2 {
            child(hwnd, "BUTTON", WS_TABSTOP, BUTTON + i)?;
        }
        Ok(hwnd)
    }
}

unsafe fn child(parent: HWND, class: &str, style: u32, id: i32) -> io::Result<()> {
    let h = CreateWindowExW(
        0,
        wide(class).as_ptr(),
        wide("").as_ptr(),
        WS_CHILD | style,
        0,
        0,
        0,
        0,
        parent,
        id as usize as _,
        GetModuleHandleW(null()),
        null(),
    );
    check_bool(i32::from(!h.is_null()))
}

/// Масштаб экрана, на котором окно. Функции нет в Windows старше 1607.
unsafe fn window_dpi(hwnd: HWND) -> u32 {
    let user32 = GetModuleHandleW(wide("user32.dll").as_ptr());
    let dpi = match GetProcAddress(user32, c"GetDpiForWindow".as_ptr().cast()) {
        Some(f) => {
            type Get = unsafe extern "system" fn(HWND) -> u32;
            std::mem::transmute::<unsafe extern "system" fn() -> isize, Get>(f)(hwnd)
        }
        None => system_dpi(),
    };
    dpi.clamp(96, 960)
}

unsafe fn system_dpi() -> u32 {
    let dc = GetDC(null_mut());
    let dpi = GetDeviceCaps(dc, LOGPIXELSY as i32);
    ReleaseDC(null_mut(), dc);
    dpi.max(96) as u32
}

/// Обычный шрифт Windows, увеличенный в `size`/10 раз.
unsafe fn font(dpi: u32, size: i32, bold: bool) -> HFONT {
    let mut m: NONCLIENTMETRICSW = std::mem::zeroed();
    m.cbSize = size_of::<NONCLIENTMETRICSW>() as u32;
    SystemParametersInfoW(SPI_GETNONCLIENTMETRICS, m.cbSize, (&raw mut m).cast(), 0);
    let mut f = m.lfMessageFont;
    f.lfHeight = f.lfHeight * dpi as i32 * size / (system_dpi() as i32 * 10);
    if bold {
        f.lfWeight = 600;
    }
    CreateFontIndirectW(&f)
}

unsafe fn measure(hwnd: HWND, font: HFONT, text: &[u16], width: i32) -> (i32, i32) {
    let mut r = RECT {
        left: 0,
        top: 0,
        right: width,
        bottom: 0,
    };
    let dc = GetDC(hwnd);
    let old = SelectObject(dc, font as _);
    let flags = DT_CALCRECT | DT_WORDBREAK | DT_NOPREFIX | DT_EDITCONTROL;
    DrawTextW(dc, text.as_ptr(), -1, &mut r, flags);
    SelectObject(dc, old);
    ReleaseDC(hwnd, dc);
    (r.right, r.bottom)
}

/// Приводит окно к тому, что лежит в `VIEW`.
unsafe fn refresh(hwnd: HWND) {
    let Some(v) = lock(&VIEW).clone() else {
        return;
    };
    let is_first = !SHOWN.load(SeqCst);
    if is_first {
        DPI.store(window_dpi(hwnd), SeqCst);
    }
    let dpi = DPI.load(SeqCst);
    let px = |n: i32| n * dpi as i32 / 96;
    let fonts = [
        font(dpi, 14, true),
        font(dpi, 50, true),
        font(dpi, 10, false),
    ];
    let (width, margin) = (px(420), px(22));
    let mut y = px(20);
    for ((id, text), font) in [(HEADING, &v.heading), (CODE, &v.code), (TEXT, &v.text)]
        .into_iter()
        .zip(fonts)
    {
        let h = GetDlgItem(hwnd, id);
        let mut old = [0u16; 2048];
        let n = GetWindowTextW(h, old.as_mut_ptr(), old.len() as i32) as usize;
        // Надпись Windows переносит строки по \r\n.
        let text = wide(text.replace('\n', "\r\n"));
        let is_new = old[..n] != text[..text.len() - 1];
        SendMessageW(h, WM_SETFONT, font as usize, 0);
        if is_new {
            SetWindowTextW(h, text.as_ptr());
        }
        let is_empty = text.len() == 1;
        let (_, height) = measure(hwnd, font, &text, width - 2 * margin);
        MoveWindow(h, margin, y, width - 2 * margin, height, 1);
        ShowWindow(h, if is_empty { SW_HIDE } else { SW_SHOWNA });
        if !is_empty {
            y += height + px(12);
        }
        if is_new && !is_empty {
            // Диктор прочтёт перемену, даже если фокус остался на кнопке.
            NotifyWinEvent(EVENT_SYSTEM_ALERT, h, OBJID_CLIENT, 0);
        }
    }
    let (high, pad) = (px(30), px(16));
    // Окно не прыгает от коротких сообщений.
    y = (y + px(8)).max(px(110));
    let mut x = width - margin;
    for i in (0..2).rev() {
        let h = GetDlgItem(hwnd, BUTTON + i as i32);
        let Some((name, _)) = v.buttons.get(i) else {
            ShowWindow(h, SW_HIDE);
            continue;
        };
        let name = wide(name);
        let w = (measure(hwnd, fonts[2], &name, width).0 + 2 * pad).max(px(92));
        x -= w;
        SendMessageW(h, WM_SETFONT, fonts[2] as usize, 0);
        SetWindowTextW(h, name.as_ptr());
        MoveWindow(h, x, y, w, high, 1);
        ShowWindow(h, SW_SHOWNA);
        x -= px(10);
    }
    let height = y + high + px(18);

    let mut outer: RECT = std::mem::zeroed();
    let mut inner: RECT = std::mem::zeroed();
    GetWindowRect(hwnd, &mut outer);
    GetClientRect(hwnd, &mut inner);
    let w = width + (outer.right - outer.left) - inner.right;
    let h = height + (outer.bottom - outer.top) - inner.bottom;
    let middle = if is_first {
        let mut m: MONITORINFO = std::mem::zeroed();
        m.cbSize = size_of::<MONITORINFO>() as u32;
        GetMonitorInfoW(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST), &mut m);
        POINT {
            x: (m.rcWork.left + m.rcWork.right) / 2,
            y: (m.rcWork.top + m.rcWork.bottom) / 2,
        }
    } else {
        POINT {
            x: (outer.left + outer.right) / 2,
            y: (outer.top + outer.bottom) / 2,
        }
    };
    let flags = SWP_NOZORDER | SWP_NOACTIVATE;
    SetWindowPos(
        hwnd,
        null_mut(),
        middle.x - w / 2,
        middle.y - h / 2,
        w,
        h,
        flags,
    );
    InvalidateRect(hwnd, null(), 1);
    let old = std::mem::replace(&mut *lock(&FONTS), fonts.map(|f| f as isize));
    for f in old.into_iter().filter(|&f| f != 0) {
        DeleteObject(f as _);
    }

    // Закрыть нельзя: крестик серый.
    let menu = GetSystemMenu(hwnd, 0);
    let grey = if v.close.is_some() {
        MF_ENABLED
    } else {
        MF_GRAYED
    };
    EnableMenuItem(menu, SC_CLOSE, MF_BYCOMMAND | grey);
    if is_first {
        SHOWN.store(true, SeqCst);
        ShowWindow(hwnd, SW_SHOWNORMAL);
        if SetForegroundWindow(hwnd) == 0 {
            // Фокус Windows не отдала. Пусть окно хотя бы не окажется под чужими.
            for place in [HWND_TOPMOST, HWND_NOTOPMOST] {
                SetWindowPos(
                    hwnd,
                    place,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );
            }
        }
    }
    if !v.buttons.is_empty() {
        let id = BUTTON + v.default as i32;
        SendMessageW(hwnd, DM_SETDEFID, id as usize, 0);
        SendMessageW(hwnd, WM_NEXTDLGCTL, GetDlgItem(hwnd, id) as usize, 1);
    }
    // Сразу: запрос прав затемняет экран вместе с тем, что нарисовано.
    RedrawWindow(hwnd, null(), null_mut(), RDW_UPDATENOW | RDW_ALLCHILDREN);
}

unsafe extern "system" fn proc(hwnd: HWND, message: u32, w: WPARAM, l: LPARAM) -> isize {
    match message {
        WM_INITDIALOG => 0,
        FINISH => {
            DestroyWindow(hwnd);
            1
        }
        HIDE => {
            // Без содержимого запоздавший `REFRESH` окно не вернёт.
            *lock(&VIEW) = None;
            ShowWindow(hwnd, SW_HIDE);
            SHOWN.store(false, SeqCst);
            1
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            1
        }
        // В `REFRESH` масштаб передаёт только проверка: `WM_DPICHANGED` из чужой программы
        // Windows не доставляет.
        WM_DPICHANGED | REFRESH => {
            if w != 0 {
                DPI.store(((w & 0xffff) as u32).clamp(96, 960), SeqCst);
            }
            refresh(hwnd);
            1
        }
        WM_CTLCOLORDLG | WM_CTLCOLORSTATIC | WM_CTLCOLORBTN => {
            SetBkColor(w as _, GetSysColor(COLOR_WINDOW));
            SetTextColor(w as _, GetSysColor(COLOR_WINDOWTEXT));
            GetSysColorBrush(COLOR_WINDOW) as LRESULT
        }
        WM_CLOSE => {
            pressed(None);
            1
        }
        WM_COMMAND => {
            match (w & 0xffff) as i32 {
                IDCANCEL => pressed(None),
                id @ (BUTTON | 102) if w >> 16 == 0 && l != 0 => {
                    pressed(Some((id - BUTTON) as usize));
                }
                _ => {}
            }
            1
        }
        _ => 0,
    }
}

/// `None`: крестик или Esc.
fn pressed(button: Option<usize>) {
    let a = lock(&VIEW).as_ref().and_then(|v| match button {
        Some(i) => v.buttons.get(i).map(|b| b.1),
        None => v.close,
    });
    act(a);
}
