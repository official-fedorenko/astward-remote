//! Настоящий ввод, только в собственное окно и только когда за компьютером никого нет:
//! `cargo test -p screen --test input -- --ignored`. Снимков не делает.
#![cfg(windows)]

#[path = "../../../tools/test_program.rs"]
mod test_program;

use homectl_module_sdk::{json, Value};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};
use test_program::program;
use windows::{
    core::{w, PCWSTR},
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::Gdi::ClientToScreen,
        System::{LibraryLoader::GetModuleHandleW, SystemInformation::GetTickCount},
        UI::{
            HiDpi::{SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2},
            Input::KeyboardAndMouse::{
                GetAsyncKeyState, GetLastInputInfo, SendInput, SetFocus, INPUT, INPUT_0,
                INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYBD_EVENT_FLAGS, KEYEVENTF_KEYUP,
                LASTINPUTINFO, MOUSEEVENTF_MOVE, MOUSEINPUT, VIRTUAL_KEY,
            },
            WindowsAndMessaging::{
                CreateWindowExW, DefWindowProcW, DispatchMessageW, FindWindowW,
                GetForegroundWindow, GetMessageW, GetSystemMetrics, GetWindowRect, GetWindowTextW,
                IsWindowVisible, PostQuitMessage, RegisterClassW, SendMessageW,
                SetForegroundWindow, ShowWindow, TranslateMessage, WindowFromPoint, MSG,
                SM_CXSCREEN, SW_HIDE, SW_SHOW, WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP, WM_CHAR,
                WM_CLOSE, WM_DESTROY, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP,
                WM_MOUSEHWHEEL, WM_MOUSEWHEEL, WM_RBUTTONDOWN, WM_SETTEXT, WNDCLASSW, WS_CHILD,
                WS_EX_TOPMOST, WS_POPUP, WS_VISIBLE,
            },
        },
    },
};

const TITLE: &str = "Проверка ввода Astward Remote";
const SECOND: &str = "Второе окно проверки";

/// Нашему окну: фокус ему самому, а не полю; вернуть всё как было.
const PLAIN: u32 = WM_APP + 1;
const RESET: u32 = WM_APP + 2;
/// Эти знаки в окне без поля выводят вперёд второе окно.
const ENTER: usize = 0x0d;
const SWITCH: usize = '!' as usize;

/// Верхнее окно, поле и второе окно.
static WINDOWS: Mutex<[isize; 3]> = Mutex::new([0; 3]);
/// Знаков пришло мимо поля.
static CHARS: AtomicUsize = AtomicUsize::new(0);

/// Сообщения мыши: вид, координаты (у колеса поворот).
static SEEN: Mutex<Vec<(u32, i32, i32)>> = Mutex::new(Vec::new());

unsafe extern "system" fn handle(h: HWND, m: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let turn = i32::from((wp.0 >> 16) as i16);
    let at = (i32::from(lp.0 as i16), i32::from((lp.0 >> 16) as i16));
    let [top, edit, second] = WINDOWS.lock().unwrap().map(|w| HWND(w as *mut _));
    match m {
        // SAFETY: окна этого потока.
        WM_CHAR => unsafe {
            CHARS.fetch_add(1, Ordering::Relaxed);
            if h == top && matches!(wp.0, ENTER | SWITCH) {
                let _ = ShowWindow(second, SW_SHOW);
                let _ = SetForegroundWindow(second);
            }
        },
        // SAFETY: окна этого потока.
        PLAIN => unsafe {
            CHARS.store(0, Ordering::Relaxed);
            let _ = SetFocus(Some(top));
        },
        // SAFETY: окна этого потока.
        RESET => unsafe {
            let _ = SetForegroundWindow(top);
            let _ = ShowWindow(second, SW_HIDE);
            let _ = SetFocus(Some(edit));
        },
        WM_LBUTTONDOWN | WM_LBUTTONUP | WM_LBUTTONDBLCLK | WM_RBUTTONDOWN => {
            SEEN.lock().unwrap().push((m, at.0, at.1));
        }
        WM_MOUSEWHEEL | WM_MOUSEHWHEEL => SEEN.lock().unwrap().push((m, turn, 0)),
        // SAFETY: без указателей.
        WM_DESTROY => unsafe { PostQuitMessage(0) },
        // SAFETY: параметры от системы.
        _ => return unsafe { DefWindowProcW(h, m, wp, lp) },
    }
    LRESULT(0)
}

