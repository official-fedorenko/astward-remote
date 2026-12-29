//! Окно установщика Windows: настоящий запуск под именем `homectl-test-window-<pid>` для текущего
//! пользователя. Ставит автозапуск, поэтому только с `--ignored`. С `HOMECTL_SHOTS=каталог`
//! сохраняет снимки окна при 100% и 150%.
#![cfg(windows)]

mod common;

use common::*;
use homectl_agent::{place::Place, service, sysinfo::privileged};
use homectl_proto::{
    msg::{Pair, Welcome},
    setup::{encode, Setup},
    Control,
};
use serde_json::json;
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{HWND, LPARAM},
    System::Console::{AttachConsole, FreeConsole},
    UI::WindowsAndMessaging::*,
};

/// Элементы окна, как в `window.rs`.
const HEADING: i32 = 1001;
const CODE: i32 = 1002;
const TEXT: i32 = 1003;
const FIRST: i32 = 101;
const SECOND: i32 = 102;

struct App {
    child: Child,
    hwnd: HWND,
}

unsafe extern "system" fn find(h: HWND, l: LPARAM) -> i32 {
    let want = &mut *(l as *mut (u32, HWND));
    let mut pid = 0;
    GetWindowThreadProcessId(h, &mut pid);
    if pid == want.0 && IsWindowVisible(h) != 0 {
        want.1 = h;
        return 0;
    }
    1
}

impl App {
    fn start(file: &PathBuf, args: &[&str]) -> Self {
        Self::start_in(file, args, None)
    }

    /// `fake`: каталог, через который тест отвечает вместо Windows.
    fn start_in(file: &PathBuf, args: &[&str], fake: Option<&Path>) -> Self {
        let mut c = Command::new(file);
        c.envs(fake.map(|dir| ("HOMECTL_TEST_SETUP", dir)));
        // Пустое устройство не перенаправленный ввод: откроется окно.
        c.args(args).stdin(Stdio::null());
        let child = c.stdout(Stdio::null()).stderr(Stdio::null()).spawn();
        let child = child.unwrap();
        let mut want: (u32, HWND) = (child.id(), std::ptr::null_mut());
        until("окно", || {
            // SAFETY: указатель живёт до конца перебора.
            unsafe { EnumWindows(Some(find), &raw mut want as LPARAM) };
            !want.1.is_null()
        });
        Self {
            child,
            hwnd: want.1,
        }
    }

    fn is_visible(&self) -> bool {
        // SAFETY: без указателей.
        unsafe { IsWindowVisible(self.hwnd) != 0 }
    }

    fn text(&self, id: i32) -> String {
        let mut buf = [0u16; 2048];
        // SAFETY: длина буфера передана.
        let n = unsafe {
            let h = GetDlgItem(self.hwnd, id);
            if GetWindowLongPtrW(h, GWL_STYLE) as u32 & WS_VISIBLE == 0 {
                return String::new();
            }
            SendMessageW(h, WM_GETTEXT, buf.len(), buf.as_mut_ptr() as isize)
        };
        String::from_utf16_lossy(&buf[..n as usize])
    }

    fn wait(&self, id: i32, text: &str) {
        until(text, || self.text(id).contains(text));
    }

    fn press(&self, id: i32) {
        // Не `BM_CLICK`: в неактивном окне он может не сработать.
        // SAFETY: без указателей.
        unsafe {
            let button = GetDlgItem(self.hwnd, id);
            PostMessageW(self.hwnd, WM_COMMAND, id as usize, button as isize)
        };
    }

    fn command(&self, message: u32, w: usize) {
        // SAFETY: без указателей.
        unsafe { PostMessageW(self.hwnd, message, w, 0) };
    }

    fn default(&self) -> i32 {
        // SAFETY: без указателей.
        unsafe { SendMessageW(self.hwnd, DM_GETDEFID, 0, 0) as i32 & 0xffff }
    }

