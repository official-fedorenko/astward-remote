//! Адрес и токен в `~/.homectl/client.json`.

use crate::{private, Failure, Res};
use serde_json::{json, Value};
use std::{
    fs,
    io::{stdin, BufRead, IsTerminal, Read, Write},
    path::{Path, PathBuf},
};

pub struct Config {
    pub url: String,
    pub token: String,
}

fn failed(path: &Path) -> impl Fn(std::io::Error) -> Failure + '_ {
    move |e| Failure::new("config", format!("{}: {e}", path.display()))
}

/// `~/.homectl`.
pub fn dir() -> Res<PathBuf> {
    let name = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    let home = std::env::var_os(name).filter(|v| !v.is_empty());
    let home = home.ok_or_else(|| Failure::new("config", format!("не задана {name}")))?;
    Ok(Path::new(&home).join(".homectl"))
}

pub fn default_path() -> Res<PathBuf> {
    Ok(dir()?.join("client.json"))
}

pub fn load(path: &Path) -> Res<Config> {
    let file = fs::File::open(path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            Failure::new("config", "нет настроек, сначала: homectl login АДРЕС")
        } else {
            failed(path)(e)
        }
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if file.metadata().map_err(failed(path))?.mode() & 0o077 != 0 {
            let name = path.display();
            let text = format!("{name}: доступен не только вам, исправьте: chmod 600 {name}");
            return Err(Failure::new("config", text));
        }
    }
    let mut text = Vec::new();
    file.take(64 * 1024)
        .read_to_end(&mut text)
        .map_err(failed(path))?;
    // Без подробностей разбора: в них мог бы попасть кусок токена.
    let bad = || Failure::new("config", format!("{}: файл испорчен", path.display()));
    let v: Value = serde_json::from_slice(&text).map_err(|_| bad())?;
    let get = |name: &str| v[name].as_str().map(str::to_owned).ok_or_else(bad);
    let token = get("token")?;
    if !valid_token(&token) {
        return Err(bad());
    }
    Ok(Config {
        url: get("url")?,
        token,
    })
}

pub fn save(path: &Path, url: &str, token: &str) -> Res<()> {
    save_text(path, &json!({"url": url, "token": token}).to_string())
}

/// Записывает целиком или не трогает прежний файл; читать его может только владелец.
pub fn save_text(path: &Path, text: &str) -> Res<()> {
    let mut new = path.as_os_str().to_owned();
    new.push(".new");
    let new = PathBuf::from(new);
    // Остаток прерванной записи: `create` существующий файл не трогает.
    let _ = fs::remove_file(&new);
    let mut file = private::create(&new).map_err(failed(&new))?;
    file.write_all(text.as_bytes())
        .and_then(|()| file.sync_all())
        .map_err(failed(&new))?;
    drop(file);
    fs::rename(&new, path).map_err(failed(path))
}

/// Токен идёт в заголовок, поэтому лишние символы недопустимы.
pub fn valid_token(token: &str) -> bool {
    token.strip_prefix("hcl_").is_some_and(|t| {
        t.len() == 43
            && t.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    })
}

pub fn read_token() -> Res<String> {
    let failed = |e: std::io::Error| Failure::new("config", format!("токен не прочитан: {e}"));
    let hidden = if stdin().is_terminal() {
        let _ = write!(std::io::stderr(), "Токен: ");
        Some(NoEcho::new().map_err(failed)?)
    } else {
        None
    };
    let mut line = String::new();
    stdin()
        .lock()
        .take(1024)
        .read_line(&mut line)
        .map_err(failed)?;
    drop(hidden);
    let token = line.trim();
    if !valid_token(token) {
        return Err(Failure::new("config", "это не токен вида hcl_..."));
    }
    Ok(token.to_owned())
}

/// Выключает эхо консоли до конца области видимости.
#[cfg(unix)]
struct NoEcho(libc::termios);

#[cfg(unix)]
impl NoEcho {
    fn new() -> std::io::Result<Self> {
        // SAFETY: структура полностью заполняется tcgetattr, иначе ошибка.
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
        // SAFETY: возвращаются прежние настройки того же терминала.
        unsafe { libc::tcsetattr(0, libc::TCSAFLUSH, &self.0) };
        let _ = writeln!(std::io::stderr());
    }
}

#[cfg(windows)]
struct NoEcho(u32);

#[cfg(windows)]
impl NoEcho {
    fn new() -> std::io::Result<Self> {
        use windows_sys::Win32::System::Console as c;
        // SAFETY: указатель на локальную переменную.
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
        // SAFETY: возвращаются прежние настройки той же консоли.
        unsafe { c::SetConsoleMode(c::GetStdHandle(c::STD_INPUT_HANDLE), self.0) };
        let _ = writeln!(std::io::stderr());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_shape() {
        let good = format!("hcl_{}", &"aZ0-_".repeat(9)[..43]);
        assert!(valid_token(&good));
        for bad in ["", "hcl_", "hcl_short", &good[4..], &format!("{good}x")] {
            assert!(!valid_token(bad), "{bad}");
        }
        assert!(!valid_token(&good.replacen('a', "\n", 1)));
    }
}