/// Окно вверху посередине, под полоской: заодно видно, мешает ли она щелчкам.
struct Window {
    top: HWND,
    edit: HWND,
}

impl Window {
    fn open() -> Self {
        let (tell, told) = mpsc::channel();
        // SAFETY: окно создаёт и обслуживает один поток.
        thread::spawn(move || unsafe {
            let instance = GetModuleHandleW(None).unwrap().into();
            let class = w!("homectl-input-test");
            RegisterClassW(&WNDCLASSW {
                lpfnWndProc: Some(handle),
                hInstance: instance,
                lpszClassName: class,
                ..Default::default()
            });
            let title: Vec<u16> = TITLE.encode_utf16().chain([0]).collect();
            let x = (GetSystemMetrics(SM_CXSCREEN) - 900) / 2;
            let style = WS_POPUP | WS_VISIBLE;
            let title = PCWSTR(title.as_ptr());
            let top = CreateWindowExW(
                WS_EX_TOPMOST,
                class,
                title,
                style,
                x,
                0,
                900,
                400,
                None,
                None,
                Some(instance),
                None,
            )
            .unwrap();
            const MULTILINE_WANT_RETURN: u32 = 0x1044;
            let style = WS_CHILD | WS_VISIBLE | WINDOW_STYLE(MULTILINE_WANT_RETURN);
            let edit = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("EDIT"),
                None,
                style,
                10,
                200,
                880,
                190,
                Some(top),
                None,
                Some(instance),
                None,
            )
            .unwrap();
            let title: Vec<u16> = SECOND.encode_utf16().chain([0]).collect();
            let title = PCWSTR(title.as_ptr());
            let second = CreateWindowExW(
                WS_EX_TOPMOST,
                class,
                title,
                WS_POPUP,
                x,
                0,
                900,
                400,
                None,
                None,
                Some(instance),
                None,
            )
            .unwrap();
            *WINDOWS.lock().unwrap() = [top, edit, second].map(|w| w.0 as isize);
            let _ = SetForegroundWindow(top);
            let _ = SetFocus(Some(edit));
            tell.send((top.0 as isize, edit.0 as isize)).unwrap();
            let mut m = MSG::default();
            while GetMessageW(&mut m, None, 0, 0).0 > 0 {
                let _ = TranslateMessage(&m);
                DispatchMessageW(&m);
            }
        });
        let (top, edit) = told.recv().unwrap();
        thread::sleep(Duration::from_millis(300));
        Self {
            top: HWND(top as *mut _),
            edit: HWND(edit as *mut _),
        }
    }

    fn check(&self) {
        // SAFETY: без указателей.
        let front = unsafe { GetForegroundWindow() };
        assert_eq!(front, self.top, "окно не в фокусе, ввод не посылаем");
    }

    /// Точка стола по точке окна.
    fn at(&self, x: i32, y: i32) -> (i32, i32) {
        let mut p = POINT { x, y };
        // SAFETY: указатель на локальную переменную.
        unsafe {
            let _ = ClientToScreen(self.top, &mut p);
        }
        (p.x, p.y)
    }

    fn text(&self) -> String {
        let mut buf = [0u16; 4096];
        // SAFETY: длина буфера передаётся вместе с ним.
        let n = unsafe { GetWindowTextW(self.edit, &mut buf) };
        String::from_utf16_lossy(&buf[..n as usize])
    }

    fn clear(&self) {
        SEEN.lock().unwrap().clear();
        let empty = [0u16];
        // SAFETY: строка с нулём на конце живёт до ответа.
        unsafe {
            let text = LPARAM(empty.as_ptr() as isize);
            SendMessageW(self.edit, WM_SETTEXT, Some(WPARAM(0)), Some(text));
        }
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        // SAFETY: без указателей.
        unsafe { SendMessageW(self.top, WM_CLOSE, None, None) };
    }
}