    fn shot(&self, name: &str) {
        let Ok(dir) = std::env::var("HOMECTL_SHOTS") else {
            return;
        };
        for (dpi, tag) in [(144, "150"), (96, "100")] {
            // Тем же путём окно меняется при переносе на экран с другим масштабом.
            self.command(WM_APP, dpi);
            thread::sleep(Duration::from_millis(400));
            let script = format!(
                "Add-Type -ReferencedAssemblies System.Drawing -TypeDefinition 'using System;using System.Drawing;using System.Runtime.InteropServices;\
                 public class S{{[DllImport(\"user32.dll\")]static extern bool PrintWindow(IntPtr h,IntPtr d,uint f);\
                 [DllImport(\"user32.dll\")]static extern bool GetWindowRect(IntPtr h,out R r);struct R{{public int a,b,c,d;}}\
                 public static void Go(long h,string p){{R r;GetWindowRect((IntPtr)h,out r);using(var b=new Bitmap(r.c-r.a,r.d-r.b)){{\
                 using(var g=Graphics.FromImage(b)){{var d=g.GetHdc();PrintWindow((IntPtr)h,d,2);g.ReleaseHdc(d);}}b.Save(p);}}}}}}';\
                 [S]::Go({}, '{dir}\\{name}-{tag}.png')",
                self.hwnd as isize
            );
            let ok = Command::new("powershell")
                .args(["-NoProfile", "-Command", &script])
                .status();
            assert!(ok.unwrap().success());
        }
    }

    /// Программа закончила, с каким итогом.
    fn end(self) -> bool {
        self.code() == 0
    }

    fn code(mut self) -> i32 {
        let mut code = None;
        until("конец", || {
            code = self.child.try_wait().unwrap();
            code.is_some()
        });
        code.unwrap().code().unwrap()
    }

    fn has_console(&self) -> bool {
        // SAFETY: без указателей. Своя консоль тесту после этого не нужна.
        unsafe {
            FreeConsole();
            let has = AttachConsole(self.child.id()) != 0;
            FreeConsole();
            has
        }
    }
}

impl Drop for App {
    fn drop(&mut self) {
        let _ = self.child.kill();
    }
}

fn until(what: &str, mut f: impl FnMut() -> bool) {
    let until = Instant::now() + Duration::from_secs(20);
    while !f() {
        assert!(Instant::now() < until, "не дождались: {what}");
        thread::sleep(Duration::from_millis(20));
    }
}

/// Видимое окно с таким заголовком внутри.
fn window_with(heading: &str) -> HWND {
    struct Want(Vec<u16>, HWND);
    unsafe extern "system" fn check(h: HWND, l: LPARAM) -> i32 {
        let want = &mut *(l as *mut Want);
        let mut buf = [0u16; 256];
        // Чужие окна не спрашиваются: у них нет такого элемента.
        let label = GetDlgItem(h, HEADING);
        if IsWindowVisible(h) == 0 || label.is_null() {
            return 1;
        }
        let mut n = 0;
        SendMessageTimeoutW(
            label,
            WM_GETTEXT,
            buf.len(),
            buf.as_mut_ptr() as isize,
            SMTO_ABORTIFHUNG,
            1000,
            &mut n,
        );
        if buf[..n] == want.0[..] {
            want.1 = h;
            return 0;
        }
        1
    }
    let mut want = Want(heading.encode_utf16().collect(), std::ptr::null_mut());
    // SAFETY: указатель живёт до конца перебора.
    unsafe { EnumWindows(Some(check), &raw mut want as LPARAM) };
    want.1
}

struct Clean(Place);

impl Drop for Clean {
    fn drop(&mut self) {
        if self.0.file().exists() {
            let mut c = Command::new(built("homectl-agent"));
            c.args(["-uninstall", "--service-name", &self.0.name]);
            let _ = c.output();
        }
    }
}

