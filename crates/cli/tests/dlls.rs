#![cfg(windows)]

#[path = "../../module-sdk/win/dll_test.rs"]
mod dll_test;
#[path = "../../../tools/test_program.rs"]
mod test_program;

/// Нет такого адреса: библиотеки TLS система загружает и без ответа сервера.
#[test]
fn system_dlls_only() {
    let config = std::env::temp_dir().join(format!("homectl-dlls-{}.json", std::process::id()));
    let token = format!("hcl_{}", "0".repeat(43));
    let text = format!(r#"{{"url":"https://127.0.0.1:9","token":"{token}"}}"#);
    std::fs::write(&config, text).unwrap();
    let program = test_program::program("homectl");
    let path = config.to_str().unwrap();
    dll_test::only_from_system32(&program, &[&[], &["--config", path, "machines"]]);
    std::fs::remove_file(config).unwrap();
}