struct Home(PathBuf);

impl Home {
    fn start(&self, action: &str, args: Value) -> Child {
        let mut child = Command::new(program("screen"))
            .env("LOCALAPPDATA", &self.0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let start = json!({"t": "start", "api": 1, "id": 1, "action": action, "args": args});
        let line = format!("{start}\n");
        let stdin = child.stdin.as_mut().unwrap();
        stdin.write_all(line.as_bytes()).unwrap();
        child
    }

    fn finish(mut child: Child) -> Value {
        let stdin = child.stdin.take();
        let out = child.wait_with_output().unwrap();
        drop(stdin);
        assert!(out.stderr.is_empty(), "stderr не пуст");
        let text = String::from_utf8(out.stdout).unwrap();
        serde_json::from_str(text.lines().last().unwrap()).unwrap()
    }

    fn act(&self, window: &Window, view: &str, mut steps: Vec<Value>) -> Value {
        window.check();
        steps.insert(0, json!({"do": "expect", "window": TITLE.to_uppercase()}));
        let steps = Value::from(steps).to_string();
        let args = json!({"steps": steps, "view": view, "look": false, "settle_ms": 100});
        let last = Self::finish(self.start("act", args));
        assert_eq!(last["t"], "done", "{}", last["message"]);
        last["result"].clone()
    }
}

fn idle_ms() -> u32 {
    let mut info = LASTINPUTINFO {
        cbSize: size_of::<LASTINPUTINFO>() as u32,
        dwTime: 0,
    };
    // SAFETY: размер структуры указан.
    unsafe {
        let _ = GetLastInputInfo(&mut info);
        GetTickCount().wrapping_sub(info.dwTime)
    }
}

fn rect(window: HWND) -> RECT {
    let mut r = RECT::default();
    // SAFETY: указатель на локальную переменную.
    unsafe { GetWindowRect(window, &mut r) }.unwrap();
    r
}

#[test]
#[ignore = "двигает мышь и печатает в своём окне"]
fn steps_reach_the_window() {
    assert!(
        idle_ms() > 60_000,
        "за компьютером работают, ввод не посылаем"
    );
    // SAFETY: без указателей.
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    let home = Home(std::env::temp_dir().join(format!("homectl-input-{}", std::process::id())));
    fs::create_dir_all(&home.0).unwrap();
    let info = Home::finish(home.start("info", json!({})));
    let all = info["result"]["displays"].as_array().unwrap();
    let main = all.iter().find(|d| d["primary"] == true).unwrap();
    let (n, w, h) = (&main["display"], &main["width"], &main["height"]);
    // Картинка в размер монитора: точки картинки и стола совпадают.
    let view = format!("1:{n}:0,0,{w},{h}:0,0,{w},{h}:{w},{h}");
    let window = Window::open();

    // Текст, клавиши, сочетания.
    let text = "Привет, мир! Hello €№ 😀 ёЁ {}[]\n\tконец";
    let step = json!({"do": "text", "text": text});
    let result = home.act(&window, &view, vec![step]);
    assert_eq!(
        (&result["stopped"], &result["done"]),
        (&Value::Null, &json!(2))
    );
    assert_eq!(result["window"]["elevated"], false);
    assert_eq!(window.text(), text.replace('\n', "\r\n"));
    let long = "ж😀".repeat(500);
    window.clear();
    let result = home.act(&window, &view, vec![json!({"do": "text", "text": long})]);
    // Окно разбирает поток смайликов медленнее, чем модуль его посылает.
    let until = Instant::now() + Duration::from_secs(20);
    while window.text() != long && Instant::now() < until {
        thread::sleep(Duration::from_millis(50));
    }
    let got = window.text();
    let (a, b) = (got.chars().count(), long.chars().count());
    assert!(got == long, "длинный текст: {a} знаков из {b}, {result}");
    let keys = |keys: &str, count: u32| json!({"do": "key", "keys": keys, "count": count});
    window.clear();
    let steps = vec![
        json!({"do": "text", "text": "abcdef"}),
        keys("left", 2),
        keys("shift+home", 1),
        keys("delete", 1),
    ];
    home.act(&window, &view, steps);
    assert_eq!(window.text(), "ef", "стрелка, shift+home, delete");

    // Мышь: точно в точку, двойной и правый щелчки, перетаскивание, колесо.
    window.clear();
    let (x, y) = window.at(40, 100);
    let (x2, y2) = window.at(333, 151);
    let steps = vec![
        json!({"do": "click", "x": x, "y": y}),
        json!({"do": "click", "x": x2, "y": y2, "button": "right", "hold": "ctrl+shift"}),
        json!({"do": "drag", "x": x, "y": y, "to_x": x2, "to_y": y2, "ms": 100}),
        json!({"do": "scroll", "x": x, "y": y, "dy": 2, "dx": -1}),
    ];
    let result = home.act(&window, &view, steps);
    assert_eq!(result["stopped"], Value::Null);
    assert_eq!(result["cursor"], json!({"x": x, "y": y}));
    let seen = SEEN.lock().unwrap().clone();
    let of = |kinds: &[u32]| -> Vec<_> {
        seen.iter()
            .filter(|s| kinds.contains(&s.0))
            .copied()
            .collect()
    };
    assert_eq!(
        of(&[WM_LBUTTONDOWN, WM_LBUTTONUP, WM_RBUTTONDOWN]),
        [
            (WM_LBUTTONDOWN, 40, 100),
            (WM_LBUTTONUP, 40, 100),
            (WM_RBUTTONDOWN, 333, 151),
            (WM_LBUTTONDOWN, 40, 100),
            (WM_LBUTTONUP, 333, 151),
        ]
    );
    let wheel = of(&[WM_MOUSEWHEEL, WM_MOUSEHWHEEL]);
    assert_eq!(
        wheel,
        [
            (WM_MOUSEWHEEL, -120, 0),
            (WM_MOUSEHWHEEL, -120, 0),
            (WM_MOUSEWHEEL, -120, 0)
        ]
    );

    // Полоска на месте; щелчок сквозь неё проходит, а кнопка уступает.
    // SAFETY: строки постоянные, окна только читаются.
    let (strip, button) = unsafe {
        let strip = FindWindowW(w!("homectl-screen-assist"), None).unwrap();
        let button = FindWindowW(w!("homectl-screen-stop"), None).unwrap();
        assert!(IsWindowVisible(strip).as_bool() && IsWindowVisible(button).as_bool());
        (strip, button)
    };
    for (target, moved) in [(rect(strip), false), (rect(button), true)] {
        window.clear();
        let (x, y) = (
            (target.left + target.right) / 2,
            (target.top + target.bottom) / 2,
        );
        home.act(&window, &view, vec![json!({"do": "click", "x": x, "y": y})]);
        let count = SEEN.lock().unwrap().len();
        assert_eq!(count, 2, "щелчок не дошёл до окна");
        assert_eq!(rect(button).top != target.top, moved);
    }

    // Другое окно и хозяин за компьютером.
    window.clear();
    let mark = "МЕТКА-Pa55";
    let expect = json!({"do": "expect", "window": mark});
    let result = home.act(
        &window,
        &view,
        vec![expect, json!({"do": "text", "text": mark})],
    );
    assert_eq!(
        result["stopped"],
        json!({"step": 2, "code": "wrong_window"})
    );
    assert!(!result.to_string().contains("МЕТКА") && window.text().is_empty());
    let (child, began) = {
        window.check();
        let steps = json!([{"do": "wait", "ms": 1500}, {"do": "text", "text": mark}]);
        let args = json!({"steps": steps.to_string(), "look": false});
        (home.start("act", args), Instant::now())
    };
    thread::sleep(Duration::from_millis(1000).saturating_sub(began.elapsed()));
    nudge(&window);
    let result = Home::finish(child)["result"].clone();
    assert_eq!(result["stopped"], json!({"step": 2, "code": "user_active"}));
    assert!(window.text().is_empty());

    // Длинные шаги: без хозяина доходят до конца, с ним останавливаются посередине.
    let mut stranger = Stranger::start();
    let (x, y) = window.at(40, 100);
    let (x2, y2) = window.at(800, 151);
    for step in [
        json!({"do": "text", "text": "ж".repeat(1600)}),
        json!({"do": "key", "keys": "left", "count": 50}),
        json!({"do": "scroll", "x": x, "y": y, "dy": 50}),
        json!({"do": "drag", "x": x, "y": y, "to_x": x2, "to_y": y2, "ms": 2500}),
    ] {
        window.clear();
        let result = home.act(&window, &view, vec![step.clone()]);
        assert_eq!(
            result["stopped"],
            Value::Null,
            "ложная тревога: {}",
            step["do"]
        );
        window.clear();
        window.check();
        stranger.press_after(900);
        let result = home.act(&window, &view, vec![step.clone()]);
        let want = json!({"step": 2, "code": "user_active"});
        assert_eq!(result["stopped"], want, "{}", step["do"]);
        stranger.wait();
    }
    drop(stranger);

    // Окно сменилось посреди текста: дальше не печатаем. После Enter смена разрешена.
    // Второе окно тоже наше.
    for (sign, code, chars) in [("!", json!("wrong_window"), 40), ("\n", Value::Null, 201)] {
        // SAFETY: без указателей.
        unsafe { SendMessageW(window.top, PLAIN, None, None) };
        let text = format!("{sign}{}", "ж".repeat(200));
        let result = home.act(&window, &view, vec![json!({"do": "text", "text": text})]);
        assert_eq!(result["stopped"]["code"], code);
        assert_eq!(CHARS.load(Ordering::Relaxed), chars);
        assert_eq!(result["window"]["title"], SECOND);
        // SAFETY: без указателей.
        unsafe { SendMessageW(window.top, RESET, None, None) };
        thread::sleep(Duration::from_millis(100));
    }

    // Заголовок после скрытого текста не возвращается.
    let hidden = json!({"do": "text", "text": "ж", "hide": true});
    let result = home.act(&window, &view, vec![hidden]);
    assert_eq!(result["window"], json!({"title": null, "elevated": false}));

    // Ничего не осталось нажатым.
    for vk in [0x01, 0x02, 0x10, 0x11, 0x12] {
        // SAFETY: без указателей.
        assert!(unsafe { GetAsyncKeyState(vk) } >= 0, "нажата {vk:x}");
    }

    // Кнопка «Остановить» посреди действия. Сообщение прямо нашей кнопке, без мыши.
    let steps = json!([{"do": "wait", "ms": 5000}]).to_string();
    let child = home.start("act", json!({"steps": steps}));
    thread::sleep(Duration::from_millis(700));
    let began = Instant::now();
    // SAFETY: без указателей.
    unsafe { SendMessageW(button, WM_LBUTTONDOWN, None, None) };
    let result = Home::finish(child)["result"].clone();
    assert!(began.elapsed() < Duration::from_secs(1));
    assert_eq!(
        result["stopped"],
        json!({"step": 1, "code": "stopped_by_user"})
    );
    assert!(result["window"].is_null() && result["width"].is_null());
    assert_eq!(
        Home::finish(home.start("look", json!({})))["code"],
        "stopped_by_user"
    );
    thread::sleep(Duration::from_secs(5));
    // SAFETY: строка постоянная.
    let left = unsafe { FindWindowW(w!("homectl-screen-assist"), None) };
    assert!(left.is_err(), "полоска не убрана");
    fs::remove_dir_all(&home.0).unwrap();

    // Файл остановки записать некуда: запрет держит полоска, пока жива.
    fs::create_dir_all(&home.0).unwrap();
    fs::write(home.0.join("homectl"), "").unwrap();
    let steps = json!([{"do": "wait", "ms": 5000}]).to_string();
    let child = home.start("act", json!({"steps": steps, "look": false}));
    thread::sleep(Duration::from_millis(1000));
    // SAFETY: строки постоянные, окна созданы нашей же полоской.
    let strip = unsafe {
        let button = FindWindowW(w!("homectl-screen-stop"), None).unwrap();
        SendMessageW(button, WM_LBUTTONDOWN, None, None);
        FindWindowW(w!("homectl-screen-assist"), None).unwrap()
    };
    let result = Home::finish(child)["result"].clone();
    assert_eq!(result["stopped"]["code"], "stopped_by_user");
    thread::sleep(Duration::from_secs(4));
    let code = || Home::finish(home.start("wait", json!({})))["code"].clone();
    assert_eq!(code(), "stopped_by_user");
    // SAFETY: без указателей.
    unsafe { SendMessageW(strip, WM_CLOSE, None, None) };
    thread::sleep(Duration::from_millis(300));
    assert_eq!(code(), "bad_args");
    fs::remove_dir_all(&home.0).unwrap();
}

/// Движение мыши без нашей метки, как от хозяина, внутри своего окна.
fn nudge(window: &Window) {
    let mut p = POINT::default();
    // SAFETY: указатели на локальные переменные, размер структуры верен.
    unsafe {
        let _ = windows::Win32::UI::WindowsAndMessaging::GetCursorPos(&mut p);
        assert_eq!(WindowFromPoint(p), window.top);
        let mi = MOUSEINPUT {
            dx: 1,
            dwFlags: MOUSEEVENTF_MOVE,
            ..Default::default()
        };
        let one = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 { mi },
        };
        SendInput(&[one], size_of::<INPUT>() as i32);
    }
}

