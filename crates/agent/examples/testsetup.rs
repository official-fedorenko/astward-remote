//! Настоящий установщик, в котором вместо запроса Windows отвечает тест. Он кладёт в каталог
//! `HOMECTL_TEST_SETUP` файлы: `answer` (да или нет) и `child` (что сделает второй процесс).
#![cfg_attr(windows, windows_subsystem = "windows")]

fn main() -> std::process::ExitCode {
    #[cfg(windows)]
    if let Some(code) = fake::prepare() {
        return code;
    }
    homectl_agent::cli::main()
}

#[cfg(windows)]
mod fake {
    use homectl_agent::{installer::Ui, win, window};
    use std::{fs, path::PathBuf, process::ExitCode, thread, time::Duration};

    fn file(name: &str) -> Option<PathBuf> {
        Some(PathBuf::from(std::env::var_os("HOMECTL_TEST_SETUP")?).join(name))
    }

    /// Ждёт файл и забирает его.
    fn take(name: &str) -> String {
        let path = file(name).unwrap();
        loop {
            match fs::read_to_string(&path) {
                Ok(text) if !text.is_empty() && fs::remove_file(&path).is_ok() => return text,
                _ => thread::sleep(Duration::from_millis(20)),
            }
        }
    }

    fn consent() -> bool {
        match take("answer").as_str() {
            "yes" => true,
            "no" => false,
            _ => panic!("сбой по заданию"),
        }
    }

    pub fn prepare() -> Option<ExitCode> {
        file("")?;
        win::FAKE_CONSENT.set(consent).unwrap();
        if !std::env::args().any(|a| a == "--from-user") {
            return None;
        }
        // Второй процесс открывает окно не сразу.
        match take("child").as_str() {
            "ok" => {
                let done = window::run(|ui| {
                    ui.tell("Второе окно", "");
                    true
                });
                Some(if done.unwrap() { 0 } else { 9 }.into())
            }
            "dead" => Some(1.into()),
            // Окно видно, но процесс снимают.
            "killed" => {
                thread::spawn(|| {
                    take("kill");
                    std::process::exit(1);
                });
                None
            }
            _ => None,
        }
    }
}
