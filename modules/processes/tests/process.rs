//! Модуль настоящим процессом. Завершается только процесс, созданный самим тестом:
//! это ещё один экземпляр модуля, который ждёт свою первую строку.

#[path = "../../../tools/test_program.rs"]
mod test_program;

use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};
use std::{
    io::{Read, Write},
    process::{Child, Command, Stdio},
};
use test_program::program;

struct Owned(Child);

impl Drop for Owned {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn spawn() -> Owned {
    let child = Command::new(program("processes"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    Owned(child)
}

/// Последняя строка модуля. Большой результат из потока 3 подставляется, как это делает сервер.
fn call(action: &str, args: Value) -> Value {
    let mut m = spawn();
    let start =
        json!({"t": "start", "api": 1, "id": 1, "action": action, "args": args, "run_as": "user"});
    let stdin = m.0.stdin.as_mut().unwrap();
    stdin.write_all(format!("{start}\n").as_bytes()).unwrap();
    let mut text = String::new();
    let mut stdout = m.0.stdout.take().unwrap();
    stdout.read_to_string(&mut text).unwrap();
    let mut stream = Vec::new();
    for line in text.lines() {
        assert!(line.len() <= 64 * 1024);
        let mut v: Value = serde_json::from_str(line).unwrap();
        match v["t"].as_str().unwrap() {
            "data" => stream.extend(STANDARD.decode(v["b64"].as_str().unwrap()).unwrap()),
            "eof" => {}
            _ => {
                if !stream.is_empty() {
                    assert!(v["result"].is_null());
                    v["result"] = serde_json::from_slice(&stream).unwrap();
                }
                return v;
            }
        }
    }
    panic!("нет итога: {text}");
}

#[test]
fn list_and_kill_own_child() {
    let mut victim = spawn();
    let pid = victim.0.id();
    let v = call("list", json!({}));
    let all = v["result"]["processes"].as_array().unwrap();
    assert_eq!(v["result"]["count"], all.len());
    let p = all.iter().find(|p| p["pid"] == pid).unwrap();
    assert_eq!(p["ppid"], std::process::id());
    assert!(p["name"].as_str().unwrap().starts_with("processes"));
    assert!(p["memory"].as_u64().unwrap() > 0);
    let started = p["started"].as_u64().unwrap();

    // Другое время запуска: pid достался бы чужому процессу.
    let v = call("kill", json!({"pid": pid, "started": started - 100}));
    assert_eq!(v["code"], "bad_args");
    assert!(victim.0.try_wait().unwrap().is_none());

    // Без времени запуска pid ничего не доказывает.
    let v = call("kill", json!({"pid": pid}));
    assert_eq!(v["code"], "bad_args");
    assert!(victim.0.try_wait().unwrap().is_none());

    let v = call("kill", json!({"pid": pid, "started": started}));
    assert_eq!(v["result"], json!({"pid": pid, "exited": true}), "{v}");
    assert!(!victim.0.wait().unwrap().success());
}

#[test]
fn refuses_parent_and_bad_args() {
    // Родитель модуля в этом тесте: сам тест, у агента это был бы агент.
    for args in [
        json!({"pid": std::process::id(), "started": 1}),
        json!({"pid": 0, "started": 1}),
        json!({"pid": -1, "started": 1}),
        json!({}),
        json!({"pid": 1, "started": 1, "force": true}),
    ] {
        assert_eq!(call("kill", args.clone())["code"], "bad_args", "{args}");
    }
    assert_eq!(call("nope", json!({}))["code"], "unknown_action");
}