/// Хозяин за клавиатурой: отдельный процесс, потому что свой ввод модуль узнаёт по времени.
struct Stranger {
    child: Child,
    out: BufReader<std::process::ChildStdout>,
}

impl Stranger {
    fn start() -> Self {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact", "--nocapture", "stranger"])
            .env("HOMECTL_TEST_STRANGER", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let out = BufReader::new(child.stdout.take().unwrap());
        let mut stranger = Self { child, out };
        stranger.wait();
        stranger
    }

    fn press_after(&mut self, ms: u64) {
        let stdin = self.child.stdin.as_mut().unwrap();
        writeln!(stdin, "{ms}").unwrap();
    }

    fn wait(&mut self) {
        let mut line = String::new();
        while !line.ends_with("готов\n") {
            line.clear();
            assert!(
                self.out.read_line(&mut line).unwrap() > 0,
                "второй процесс упал"
            );
        }
    }
}

impl Drop for Stranger {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        let _ = self.child.wait();
    }
}

/// Не тест, а второй процесс для `steps_reach_the_window`: сам по себе ничего не делает.
#[test]
#[ignore = "запускается из steps_reach_the_window"]
fn stranger() {
    if std::env::var_os("HOMECTL_TEST_STRANGER").is_none() {
        return;
    }
    println!("\nготов");
    for line in std::io::stdin().lines() {
        thread::sleep(Duration::from_millis(line.unwrap().parse().unwrap()));
        // Два нажатия F13: такой клавиши на обычной клавиатуре нет, и окну она безразлична.
        for flags in [KEYBD_EVENT_FLAGS(0), KEYEVENTF_KEYUP].repeat(2) {
            let mut buf = [0u16; 128];
            // SAFETY: буфер и размер структуры верны.
            unsafe {
                let n = GetWindowTextW(GetForegroundWindow(), &mut buf);
                assert_eq!(String::from_utf16_lossy(&buf[..n as usize]), TITLE);
                let ki = KEYBDINPUT {
                    wVk: VIRTUAL_KEY(0x7c),
                    dwFlags: flags,
                    ..Default::default()
                };
                let one = INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 { ki },
                };
                SendInput(&[one], size_of::<INPUT>() as i32);
            }
            thread::sleep(Duration::from_millis(70));
        }
        println!("готов");
    }
}
