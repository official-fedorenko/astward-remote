//! Без своей консоли: иначе Windows открывала бы её при каждом двойном щелчке ещё до `main`.
//! Цена: PowerShell и cmd такую программу не ждут и `> файл` ей не передают. Дождаться её можно
//! через `| Out-Host` или `Start-Process -Wait -NoNewWindow`.
#![cfg_attr(windows, windows_subsystem = "windows")]

fn main() -> std::process::ExitCode {
    homectl_agent::cli::main()
}