#[test]
#[ignore = "ставит настоящий автозапуск и открывает окна"]
fn installer_window() {
    assert!(!privileged(), "только без прав администратора");
    let name = format!("homectl-test-window-{}", std::process::id());
    let place = Place::new(false, Some(&name), None, None).unwrap();
    let clean = Clean(place.clone());
    let (server, dir) = (Server::new(), TempDir::new());
    let file = dir.0.join("astward-remote-setup.exe");
    let write = |setup: serde_json::Value| {
        let setup: Setup = serde_json::from_value(setup).unwrap();
        until("файл свободен", || {
            fs::copy(built("homectl-agent"), &file).is_ok()
        });
        let mut f = fs::OpenOptions::new().append(true).open(&file).unwrap();
        f.write_all(&encode(&setup).unwrap()).unwrap();
    };
    let args = ["--no-elevate", "--service-name", &name];
    let pair = |p: &mut Peer, code: &str| {
        p.send(Control::Pair(Pair {
            code: code.into(),
            expires_in_s: 900,
        }));
    };
    let welcome = |p: &mut Peer| {
        p.send(Control::Welcome(Welcome {
            proto: 1,
            server_time: 0,
        }));
    };
    let by_code = json!({"e": [server.endpoint(0)]});

    // Без прав администратора окно, которое их просило, ничего не ставит.
    write(by_code.clone());
    let other = [&args[..], &["--from-user", "S-1-5-18"]].concat();
    let app = App::start(&file, &other);
    app.wait(HEADING, "Не получилось");
    assert!(app.text(TEXT).contains("Нужны права администратора"));
    app.shot("rights");
    app.press(SECOND);
    assert!(!app.end() && !place.program.exists());

    // Крестик во время ожидания кода это отмена.
    let app = App::start(&file, &args);
    assert!(!app.has_console());
    let (mut p, _) = server.accept();
    app.wait(HEADING, "Подключаюсь");
    app.shot("connecting");
    pair(&mut p, "4821");
    app.wait(CODE, "4821");
    app.shot("code");
    app.command(WM_CLOSE, 0);
    assert!(!app.end() && !place.program.exists() && file.exists());

    // Отказ, повтор, согласие.
    let app = App::start(&file, &args);
    let (mut p, _) = server.accept();
    pair(&mut p, "1111");
    app.wait(CODE, "1111");
    p.reject("pair_denied", 0);
    app.wait(TEXT, "отклонил");
    app.shot("denied");
    app.press(FIRST);
    let (mut p, _) = server.accept();
    pair(&mut p, "2222");
    app.wait(CODE, "2222");
    welcome(&mut p);
    let key = p.key;
    app.wait(HEADING, "Устанавливаю");
    // Посреди установки не закрывается.
    app.command(WM_CLOSE, 0);
    app.command(WM_COMMAND, IDCANCEL as usize);
    let (agent, hello) = server.welcome();
    assert_eq!((agent.key, hello.temporary), (key, false));
    app.wait(HEADING, "Готово, компьютер подключён");
    let since = Instant::now();
    assert!(app.end());
    assert!(since.elapsed() < Duration::from_secs(5));
    until("файл удалён", || !file.exists());
    assert!(service::exists(&place).unwrap());

    // Уже работает. Enter закрывает, ничего не меняя.
    write(by_code.clone());
    let app = App::start(&file, &args);
    app.wait(HEADING, "уже установлен и работает");
    app.shot("installed");
    assert_eq!(app.default(), SECOND);
    app.press(SECOND);
    assert!(app.end() && place.exe().exists() && file.exists());
    drop(agent);

    // Повреждённая программа ставится заново сама.
    service::stop(&place).unwrap();
    until("программа испорчена", || {
        fs::write(place.exe(), "junk").is_ok()
    });
    let server_now = || loop {
        let (p, hello) = server.accept();
        if hello.temporary {
            break p;
        }
    };
    let app = App::start(&file, &args);
    let mut p = server_now();
    assert_eq!(p.key, key);
    welcome(&mut p);
    let (_agent, _) = server.welcome();
    app.wait(HEADING, "Готово");
    app.shot("done");
    drop(app);
    assert!(file.exists() && fs::metadata(place.exe()).unwrap().len() > 1000);

    // Удаление с одним переспросом.
    let app = App::start(&file, &args);
    app.wait(HEADING, "уже установлен");
    app.press(FIRST);
    app.wait(HEADING, "Удалить программу");
    assert_eq!(app.default(), SECOND);
    app.shot("remove");
    app.press(FIRST);
    app.wait(HEADING, "Программа удалена");
    app.shot("removed");
    app.press(FIRST);
    assert!(app.end());
    until("следов нет", || !place.program.exists());

    // PowerShell ждёт программу без консоли, если её вывод идёт дальше.
    let power = |program: &std::path::Path, args: &str| {
        let script = format!(
            "[Console]::OutputEncoding = [Text.Encoding]::UTF8; \
             & '{}' {args} | Out-Host; \"code=$LASTEXITCODE\"",
            program.display()
        );
        let mut c = Command::new("powershell");
        let c = c.args(["-NoProfile", "-Command", &script]);
        let o = c.stdin(Stdio::null()).output().unwrap();
        String::from_utf8_lossy(&o.stdout).into_owned()
    };
    let connect = dir.0.join("connect.txt");
    fs::write(&connect, server.connect_string("tok")).unwrap();
    let (agent, text) = thread::scope(|s| {
        let args = format!(
            "-install --connect-file '{}' --service-name {name}",
            connect.display()
        );
        let t = s.spawn(move || power(&built("homectl-agent"), &args));
        let agent = loop {
            let (p, hello) = server.welcome();
            if hello.enroll_token.is_some() {
                break p;
            }
        };
        (agent, t.join().unwrap())
    });
    assert!(
        text.contains("на связи") && text.contains("code=0"),
        "{text}"
    );
    let text = power(&place.exe(), "-status");
    assert!(text.contains("online") && text.contains("code=0"), "{text}");
    let text = power(&place.exe(), "-uninstall");
    assert!(
        text.contains("удалено") && text.contains("code=0"),
        "{text}"
    );
    drop(agent);
    until("следов нет", || !place.program.exists());
    let text = power(
        &built("homectl-agent"),
        &format!("-uninstall --service-name {name}"),
    );
    assert!(text.contains("code=1"), "{text}");
    drop(clean);
}

