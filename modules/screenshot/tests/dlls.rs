#![cfg(windows)]

#[path = "../../../crates/module-sdk/win/dll_test.rs"]
mod dll_test;

/// Без агента модуль сразу выходит: каналы закрыты.
#[test]
fn system_dlls_only() {
    let mut dir = std::env::current_exe().unwrap();
    let program = loop {
        assert!(dir.pop(), "программа не собрана");
        let p = dir.join("screenshot.exe");
        if p.is_file() {
            break p;
        }
    };
    dll_test::only_from_system32(&program, &[&[]]);
}
