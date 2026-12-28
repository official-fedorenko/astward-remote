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
    dir.install("exec", &built("exec"), &["run", "spawn"]);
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
