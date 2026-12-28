//! Модуль для интеграционных тестов агента. С аргументом `sleep` просто живёт.

use homectl_module_sdk::{json, run, Done, Fail, Input};
use std::{
    io::Write,
    process::{Command, Stdio},
    thread::sleep,
    time::Duration,
};

/// Предел жизни потомков: даже при ошибке в тесте они не останутся навсегда.
const LIFE: Duration = Duration::from_secs(60);

fn main() {
    if std::env::args().any(|a| a == "sleep") {
        return sleep(LIFE);
    }
    run(|task, inputs, out| match task.action.as_str() {
        // Вход возвращается в поток 1.
        "echo" => loop {
            match inputs.recv() {
                Input::Data(d) => out.data(1, &d)?,
                Input::Eof => return Ok(Done::code(0)),
                Input::Event { name, data } => out.event(&name, data)?,
                Input::Cancel => return Ok(Done::code(9)),
            }
        },
        "flood" => {
            let n = task.args["bytes"].as_u64().unwrap_or(0) as usize;
            let body: Vec<u8> = (0..n).map(|i| (i / 7) as u8).collect();
            out.data(1, &body)?;
            out.eof(1)?;
            Ok(Done::result(json!({"sent": n})))
        }
        // Потомок и сам модуль отмену не слышат.
        "tree" => {
            let mut c = Command::new(std::env::current_exe()?);
            c.arg("sleep").stdin(Stdio::null());
            let child = c.spawn()?;
            out.event("pids", json!([std::process::id(), child.id()]))?;
            sleep(LIFE);
            Ok(Done::code(0))
        }
        // Вход не читается вовсе.
        "deaf" => {
            sleep(LIFE);
            Ok(Done::code(0))
        }
        "crash" => std::process::exit(7),
        "garbage" => {
            println!("не json");
            sleep(LIFE);
            Ok(Done::code(0))
        }
        "stderr" => {
            let line = [b'e'; 63];
            for _ in 0..16 * 1024 {
                let mut e = std::io::stderr();
                e.write_all(&line)?;
                e.write_all(b"\n")?;
            }
            Ok(Done::code(0))
        }
        other => Err(Fail::unknown_action(other)),
    })
}
