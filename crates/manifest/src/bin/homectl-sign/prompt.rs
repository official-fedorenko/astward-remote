//! Ввод пароля: из консоли без эха, иначе первая строка stdin.

use std::io::{stdin, BufRead, IsTerminal, Read};

pub fn password() -> Result<String, String> {
    read("Пароль ключа: ")
}

pub fn new_password() -> Result<String, String> {
    let first = read("Новый пароль ключа (от 12 символов): ")?;
    // Шифрование нужно на случай кражи файла, а короткий пароль подбирается сразу.
    if first.chars().count() < 12 {
        return Err("пароль короче 12 символов".into());
    }
    if stdin().is_terminal() && read("Ещё раз: ")? != first {
        return Err("пароли не совпали".into());
    }
    Ok(first)
}

fn read(label: &str) -> Result<String, String> {
    let _echo = if stdin().is_terminal() {
        // Приглашение в stderr: stdout занят результатом.
        eprint!("{label}");
        Some(NoEcho::new().map_err(|e| format!("консоль: {e}"))?)
    } else {
        None
    };
    let mut line = String::new();
    stdin()
        .lock()
        .take(1024)
        .read_line(&mut line)
        .map_err(|e| format!("пароль не прочитан: {e}"))?;
    let line = line.trim_end_matches(['\r', '\n']);
    if line.is_empty() {
        return Err("пароль пуст".into());
    }
    Ok(line.to_owned())
}

/// Выключает эхо до конца области видимости.
#[cfg(unix)]
struct NoEcho(libc::termios);

#[cfg(unix)]
impl NoEcho {
    fn new() -> std::io::Result<Self> {
        unsafe {
            let mut old: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(0, &mut old) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            let mut new = old;
            new.c_lflag &= !libc::ECHO;
            if libc::tcsetattr(0, libc::TCSAFLUSH, &new) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(NoEcho(old))
        }
    }
}

#[cfg(unix)]
impl Drop for NoEcho {
    fn drop(&mut self) {
        unsafe { libc::tcsetattr(0, libc::TCSAFLUSH, &self.0) };
        eprintln!();
    }
}

#[cfg(windows)]
struct NoEcho(u32);

#[cfg(windows)]
impl NoEcho {
    fn new() -> std::io::Result<Self> {
        use windows_sys::Win32::System::Console as c;
        unsafe {
            let handle = c::GetStdHandle(c::STD_INPUT_HANDLE);
            let mut old = 0;
            if c::GetConsoleMode(handle, &mut old) == 0
                || c::SetConsoleMode(handle, old & !c::ENABLE_ECHO_INPUT) == 0
            {
                return Err(std::io::Error::last_os_error());
            }
            Ok(NoEcho(old))
        }
    }
}

#[cfg(windows)]
impl Drop for NoEcho {
    fn drop(&mut self) {
        use windows_sys::Win32::System::Console as c;
        unsafe { c::SetConsoleMode(c::GetStdHandle(c::STD_INPUT_HANDLE), self.0) };
        eprintln!();
    }
}
