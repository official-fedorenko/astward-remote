//! Модуль настоящим процессом. На экране личное, поэтому снимок остаётся в памяти теста,
//! а проверяются только размеры и заголовок файла.

#[path = "../../../tools/test_program.rs"]
mod test_program;

use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};
use std::{
    io::{Read, Write},
    process::{Command, Stdio},
};
use test_program::program;

/// Событие `artifact`, байты потока 3 и последняя строка.
fn call(action: &str, args: Value, clean: bool) -> (Value, Vec<u8>, Value) {
    let mut command = Command::new(program("screenshot"));
    if clean {
        for name in ["DISPLAY", "WAYLAND_DISPLAY", "XDG_SESSION_TYPE"] {
            command.env_remove(name);
        }
    }
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let start =
        json!({"t": "start", "api": 1, "id": 1, "action": action, "args": args, "run_as": "user"});
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(format!("{start}\n").as_bytes()).unwrap();
    let mut text = String::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut text)
        .unwrap();
    child.wait().unwrap();
    let (mut event, mut data) = (Value::Null, Vec::new());
    for line in text.lines() {
        let v: Value = serde_json::from_str(line).unwrap();
        match v["t"].as_str().unwrap() {
            "event" => event = v["data"].clone(),
            "data" => data.extend(STANDARD.decode(v["b64"].as_str().unwrap()).unwrap()),
            "eof" => {}
            _ => return (event, data, v),
        }
    }
    panic!("нет итога");
}

/// Экрана может не быть или он заблокирован: тогда годится только понятный отказ.
fn no_screen(last: &Value) -> bool {
    if last["t"] == "done" {
        return false;
    }
    let code = last["code"].as_str().unwrap();
    assert!(
        [
            "no_display",
            "screen_locked",
            "black_screen",
            "no_user_session"
        ]
        .contains(&code),
        "{last}"
    );
    eprintln!("экран недоступен ({code}), размеры не проверены");
    true
}

#[test]
fn capture_matches_display() {
    let (_, _, list) = call("list", json!({}), false);
    if no_screen(&list) {
        return;
    }
    let displays = list["result"]["displays"].as_array().unwrap();
    let (n, d) = (1..)
        .zip(displays)
        .find(|(_, d)| d["primary"] == true)
        .unwrap();

    let (event, data, last) = call("capture", json!({}), false);
    if no_screen(&last) {
        assert!(data.is_empty());
        return;
    }
    assert_eq!(
        event,
        json!({"stream": 3, "name": "screenshot.png", "size": data.len()})
    );
    assert_eq!(&data[..8], b"\x89PNG\r\n\x1a\n");
    let side = |at: usize| u32::from_be_bytes(data[at..at + 4].try_into().unwrap());
    assert_eq!(
        (&d["width"], &d["height"]),
        (&json!(side(16)), &json!(side(20)))
    );
    assert_eq!(
        (&last["result"]["width"], &last["result"]["height"]),
        (&d["width"], &d["height"])
    );

    let args = json!({"display": n, "format": "jpeg", "quality": 40});
    let (event, data, last) = call("capture", args, false);
    if !no_screen(&last) {
        assert_eq!(event["name"], "screenshot.jpg");
        assert_eq!(
            (&data[..3], &data[data.len() - 2..]),
            (&[0xff, 0xd8, 0xff][..], &[0xff, 0xd9][..])
        );
    }
}

#[test]
fn refusals() {
    for args in [json!({"format": "bmp"}), json!({"quality": 0})] {
        assert_eq!(call("capture", args, false).2["code"], "bad_args");
    }
    assert_eq!(call("nope", json!({}), false).2["code"], "unknown_action");
    let (_, data, last) = call("capture", json!({"display": 1000}), false);
    assert!(data.is_empty() && last["t"] == "fail");
    if cfg!(unix) {
        assert_eq!(call("capture", json!({}), true).2["code"], "no_display");
    }
}
