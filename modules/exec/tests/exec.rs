//! Настоящий агент с настоящим `exec` против поддельного сервера.

#[path = "../../../crates/agent/tests/common/mod.rs"]
mod common;

use common::*;
use homectl_proto::msg::Status;
use serde_json::json;
use std::{
    path::Path,
    time::{Duration, Instant},
};

fn setup() -> (Server, TempDir, TestAgent, Peer) {
    let server = Server::new();
    let dir = TempDir::new();
    dir.config(json!({"endpoints": [server.endpoint(0)], "allow_unsigned_modules": true}));
    dir.install("exec", &built("exec"), &["run", "spawn", "shell"]);
    let agent = TestAgent::start(&dir);
    let (peer, _) = server.welcome();
    (server, dir, agent, peer)
}

fn run(p: &mut Peer, id: u64, args: serde_json::Value) -> Finished {
    p.task(id, "exec", "run", args, Some(60_000));
    p.finish(id)
}

/// Команда на указанное число секунд.
fn sleep_cmd(s: u32) -> String {
    if cfg!(windows) {
        format!("ping -n {} 127.0.0.1", s + 1)
    } else {
        format!("sleep {s}")
    }
}

#[test]
fn run_reports_output_and_code() {
    let (_s, dir, _a, mut p) = setup();
    let f = run(
        &mut p,
        1,
        json!({"cmd": "echo привет, €&& echo err>&2&& exit 3"}),
    );
    assert_eq!(f.text(1).trim_end(), "привет, €");
    assert_eq!(f.text(2).trim_end(), "err");
    assert_eq!((f.done().status, f.done().exit_code), (Status::Ok, Some(3)));
    let mut eofs = f.eofs.clone();
    eofs.sort();
    assert_eq!(eofs, [1, 2]);

    let (cmd, pwd) = if cfg!(windows) {
        ("echo %HC_TEST%\"a b\"", "cd")
    } else {
        ("echo $HC_TEST'\"a b\"'", "pwd -P")
    };
    let f = run(&mut p, 2, json!({"cmd": cmd, "env": {"HC_TEST": "знач"}}));
    assert_eq!(f.text(1).trim_end(), "знач\"a b\"");
    let cwd = std::fs::canonicalize(&dir.0).unwrap();
    let f = run(&mut p, 3, json!({"cmd": pwd, "cwd": dir.0}));
    let got = std::fs::canonicalize(f.text(1).trim_end()).unwrap();
    assert_eq!(got, cwd);
    assert_eq!(
        run(&mut p, 4, json!({"cmd": "x", "cwd": "/нет"})).error(),
        "bad_args"
    );
}

#[test]
fn output_arrives_before_the_command_ends() {
    let (_s, _d, _a, mut p) = setup();
    let cmd = format!("echo first&& {}", sleep_cmd(20));
    p.task(1, "exec", "run", json!({"cmd": cmd}), Some(60_000));
    let Msg::Data(1, 1, b) = p.recv() else {
        panic!()
    };
    assert_eq!(String::from_utf8(b).unwrap().trim_end(), "first");
    let t = Instant::now();
    p.cancel(1);
    assert_eq!(p.finish(1).done().status, Status::Cancelled);
    assert!(t.elapsed() < Duration::from_secs(4));
}

/// Запись байтов через `type`/`cat`: вывод не в UTF-8.
#[test]
fn legacy_encoding_and_big_output() {
    let (_s, dir, _a, mut p) = setup();
    let file = dir.0.join("out.bin");
    let show = |f: &Path| {
        let tool = if cfg!(windows) { "type" } else { "cat" };
        json!({"cmd": format!("{tool} \"{}\"", f.display())})
    };
    std::fs::write(&file, b"ok \x8f\xe0\xa8\xa2\xa5\xe2\n").unwrap();
    let f = run(&mut p, 1, show(&file));
    if cfg!(windows) {
        let text = f.text(1);
        assert!(
            text.starts_with("ok ") && !text.contains('\u{fffd}'),
            "{text}"
        );
        if oem_is_866() {
            assert_eq!(text.trim_end(), "ok Привет");
        }
    } else {
        assert_eq!(f.streams[&1], b"ok \x8f\xe0\xa8\xa2\xa5\xe2\n");
    }
    // Символы попадают на границы кусков и окна.
    let big = "яблоко €\n".repeat(40_000);
    std::fs::write(&file, &big).unwrap();
    let f = run(&mut p, 2, show(&file));
    let got = f.streams[&1].len();
    assert!(
        f.streams[&1] == big.as_bytes(),
        "{got} из {}, {:?}",
        big.len(),
        f.done()
    );
}

