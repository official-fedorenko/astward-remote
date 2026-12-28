//! Ввод пароля с консоли без показа.

use homectl_server::Res;
use std::io::{self, stdin, BufRead, IsTerminal, Write};

/// С консоли спрашивает дважды и не показывает ввод, через канал читает одну строку.
pub fn read_password() -> Res<String> {
    if !stdin().is_terminal() {
        return Ok(ask("Пароль администратора:\n")?);
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let _hidden = NoEcho::new()?;
        let (tx, rx) = tokio::sync::oneshot::channel();
        // Отдельный поток, чтобы Ctrl+C не оборвал программу с выключенным эхом.
        std::thread::spawn(move || tx.send(ask_twice()));
        tokio::select! {
            biased;
            _ = crate::stop_signal() => Err("прервано".into()),
            typed = rx => {
                let (first, second) = typed??;
                if first != second {
                    return Err("пароли не совпали".into());
                }
                Ok(first)
            }
        }
    })
}

fn ask_twice() -> io::Result<(String, String)> {
    let first = ask("Пароль администратора: ")?;
    let second = ask("\nЕщё раз: ")?;
    Ok((first, second))
}

fn ask(prompt: &str) -> io::Result<String> {
    let mut err = io::stderr();
    let _ = write!(err, "{prompt}");
    let _ = err.flush();
    let mut line = String::new();
    stdin().lock().read_line(&mut line)?;
    line.truncate(line.trim_end_matches(['\r', '\n']).len());
    Ok(line)
}

/// Выключает эхо консоли до конца области видимости.
#[cfg(unix)]
struct NoEcho(libc::termios);

#[cfg(unix)]
impl NoEcho {
    fn new() -> io::Result<Self> {
        // SAFETY: структура полностью заполняется tcgetattr, иначе ошибка.
        unsafe {
            let mut old: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(0, &mut old) != 0 {
                return Err(io::Error::last_os_error());
            }
            let mut new = old;
            new.c_lflag &= !libc::ECHO;
            if libc::tcsetattr(0, libc::TCSAFLUSH, &new) != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(NoEcho(old))
        }
    }
}

#[cfg(unix)]
impl Drop for NoEcho {
    fn drop(&mut self) {
        // SAFETY: возвращаются прежние настройки того же терминала.
        unsafe { libc::tcsetattr(0, libc::TCSAFLUSH, &self.0) };
        let _ = writeln!(io::stderr());
    }
}

#[cfg(windows)]
struct NoEcho(u32);

#[cfg(windows)]
impl NoEcho {
    fn new() -> io::Result<Self> {
        use windows_sys::Win32::System::Console as c;
        // SAFETY: указатель на локальную переменную.
        unsafe {
            let handle = c::GetStdHandle(c::STD_INPUT_HANDLE);
            let mut old = 0;
            if c::GetConsoleMode(handle, &mut old) == 0
                || c::SetConsoleMode(handle, old & !c::ENABLE_ECHO_INPUT) == 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(NoEcho(old))
        }
    }
}

#[cfg(windows)]
impl Drop for NoEcho {
    fn drop(&mut self) {
        use windows_sys::Win32::System::Console as c;
        // SAFETY: возвращаются прежние настройки той же консоли.
        unsafe { c::SetConsoleMode(c::GetStdHandle(c::STD_INPUT_HANDLE), self.0) };
        let _ = writeln!(io::stderr());
    }
}
