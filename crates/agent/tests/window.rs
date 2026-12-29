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
    path::PathBuf,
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
        let mut c = Command::new(file);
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
        // SAFETY: без указателей.
        unsafe { PostMessageW(GetDlgItem(self.hwnd, id), BM_CLICK, 0, 0) };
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
    fn end(mut self) -> bool {
        let mut code = None;
        until("конец", || {
            code = self.child.try_wait().unwrap();
            code.is_some()
        });
        code.unwrap().success()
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
