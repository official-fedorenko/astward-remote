//! Лог в stderr или, у службы Windows, в файл. Ключи и токены сюда не передавать.

use std::{
    fmt,
    fs::{self, File, OpenOptions},
    io::Write,
    path::PathBuf,
    sync::Mutex,
    time::{SystemTime, UNIX_EPOCH},
};

/// Больше на диске не лежит: файл и его предшественник.
const MAX_FILE: u64 = 1024 * 1024;

struct Target {
    path: PathBuf,
    file: File,
    size: u64,
}

static FILE: Mutex<Option<Target>> = Mutex::new(None);

impl Target {
    fn open(path: PathBuf) -> std::io::Result<Self> {
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        let size = file.metadata()?.len();
        Ok(Self { path, file, size })
    }

    fn rotate(self) -> Option<Self> {
        let Self { path, file, .. } = self;
        drop(file);
        let _ = fs::rename(&path, path.with_extension("old"));
        Self::open(path).ok()
    }
}

pub fn to_file(path: PathBuf) {
    *FILE.lock().unwrap_or_else(|e| e.into_inner()) = Target::open(path).ok();
}

pub fn close_file() {
    *FILE.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

pub fn write(args: fmt::Arguments<'_>) {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let (h, m, s) = (now / 3600 % 24, now / 60 % 60, now % 60);
    let mut target = FILE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(t) = &mut *target {
        let (y, mo, d) = date(now / 86_400);
        let line = format!("{y}-{mo:02}-{d:02} {h:02}:{m:02}:{s:02}Z {args}\r\n");
        t.size += line.len() as u64;
        let _ = t.file.write_all(line.as_bytes());
        if t.size > MAX_FILE {
            *target = target.take().and_then(Target::rotate);
        }
        return;
    }
    // eprintln! паникует, если stderr закрыт.
    let _ = writeln!(std::io::stderr(), "{h:02}:{m:02}:{s:02}Z {args}");
}

/// Григорианская дата по числу дней от 1970-01-01.
fn date(days: u64) -> (u64, u64, u64) {
    let z = days + 719_468;
    let (era, doe) = (z / 146_097, z % 146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let (d, m) = (doy - (153 * mp + 2) / 5 + 1, (mp + 2) % 12 + 1);
    (yoe + era * 400 + u64::from(m <= 2), m, d)
}

/// Недоверенный текст: без управляющих символов и не длиннее `max` символов.
pub fn clean(text: &str, max: usize) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(max)
        .collect()
}

#[macro_export]
macro_rules! log {
    ($($t:tt)*) => { $crate::log::write(format_args!($($t)*)) };
}

#[cfg(test)]
mod tests {
    #[test]
    fn dates() {
        assert_eq!(super::date(0), (1970, 1, 1));
        assert_eq!(super::date(19_782), (2024, 2, 29));
        assert_eq!(super::date(20_818), (2026, 12, 31));
    }
}
