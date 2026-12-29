//! Общие мелочи Windows API.

use crate::invalid;
use std::{
    ffi::{OsStr, OsString},
    io,
    os::windows::{
        ffi::OsStrExt,
        io::{FromRawHandle, OwnedHandle},
    },
};
use windows_sys::{
    core::PWSTR,
    Win32::{
        Foundation::LocalFree,
        Security::{
            Authorization::ConvertSidToStringSidW, GetTokenInformation, TokenUser, PSID,
            TOKEN_QUERY, TOKEN_USER,
        },
        System::{
            Com::{CoInitializeEx, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE},
            Console::GetConsoleWindow,
            Threading::{GetCurrentProcess, OpenProcessToken},
        },
        UI::Shell::{ShellExecuteExW, SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SHELLEXECUTEINFOW},
    },
};

/// Запускает эту программу ещё раз с теми же аргументами и `extra`, но от администратора.
/// `false`: человек не согласился.
pub fn run_elevated(extra: &str) -> io::Result<bool> {
    const ERROR_CANCELLED: i32 = 1223;
    const SHOW_NORMAL: i32 = 1;
    let exe = wide(std::env::current_exe()?);
    let args = std::env::args_os().skip(1).chain([extra.into()]);
    let args = wide(join(args));
    let verb = wide("runas");
    // SAFETY: структура допускает нули, строки живут до конца вызова.
    let started = unsafe {
        CoInitializeEx(
            std::ptr::null(),
            (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32,
        );
        let mut e: SHELLEXECUTEINFOW = std::mem::zeroed();
        e.cbSize = size_of::<SHELLEXECUTEINFOW>() as u32;
        // Этот процесс сразу выйдет, поэтому запуск должен закончиться до возврата.
        e.fMask = SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI;
        e.hwnd = GetConsoleWindow();
        e.lpVerb = verb.as_ptr();
        e.lpFile = exe.as_ptr();
        e.lpParameters = args.as_ptr();
        e.nShow = SHOW_NORMAL;
        check_bool(ShellExecuteExW(&mut e))
    };
    match started {
        Err(e) if e.raw_os_error() == Some(ERROR_CANCELLED) => Ok(false),
        r => r.map(|()| true),
    }
}

/// Командная строка по правилам `CommandLineToArgvW`.
fn join(args: impl Iterator<Item = OsString>) -> String {
    let mut line = String::new();
    for arg in args {
        if !line.is_empty() {
            line.push(' ');
        }
        line.push('"');
        let mut slashes = 0;
        for c in arg.to_string_lossy().chars() {
            // Перед кавычкой каждая обратная черта удваивается.
            if c == '"' {
                line.extend(std::iter::repeat_n('\\', slashes + 1));
            }
            slashes = if c == '\\' { slashes + 1 } else { 0 };
            line.push(c);
        }
        line.extend(std::iter::repeat_n('\\', slashes));
        line.push('"');
    }
    line
}

pub fn wide(s: impl AsRef<OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain([0]).collect()
}

pub fn check_bool(ok: i32) -> io::Result<()> {
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Память, которую освобождает `LocalFree`.
pub struct Local(pub *mut std::ffi::c_void);

impl Drop for Local {
    fn drop(&mut self) {
        // SAFETY: указатель получен от API, которое велит звать LocalFree.
        unsafe { LocalFree(self.0) };
    }
}

/// # Safety
/// `sid` указывает на верный SID.
pub unsafe fn sid_text(sid: PSID) -> io::Result<String> {
    let mut text: PWSTR = std::ptr::null_mut();
    check_bool(ConvertSidToStringSidW(sid, &mut text))?;
    let _free = Local(text.cast());
    let len = (0..200).take_while(|&i| *text.add(i) != 0).count();
    Ok(String::from_utf16_lossy(std::slice::from_raw_parts(
        text, len,
    )))
}

pub fn own_token(access: u32) -> io::Result<OwnedHandle> {
    let mut token = std::ptr::null_mut();
    // SAFETY: при успехе токен наш.
    unsafe {
        check_bool(OpenProcessToken(GetCurrentProcess(), access, &mut token))?;
        Ok(OwnedHandle::from_raw_handle(token))
    }
}

pub fn my_sid() -> io::Result<String> {
    use std::os::windows::io::AsRawHandle;
    let token = own_token(TOKEN_QUERY)?;
    let mut buf = [0u64; 32];
    let mut got = 0;
    // SAFETY: буфер выровнен и больше наибольшего TOKEN_USER; SID лежит в нём же.
    unsafe {
        check_bool(GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            buf.as_mut_ptr().cast(),
            size_of_val(&buf) as u32,
            &mut got,
        ))?;
        if (got as usize) < size_of::<TOKEN_USER>() {
            return Err(invalid("TokenUser"));
        }
        sid_text((*buf.as_ptr().cast::<TOKEN_USER>()).User.Sid)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::UI::Shell::CommandLineToArgvW;

    #[test]
    fn arguments_survive_the_command_line() {
        let args = [
            "--install-dir",
            r"C:\Мои файлы\x\",
            r#"a"b\"c"#,
            "",
            r"\\s\",
        ];
        let line = wide(format!("x {}", join(args.iter().map(Into::into))));
        let mut n = 0;
        // SAFETY: строка завершена нулём, список освобождается `Local`.
        unsafe {
            let list = CommandLineToArgvW(line.as_ptr(), &mut n);
            let _free = Local(list.cast());
            assert_eq!(n as usize, args.len() + 1);
            for (i, want) in args.iter().enumerate() {
                let p = *list.add(i + 1);
                let len = (0..).take_while(|&k| *p.add(k) != 0).count();
                let got = String::from_utf16(std::slice::from_raw_parts(p, len)).unwrap();
                assert_eq!(got, *want);
            }
        }
    }
}
