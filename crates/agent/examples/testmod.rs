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
        // Модуль упал, а его stdout держит процесс, вышедший из дерева.
        "orphan" => {
            let mut c = Command::new(std::env::current_exe()?);
            c.arg("sleep").stdin(Stdio::null()).stderr(Stdio::null());
            #[cfg(windows)]
            {
                const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
                // Своя консоль: общую с модулем убило бы вместе с ним.
                const CREATE_NO_WINDOW: u32 = 0x0800_0000;
                std::os::windows::process::CommandExt::creation_flags(
                    &mut c,
                    CREATE_BREAKAWAY_FROM_JOB | CREATE_NO_WINDOW,
                );
            }
            #[cfg(unix)]
            std::os::unix::process::CommandExt::process_group(&mut c, 0);
            out.event("pids", json!([c.spawn()?.id()]))?;
            std::process::exit(7)
        }
        "events" => {
            out.event("big", "x".repeat(40_000).into())?;
            out.event("small", 1.into())?;
            Ok(Done::code(0))
        }
        // Вход не разбирается, проверяется только признак отмены.
        "busy" => {
            out.event("ready", 1.into())?;
            while !inputs.cancelled() {
                sleep(Duration::from_millis(5));
            }
            out.event("cleaned", 1.into())?;
            Ok(Done::code(0))
        }
        // После отмены прибирает за собой: пишет файл. До неё может забить вывод.
        "tidy" => {
            let text = |name: &str| task.args[name].as_str().unwrap_or_default().to_owned();
            out.event("ready", 1.into())?;
            while !inputs.cancelled() {
                if text("noise").is_empty() {
                    sleep(Duration::from_millis(5));
                } else {
                    out.data(1, &[b'x'; 8192])?;
                }
            }
            sleep(Duration::from_millis(100));
            std::fs::write(text("path"), "чисто")?;
            Ok(Done::code(0))
        }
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