#[cfg(windows)]
fn oem_is_866() -> bool {
    #[link(name = "kernel32")]
    extern "system" {
        fn GetOEMCP() -> u32;
    }
    unsafe { GetOEMCP() == 866 }
}
#[cfg(not(windows))]
fn oem_is_866() -> bool {
    false
}

#[test]
fn timeout_kills_the_command() {
    let (_s, _d, _a, mut p) = setup();
    let t = Instant::now();
    p.task(1, "exec", "run", json!({"cmd": sleep_cmd(30)}), Some(300));
    assert_eq!(p.finish(1).done().status, Status::Timeout);
    assert!(t.elapsed() < Duration::from_secs(4));
}

#[test]
fn background_child_does_not_hang_run() {
    let (_s, _d, _a, mut p) = setup();
    let cmd = if cfg!(windows) {
        format!("start /b {}", sleep_cmd(30))
    } else {
        format!("{} & echo $!", sleep_cmd(30))
    };
    let t = Instant::now();
    let f = run(&mut p, 1, json!({"cmd": cmd}));
    assert_eq!(f.done().exit_code, Some(0));
    assert!(t.elapsed() < Duration::from_secs(6));
    if cfg!(unix) {
        assert_dies(f.text(1).trim().parse().unwrap());
    }
}

#[test]
fn spawned_process_outlives_task_and_connection() {
    let (s, dir, _a, mut p) = setup();
    let mark = dir.0.join("mark");
    // Пишет файл уже после обрыва связи и сам завершается.
    let cmd = format!("{}&& echo done> \"{}\"", sleep_cmd(2), mark.display());
    let args = json!({"cmd": cmd, "detached": true});
    p.task(1, "exec", "spawn", args, Some(60_000));
    let f = p.finish(1);
    assert_eq!(f.done().status, Status::Ok, "{f:?}");
    let pid = f.done().result["pid"].as_u64().unwrap() as u32;
    assert!(alive(pid) && !mark.exists());
    p.drop_connection();
    let _peer = s.welcome();
    let until = Instant::now() + Duration::from_secs(15);
    while !mark.exists() {
        assert!(Instant::now() < until, "процесс не дожил");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_dies(pid);
}

/// Терминал: копит вывод и ждёт в нём строку.
struct Screen<'a> {
    p: &'a mut Peer,
    text: String,
    /// Весь вывод, для поиска pid.
    seen: String,
}

impl Screen<'_> {
    /// Команды теста не должны попасть в историю оболочки того, кто его запустил:
    /// bash слушает HISTFILE, а PSReadLine ищет свой файл через USERPROFILE.
    fn open<'a>(p: &'a mut Peer, dir: &TempDir) -> Screen<'a> {
        let mut env = json!({"HC_TEST": "знач", "HISTFILE": "/dev/null"});
        if cfg!(windows) {
            std::fs::create_dir_all(dir.0.join("AppData/Roaming")).unwrap();
            env["USERPROFILE"] = json!(dir.0);
        }
        let args = json!({"cols": 90, "rows": 30, "env": env});
        p.task(1, "exec", "shell", args, None);
        Screen {
            p,
            text: String::new(),
            seen: String::new(),
        }
    }

    fn wait(&mut self, what: &str) {
        let mut tail = Vec::new();
        while !self.text.contains(what) {
            match self
                .p
                .try_recv()
                .unwrap_or_else(|| panic!("тишина, ждали {what:?}, было {:?}", self.text))
            {
                Msg::Data(1, 1, b) => {
                    self.p.credit(1, 1, b.len() as u64);
                    tail.extend(b);
                    // Символ мог попасть на границу кусков.
                    let good = match std::str::from_utf8(&tail) {
                        Ok(t) => t.len(),
                        Err(e) => e.valid_up_to(),
                    };
                    let rest = tail.split_off(good);
                    self.text.push_str(&String::from_utf8(tail).unwrap());
                    tail = rest;
                }
                m => panic!("{m:?}, ждали {what:?}, было {:?}", self.text),
            }
        }
        self.text.clear();
    }

    fn enter(&mut self, line: &str) {
        self.p.data(1, format!("{line}\r").as_bytes());
    }
}

