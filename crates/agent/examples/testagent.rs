//! Настоящий агент с тестовым ключом подписи и короткими сроками. Поведение задаёт JSON,
//! дописанный тестом в конец файла программы: так из одной сборки получаются разные версии.
// Как у настоящего агента: испытание и обмен по каналам идут без консоли.
#![cfg_attr(windows, windows_subsystem = "windows")]

use homectl_agent::{cli, update};
use serde_json::Value;
use std::{process::ExitCode, thread, time::Duration};

const MARK: &[u8] = b"\nHOMECTL-TEST:";
/// Закрытый ключ тестов; открытый вшит только в эту программу.
const SECRET: [u8; 32] = [7; 32];

fn tail() -> Value {
    let me = std::fs::read(std::env::current_exe().unwrap()).unwrap();
    let from = me.len().saturating_sub(4096);
    let end = &me[from..];
    let at = end.windows(MARK.len()).rposition(|w| w == MARK);
    at.and_then(|i| serde_json::from_slice(&end[i + MARK.len()..]).ok())
        .unwrap_or_default()
}

fn main() -> ExitCode {
    let t = tail();
    let ms = |name: &str, default| Duration::from_millis(t[name].as_u64().unwrap_or(default));
    update::set_rules(update::Rules {
        key: Some(homectl_manifest::public_key(&SECRET)),
        version: t["version"].as_str().unwrap_or("0.1.0").into(),
        welcome: ms("welcome", 20_000),
        probation: ms("probation", 300),
        ping: ms("ping", 100),
        silence: ms("silence", 5000),
        hung: ms("hung", 10_000),
        replace: ms("replace", 10_000),
        release: ms("release", 20_000),
        drain: ms("drain", 3_600_000),
        force: ms("force", 86_400_000),
        retry_after: ms("retry", 0),
        linger: ms("linger", 500),
    });
    if std::env::args().any(|a| a == "-trial") {
        match t["trial"].as_str() {
            Some("crash") => return ExitCode::from(3),
            // Не отвечает даже на закрытый stdin.
            Some("hang") => {
                thread::sleep(Duration::from_secs(60));
                return ExitCode::SUCCESS;
            }
            Some("crash_later") => {
                let after = ms("after", 1000);
                thread::spawn(move || {
                    thread::sleep(after);
                    std::process::abort();
                });
            }
            Some("noisy") => {
                thread::spawn(|| loop {
                    println!("отладочный вывод");
                    println!("{}", "x".repeat(500));
                });
            }
            // Поток соединения встанет на следующем же слове.
            Some("freeze") => {
                let after = ms("after", 1000);
                thread::spawn(move || {
                    thread::sleep(after);
                    let _held = std::io::stdout().lock();
                    thread::sleep(Duration::from_secs(60));
                });
            }
            _ => {}
        }
    } else if t["start"] == "crash" {
        // Обычный запуск сломан почти с самого начала.
        if let Some(place) = homectl_agent::place::Place::own() {
            update::guard(&place);
            if !update::was_put_back() {
                return ExitCode::from(4);
            }
            #[cfg(unix)]
            let end = homectl_agent::service::run_service(place);
            #[cfg(windows)]
            let end = homectl_agent::service::run_background(place);
            return ExitCode::from(u8::from(end.is_err()));
        }
    }
    cli::main()
}
