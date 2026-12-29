#![cfg(windows)]

mod common;
#[path = "../../module-sdk/win/dll_test.rs"]
mod dll_test;

#[test]
fn system_dlls_only() {
    let runs: [&[&str]; 2] = [
        &["-status", "--data", r"C:\homectl-no-such-dir"],
        &["-help"],
    ];
    dll_test::only_from_system32(&common::built("homectl-agent"), &runs);
}