/// Команда, чей вывод не совпадает с её же эхом на экране.
fn joined(a: &str, b: &str) -> String {
    if cfg!(windows) {
        format!("Write-Output ('{a}' + '{b}')")
    } else {
        format!("echo '{a}''{b}'")
    }
}

#[test]
fn shell_is_interactive() {
    let (_s, dir, _a, mut p) = setup();
    let mut t = Screen::open(&mut p, &dir);
    t.enter(&joined("при", "вет €"));
    t.wait("привет €");
    let (env, size) = if cfg!(windows) {
        (
            "('<' + $env:HC_TEST + '>')",
            "('w=' + [Console]::WindowWidth + ';')",
        )
    } else {
        (
            "echo \"<$HC_TEST>\"",
            "echo w=$(stty size | cut -d' ' -f2)';'",
        )
    };
    t.enter(env);
    t.wait("<знач>");
    t.enter(size);
    t.wait("w=90;");
    let data = json!({"cols": 71, "rows": 20});
    t.p.send(homectl_proto::Control::Event(homectl_proto::msg::Event {
        id: 1,
        name: "resize".into(),
        data,
    }));
    std::thread::sleep(Duration::from_millis(300));
    t.enter(size);
    t.wait("w=71;");
    t.enter("exit 5");
    let f = p.finish(1);
    assert_eq!((f.done().status, f.done().exit_code), (Status::Ok, Some(5)));
    assert_eq!(f.eofs, [1]);
}

/// Запрет Ctrl+C оболочка унаследовала бы от агента. Пропажа букв здесь не повторяется, проверяется обход.
#[cfg(windows)]
#[test]
fn capital_letters_and_ctrl_c_reach_the_shell() {
    #[link(name = "kernel32")]
    extern "system" {
        fn SetConsoleCtrlHandler(handler: *const core::ffi::c_void, add: i32) -> i32;
    }
    let (_s, dir, _a, mut p) = {
        // SAFETY: без указателя вызов только меняет признак процесса, агент его унаследует.
        unsafe { SetConsoleCtrlHandler(std::ptr::null(), 1) };
        setup()
    };
    let mut t = Screen::open(&mut p, &dir);
    let all = "АБВГДЕЁЖЗИЙКЛМНОПРСТУФХЦЧШЩЪЫЬЭЮЯ";
    // По одной, как печатает человек.
    for c in joined(all, "ąČęЇґ!").chars() {
        t.p.data(1, c.to_string().as_bytes());
        std::thread::sleep(Duration::from_millis(15));
    }
    t.enter("");
    t.wait(&format!("{all}ąČęЇґ!"));
    t.enter("('на' + 'чали'); ping -n 40 127.0.0.1");
    t.wait("начали");
    std::thread::sleep(Duration::from_millis(1500));
    let began = Instant::now();
    t.p.data(1, b"\x03");
    // Набранное вместе с Ctrl+C Windows выбрасывает.
    t.wait("PS ");
    t.enter(&joined("пре", "рвано"));
    t.wait("прервано");
    assert!(began.elapsed() < Duration::from_secs(10));
}

/// При русской раскладке PSReadLine 2.0.0 печатал букву «с». Проверяет это только компьютер, где
/// русская раскладка у новых программ первая.
#[test]
fn ctrl_c_drops_the_typed_line() {
    let (_s, dir, _a, mut p) = setup();
    let mut t = Screen::open(&mut p, &dir);
    t.enter(&joined("гот", "ово"));
    t.wait("готово");
    t.p.data(1, b"#typed");
    t.wait("#typed");
    t.p.data(1, b"\x03");
    // Новое приглашение; сразу после Ctrl+C Windows может выбросить набранное.
    std::thread::sleep(Duration::from_millis(700));
    t.enter(&joined("пре", "рвано"));
    t.wait("прервано");
}

