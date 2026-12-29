//! Действия нейросети настоящим процессом. Всё здесь кончается отказом раньше, чем модуль
//! покажет значок, снимет экран или что-нибудь нажмёт.

#[path = "../../../tools/test_program.rs"]
mod test_program;

use homectl_module_sdk::{json, Value};
use std::{
    fs,
    io::Write,
    path::PathBuf,
    process::{Command, Stdio},
};
use test_program::program;

#[cfg(windows)]
const VIEW: &str = "1:77:0,0,1000,500:0,0,1000,500:1000,500";

/// Свой `LOCALAPPDATA`: остановка на этом компьютере тестам не мешает, и они её не трогают.
struct Home(PathBuf);

impl Home {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("homectl-{name}-{}", std::process::id()));
        fs::create_dir_all(dir.join("homectl")).unwrap();
        Self(dir)
    }

    /// Последняя строка и весь вывод вместе с stderr.
    fn call(&self, action: &str, args: Value) -> (Value, String) {
        let mut child = Command::new(program("screen"))
            .env("LOCALAPPDATA", &self.0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let start = json!({"t": "start", "api": 1, "id": 1, "action": action, "args": args});
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(format!("{start}\n").as_bytes()).unwrap();
        // stdin открыт до конца: его закрытие было бы отменой.
        let out = child.wait_with_output().unwrap();
        let text = String::from_utf8(out.stdout).unwrap();
        let last = serde_json::from_str(text.lines().last().unwrap()).unwrap();
        (last, text + &String::from_utf8_lossy(&out.stderr))
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(not(windows))]
#[test]
fn unsupported() {
    let home = Home::new("assist");
    for action in ["info", "look", "act", "wait"] {
        assert_eq!(home.call(action, json!({})).0["code"], "unsupported");
    }
}

#[cfg(windows)]
#[test]
fn info() {
    let (last, _) = Home::new("info").call("info", json!({}));
    let result = &last["result"];
    let states = ["normal", "locked", "secure_desktop"];
    assert!(
        states.contains(&result["state"].as_str().unwrap()),
        "{last}"
    );
    assert_eq!(result.as_object().unwrap().len(), 2);
    for d in result["displays"].as_array().unwrap() {
        assert!(d["width"].as_u64() > Some(0) && d["scale"].as_u64() >= Some(100));
    }
}

/// В ошибках и stderr нет ни текста, ни шагов, ни искомого заголовка окна.
#[cfg(windows)]
#[test]
fn nothing_secret_in_errors() {
    let home = Home::new("secret");
    let mark = "МЕТКА-Pa55";
    let text = json!({"do": "text", "text": mark});
    let expect = json!({"do": "expect", "window": mark});
    let steps = |all: Value| all.to_string();
    let act = |steps: String| json!({"steps": steps, "view": VIEW});
    for (action, args, code) in [
        (
            "act",
            act(steps(json!([text, expect, {"do": mark}]))),
            "bad_args",
        ),
        (
            "act",
            act(steps(json!([text, {"do": "text", "text": mark, mark: 1}]))),
            "bad_args",
        ),
        (
            "act",
            act(steps(json!([text, {"do": "key", "keys": mark}]))),
            "bad_args",
        ),
        (
            "act",
            act(steps(json!([text, {"do": "move", "x": 1000, "y": 0}]))),
            "bad_args",
        ),
        ("act", act(format!("[{text}")), "bad_args"),
        ("act", act(mark.into()), "bad_args"),
        ("act", json!({"steps": [mark]}), "bad_args"),
        (
            "act",
            json!({"steps": steps(json!([text])), "settle_ms": mark}),
            "bad_args",
        ),
        (
            "act",
            json!({"steps": steps(json!([text])), "view": mark}),
            "bad_args",
        ),
        (
            "act",
            json!({"steps": steps(json!([text])), "look": mark}),
            "bad_args",
        ),
        // Разобрано всё, но монитора 77 нет: ничего не введено.
        ("act", act(steps(json!([expect, text]))), "view_changed"),
        ("look", json!({"view": VIEW, "area": mark}), "bad_args"),
        ("look", json!({"format": mark}), "bad_args"),
        ("wait", json!({"until": mark}), "bad_args"),
    ] {
        let (last, all) = home.call(action, args);
        assert_eq!(
            (&last["t"], &last["code"]),
            (&json!("fail"), &json!(code)),
            "{last}"
        );
        assert!(!all.contains("МЕТКА") && !all.contains("Pa55"), "{all}");
    }
}

#[cfg(windows)]
#[test]
fn refusals() {
    let home = Home::new("refusals");
    for (action, args) in [
        ("act", json!({})),
        ("act", json!({"steps": "[]"})),
        ("act", json!({"steps": r#"[{"do":"move","x":1,"y":1}]"#})),
        (
            "act",
            json!({"steps": r#"[{"do":"wait","ms":1}]"#, "settle_ms": 5001}),
        ),
        ("look", json!({"max_side": 199})),
        ("look", json!({"max_side": 4097})),
        ("look", json!({"display": 0})),
        ("look", json!({"area": "0,0,1,1"})),
        ("look", json!({"view": VIEW, "display": 1})),
        ("wait", json!({})),
        ("wait", json!({"until": "still", "limit_ms": 99})),
        ("wait", json!({"until": "still", "limit_ms": 50001})),
    ] {
        assert_eq!(
            home.call(action, args.clone()).0["code"],
            "bad_args",
            "{args}"
        );
    }
    assert_eq!(
        home.call("look", json!({"display": 99})).0["code"],
        "no_display"
    );
    let gone = json!({"until": "still", "view": VIEW});
    for (action, args) in [("wait", gone), ("look", json!({"view": VIEW}))] {
        assert_eq!(home.call(action, args).0["code"], "view_changed");
    }
}

#[cfg(windows)]
#[test]
fn stop_on_the_spot_lasts_ten_minutes() {
    use std::time::{Duration, SystemTime};
    let home = Home::new("stop");
    let path = home.0.join("homectl").join("screen-stop");
    fs::write(&path, "1").unwrap();
    let code = |action, args| home.call(action, args).0["code"].clone();
    let steps = json!({"steps": r#"[{"do":"wait","ms":0}]"#, "look": false});
    for (action, args) in [("look", json!({})), ("act", steps), ("wait", json!({}))] {
        assert_eq!(code(action, args), "stopped_by_user");
    }
    assert_eq!(home.call("info", json!({})).0["t"], "done");
    for (age, want) in [(590, "stopped_by_user"), (601, "bad_args")] {
        let time = SystemTime::now() - Duration::from_secs(age);
        let file = fs::File::options().write(true).open(&path).unwrap();
        file.set_modified(time).unwrap();
        drop(file);
        assert_eq!(code("wait", json!({})), want);
    }
}

/// Удачный снимок: на экране личное, поэтому смотрим только на размеры и заголовок файла.
#[cfg(windows)]
#[test]
#[ignore = "снимает экран и показывает значок"]
fn pictures() {
    use base64::{engine::general_purpose::STANDARD, Engine};
    let home = Home::new("pictures");
    let call = |action, args, magic: &[u8]| {
        let (last, all) = home.call(action, args);
        assert_eq!(last["t"], "done", "{}", last["code"]);
        let (mut size, mut data) = (Value::Null, Vec::new());
        for line in all.lines() {
            let v: Value = serde_json::from_str(line).expect("лишнее в выводе");
            match v["t"].as_str() {
                Some("event") => size = v["data"]["size"].clone(),
                Some("data") => data.extend(STANDARD.decode(v["b64"].as_str().unwrap()).unwrap()),
                _ => {}
            }
        }
        assert!(size == data.len() && data.starts_with(magic));
        last["result"].clone()
    };
    let (jpeg, png) = (&[0xff, 0xd8, 0xff][..], &b"\x89PNG"[..]);
    let whole = call("look", json!({}), jpeg);
    let sides = |v: &Value| (v["width"].as_u64().unwrap(), v["height"].as_u64().unwrap());
    let (w, h) = sides(&whole);
    assert!(w.max(h) <= 1568);
    let view = &whole["view"];
    let args = json!({"view": view, "area": "10,10,100,50", "format": "png"});
    let part = call("look", args, png);
    let (pw, ph) = sides(&part);
    assert!((100..=400).contains(&pw) && (50..=200).contains(&ph));
    let again = call("look", json!({"view": view, "max_side": 200}), jpeg);
    assert_eq!(sides(&again).0.max(sides(&again).1), 200);
    let wait = json!({"until": "still", "view": view, "limit_ms": 1000});
    assert!(call("wait", wait, jpeg)["met"].is_boolean());
    let act = json!({"steps": r#"[{"do":"wait","ms":0}]"#, "view": view, "settle_ms": 0});
    let act = call("act", act, jpeg);
    assert_eq!(
        (&act["done"], &act["total"], &act["stopped"]),
        (&json!(1), &json!(1), &Value::Null)
    );
    assert_eq!(&act["view"], view);
}

/// Сбой после выполненного шага не прячет, что он выполнен.
#[cfg(windows)]
#[test]
#[ignore = "показывает значок"]
fn failure_after_a_step_keeps_the_count() {
    use std::{thread, time::Duration};
    use windows::{
        core::w,
        Win32::{
            System::Threading::{CreateMutexW, WaitForSingleObject},
            UI::WindowsAndMessaging::{FindWindowW, SendMessageW, WM_CLOSE},
        },
    };
    // Первый запуск копирует программу на диск: ждать этого ниже нельзя.
    program("screen");
    // Значок закрывают, а новому мешает занятое имя: через 5 с действие заметит, что его нет.
    let spoil = thread::spawn(|| {
        thread::sleep(Duration::from_millis(1500));
        // SAFETY: строки постоянные, окно создано нашим же модулем.
        unsafe {
            let icon = FindWindowW(w!("homectl-screen-assist"), None).unwrap();
            SendMessageW(icon, WM_CLOSE, None, None);
            let name = CreateMutexW(None, false, w!("Local\\homectl-screen-badge")).unwrap();
            WaitForSingleObject(name, 2000);
        }
        thread::sleep(Duration::from_secs(11));
    });
    let steps = r#"[{"do":"wait","ms":1},{"do":"wait","ms":9000}]"#;
    let args = json!({"steps": steps, "look": false});
    let (last, _) = Home::new("count").call("act", args);
    let result = &last["result"];
    assert_eq!(
        (&result["done"], &result["total"]),
        (&json!(1), &json!(2)),
        "{}",
        last["code"]
    );
    assert_eq!(result["stopped"], json!({"step": 2, "code": "internal"}));
    spoil.join().unwrap();
}

/// Значок ассистента: один на несколько действий, возвращается по `TaskbarCreated`, меню
/// останавливает. Перезапуск Проводника подделан сообщением только своему окну.
#[cfg(windows)]
#[test]
#[ignore = "показывает значок и его меню"]
fn icon() {
    use std::{
        thread,
        time::{Duration, Instant},
    };
    use windows::{
        core::w,
        Win32::{
            Foundation::{LPARAM, WPARAM},
            UI::{
                Shell::*,
                WindowsAndMessaging::{
                    FindWindowW, PostMessageW, RegisterWindowMessageW, WM_APP, WM_CONTEXTMENU,
                    WM_KEYDOWN,
                },
            },
        },
    };
    let home = Home::new("icon");
    let act = |ms: u32| {
        let steps = json!([{"do": "wait", "ms": ms}]).to_string();
        let args = json!({"steps": steps, "look": false, "settle_ms": 0});
        home.call("act", args).0["result"]["stopped"].clone()
    };
    // SAFETY: строка постоянная.
    let find = || unsafe { FindWindowW(w!("homectl-screen-assist"), None) }.ok();
    let id = |window| NOTIFYICONIDENTIFIER {
        cbSize: size_of::<NOTIFYICONIDENTIFIER>() as u32,
        hWnd: window,
        uID: 1,
        ..Default::default()
    };
    // SAFETY: указатель на локальную переменную.
    let there = |window| unsafe { Shell_NotifyIconGetRect(&id(window)) }.is_ok();

    assert!(act(0).is_null());
    let window = find().expect("нет окна значка");
    assert!(there(window), "нет значка");
    let began = Instant::now();
    assert!(act(0).is_null());
    println!("действие со старым значком: {:?}", began.elapsed());
    assert_eq!(find(), Some(window), "значок мигнул");

    let data = NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: window,
        uID: 1,
        ..Default::default()
    };
    // SAFETY: окно и значок созданы нашим же модулем.
    unsafe {
        assert!(Shell_NotifyIconW(NIM_DELETE, &data).as_bool() && !there(window));
        let created = RegisterWindowMessageW(w!("TaskbarCreated"));
        PostMessageW(Some(window), created, WPARAM(0), LPARAM(0)).unwrap();
    }
    thread::sleep(Duration::from_millis(300));
    assert!(there(window), "значок не вернулся");

    // Последний пункт меню клавишами: они посланы самому окну, а не клавиатурой.
    let choose = thread::spawn(|| {
        thread::sleep(Duration::from_millis(700));
        const UP: usize = 0x26;
        const ENTER: usize = 0x0d;
        // SAFETY: строка постоянная, окно создано нашим же модулем.
        unsafe {
            let window = FindWindowW(w!("homectl-screen-assist"), None).unwrap();
            let post = |m, w, l| PostMessageW(Some(window), m, WPARAM(w), LPARAM(l)).unwrap();
            post(WM_APP + 2, 40 | 200 << 16, WM_CONTEXTMENU as isize);
            thread::sleep(Duration::from_millis(300));
            assert!(FindWindowW(w!("#32768"), None).is_ok(), "нет меню");
            post(WM_KEYDOWN, UP, 0);
            post(WM_KEYDOWN, ENTER, 0);
        }
    });
    let stopped = act(5000);
    choose.join().unwrap();
    assert_eq!(stopped, json!({"step": 1, "code": "stopped_by_user"}));
    assert!(home.0.join("homectl").join("screen-stop").is_file());
    assert_eq!(home.call("look", json!({})).0["code"], "stopped_by_user");
    assert!(find().is_none() && !there(window), "значок остался");

    // Без новых действий уходит сам.
    fs::remove_file(home.0.join("homectl").join("screen-stop")).unwrap();
    let began = Instant::now();
    assert!(act(0).is_null());
    println!("действие с новым значком: {:?}", began.elapsed());
    let window = find().unwrap();
    thread::sleep(Duration::from_secs(13));
    assert!(there(window), "ушёл раньше времени");
    thread::sleep(Duration::from_secs(4));
    assert!(find().is_none() && !there(window), "значок остался");
}