/// Запрос прав заменён ответом теста, остальное настоящее: `ShellExecuteEx`, два процесса, окна.
#[test]
#[ignore = "ставит настоящий автозапуск и открывает окна"]
fn rights_window() {
    assert!(!privileged(), "только без прав администратора");
    let name = format!("homectl-test-rights-{}", std::process::id());
    let place = Place::new(false, Some(&name), None, None).unwrap();
    let _clean = Clean(place.clone());
    let (server, dir) = (Server::new(), TempDir::new());
    let file = dir.0.join("astward-remote-setup.exe");
    fs::copy(built("examples/testsetup"), &file).unwrap();
    let setup: Setup = serde_json::from_value(json!({"e": [server.endpoint(0)]})).unwrap();
    let mut f = fs::OpenOptions::new().append(true).open(&file).unwrap();
    f.write_all(&encode(&setup).unwrap()).unwrap();
    drop(f);
    let put = |name: &str, text: &str| fs::write(dir.0.join(name), text).unwrap();
    let start = || {
        let app = App::start_in(&file, &["--service-name", &name], Some(&dir.0));
        // Окно видно уже во время запроса, закрыть его нельзя.
        app.wait(HEADING, "Windows просит разрешение");
        assert!(app.text(TEXT).contains("Нажмите «Да»"));
        assert!(app.is_visible() && app.text(FIRST).is_empty() && app.text(SECOND).is_empty());
        app.command(WM_CLOSE, 0);
        app
    };
    // SAFETY: без указателей.
    let front = || unsafe { GetForegroundWindow() };
    // Второе окно видно, первое спрятано, фокус перешёл. Если за компьютером работают в другой
    // программе, Windows фокус не отдаёт и первому окну: тогда проверять нечего.
    let second = |app: &App, heading: &str| {
        let was_front = front() == app.hwnd;
        let mut hwnd = std::ptr::null_mut();
        until("второе окно", || {
            hwnd = window_with(heading);
            !hwnd.is_null() && hwnd != app.hwnd
        });
        until("первое спрятано", || !app.is_visible());
        if was_front {
            until("фокус", || front() == hwnd);
        }
        eprintln!(
            "{heading}: фокус был у первого окна: {was_front}, теперь у второго: {}",
            front() == hwnd
        );
        hwnd
    };
    // SAFETY: без указателей.
    let close = |hwnd: HWND| unsafe {
        PostMessageW(hwnd, WM_CLOSE, 0, 0);
    };

    // Отказ, повтор, согласие.
    let app = start();
    app.shot("asking");
    put("answer", "no");
    app.wait(HEADING, "Не получилось");
    app.wait(TEXT, "Нужны права администратора, ничего не установлено.");
    app.press(FIRST);
    app.wait(HEADING, "Windows просит разрешение");
    assert!(app.text(FIRST).is_empty());
    put("answer", "yes");
    app.wait(HEADING, "Продолжение в новом окне");
    thread::sleep(Duration::from_millis(700));
    assert!(app.is_visible());
    put("child", "ok");
    let hwnd = second(&app, "Второе окно");
    thread::sleep(Duration::from_millis(300));
    assert!(!app.is_visible());
    close(hwnd);
    assert_eq!(app.code(), 0);

    // Отказ и «Закрыть».
    let app = start();
    put("answer", "no");
    app.wait(HEADING, "Не получилось");
    app.press(SECOND);
    assert_eq!(app.code(), 3);

    // Второе окно само сказало об ошибке: первое не повторяет.
    let app = start();
    put("answer", "yes");
    put("child", "real");
    let hwnd = second(&app, "Не получилось");
    close(hwnd);
    assert_eq!(app.code(), 3);

    // То же из скрипта: ввод перенаправлен, окно есть только у второго процесса.
    for (child, heading, code) in [("real", "Не получилось", 3), ("ok", "Второе окно", 0)]
    {
        put("answer", "yes");
        put("child", child);
        let mut c = Command::new(&file);
        c.args(["--service-name", &name]).stdin(Stdio::piped());
        c.env("HOMECTL_TEST_SETUP", &dir.0).stdout(Stdio::null());
        let mut script = c.spawn().unwrap();
        until("окно второго процесса", || {
            !window_with(heading).is_null()
        });
        close(window_with(heading));
        assert_eq!(script.wait().unwrap().code(), Some(code));
    }

    // Второе упало, не успев открыть окно, и упало посреди работы.
    for child in ["dead", "killed"] {
        let app = start();
        put("answer", "yes");
        put("child", child);
        if child == "killed" {
            second(&app, "Не получилось");
            put("kill", "x");
        }
        app.wait(TEXT, "неожиданно закрылось");
        until("первое снова видно", || app.is_visible());
        if child == "killed" {
            app.shot("crashed");
        }
        app.press(FIRST);
        app.wait(HEADING, "Windows просит разрешение");
        put("answer", "no");
        app.wait(TEXT, "Нужны права администратора");
        app.press(SECOND);
        assert_eq!(app.code(), 3);
    }

    // Своё окно пропало: остаётся сообщение Windows.
    let app = start();
    put("answer", "panic");
    let mut found: (u32, HWND) = (app.child.id(), std::ptr::null_mut());
    until("сообщение", || {
        // SAFETY: указатель живёт до конца перебора.
        unsafe { EnumWindows(Some(find), &raw mut found as LPARAM) };
        !found.1.is_null() && found.1 != app.hwnd
    });
    close(found.1);
    assert_eq!(app.code(), 3);
    assert!(!place.program.exists());

    // Повреждённая установка пользователя без ключа чинится без прав.
    let plain = ["--no-elevate", "--service-name", &name];
    let install = |args: &[&str], fake| {
        let app = App::start_in(&file, args, fake);
        let mut p = loop {
            let (p, hello) = server.accept();
            if hello.temporary {
                break p;
            }
        };
        assert!(!app.text(HEADING).contains("разрешение"));
        p.send(Control::Welcome(Welcome {
            proto: 1,
            server_time: 0,
        }));
        let (agent, _) = server.welcome();
        app.wait(HEADING, "Готово");
        app.press(FIRST);
        assert_eq!(app.code(), 0);
        (agent, p.key)
    };
    let copy = dir.0.join("copy.exe");
    fs::copy(&file, &copy).unwrap();
    let (agent, old) = install(&plain, None);
    until("файл удалён", || !file.exists());
    fs::rename(&copy, &file).unwrap();
    service::stop(&place).unwrap();
    // Раньше нельзя: агент начал бы подключаться заново.
    drop(agent);
    until("программа испорчена", || {
        fs::write(place.exe(), "junk").is_ok()
    });
    let key = fs::read_dir(&place.data).unwrap().flatten();
    let key = key
        .map(|e| e.path())
        .find(|p| p.file_name().unwrap() == "agent.key");
    fs::write(key.expect("файл ключа"), "junk").unwrap();
    let (_agent, new) = install(&plain[1..], Some(&dir.0));
    assert_ne!(new, old);
}