/// Запускает в терминале долгую фоновую программу и узнаёт её pid.
fn background(t: &mut Screen) -> u32 {
    let cmd = if cfg!(windows) {
        "$p = Start-Process ping -ArgumentList '-n 60 127.0.0.1' -NoNewWindow -PassThru; \
         ('pid' + '=' + $p.Id + ';')"
    } else {
        "nohup sleep 60 >/dev/null 2>&1 & echo 'pid'\"=$!;\""
    };
    t.enter(cmd);
    loop {
        let Msg::Data(1, 1, b) = t.p.recv() else {
            panic!()
        };
        t.p.credit(1, 1, b.len() as u64);
        t.seen.push_str(&String::from_utf8_lossy(&b));
        let Some((_, rest)) = t.seen.split_once("pid=") else {
            continue;
        };
        if let Some((pid, _)) = rest.split_once(';') {
            if let Ok(pid) = pid.parse() {
                return pid;
            }
        }
    }
}

#[test]
fn closing_the_terminal_ends_the_whole_session() {
    let (s, dir, _a, mut p) = setup();
    let pid = background(&mut Screen::open(&mut p, &dir));
    assert!(alive(pid));
    p.cancel(1);
    assert_eq!(p.finish(1).done().status, Status::Cancelled);
    assert_dies(pid);

    let pid = background(&mut Screen::open(&mut p, &dir));
    p.drop_connection();
    assert_dies(pid);

    let (mut p, _) = s.welcome();
    let mut t = Screen::open(&mut p, &dir);
    let pid = background(&mut t);
    t.enter("exit");
    assert_eq!(p.finish(1).done().status, Status::Ok);
    assert_dies(pid);
    for bad in [json!({}), json!({"cols": 0, "rows": 5})] {
        p.task(2, "exec", "shell", bad, None);
        assert_eq!(p.finish(2).error(), "bad_args");
    }
}

/// Служба держит SIGINT и SIGTERM закрытыми, но её программам это передаваться не должно.
#[cfg(unix)]
#[test]
fn ctrl_c_and_kill_work_under_the_service() {
    let _mask = homectl_agent::service::Signals::block();
    let (_s, dir, _a, mut p) = setup();
    let mut t = Screen::open(&mut p, &dir);
    t.enter(&joined("гот", "ов"));
    t.wait("готов");
    t.enter("grep SigBlk /proc/self/status | tr -d '[:space:]'");
    t.wait("SigBlk:0000000000000000");
    let start = Instant::now();
    t.enter("sleep 15");
    std::thread::sleep(Duration::from_millis(500));
    t.p.data(1, b"\x03");
    t.enter(&joined("пре", "рвано"));
    t.wait("прервано");
    assert!(start.elapsed() < Duration::from_secs(10));
    t.enter("exit");
    p.finish(1);

    let args = json!({"cmd": "exec sleep 30", "detached": true});
    p.task(2, "exec", "spawn", args, Some(60_000));
    let pid = p.finish(2).done().result["pid"].as_u64().unwrap() as u32;
    std::thread::sleep(Duration::from_millis(300));
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
    assert!(status.contains("SigBlk:\t0000000000000000"), "{status}");
    let kill = std::process::Command::new("kill")
        .arg(pid.to_string())
        .status();
    assert!(kill.unwrap().success());
    assert_dies(pid);
}

/// Модуль завис: терминал вне его группы процессов, и убрать его должен агент.
#[cfg(unix)]
#[test]
fn agent_kills_the_terminal_of_a_hung_module() {
    let (_s, dir, _a, mut p) = setup();
    let mut t = Screen::open(&mut p, &dir);
    let pid = background(&mut t);
    t.enter(&format!("kill -STOP $PPID; {}", joined("сто", "ит")));
    std::thread::sleep(Duration::from_millis(500));
    p.cancel(1);
    assert_eq!(p.finish(1).done().status, Status::Cancelled);
    assert_dies(pid);
}

/// Модуль убит, а не остановлен: оболочку к этому времени усыновил init.
#[cfg(unix)]
#[test]
fn terminal_of_a_killed_module_is_closed() {
    let (_s, dir, _a, mut p) = setup();
    for _ in 0..10 {
        let mut t = Screen::open(&mut p, &dir);
        let pid = background(&mut t);
        t.enter("kill -9 $PPID");
        assert_eq!(p.finish(1).error(), "module_crashed");
        assert_dies(pid);
    }
}
