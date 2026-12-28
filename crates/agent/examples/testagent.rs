//! Настоящий агент с тестовым ключом подписи и короткими сроками. Поведение задаёт JSON,
//! дописанный тестом в конец файла программы: так из одной сборки получаются разные версии.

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
            _ => {}
        }
    }
    cli::main()
}
