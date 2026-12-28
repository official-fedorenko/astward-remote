//! Лог в stderr. Ключи и токены сюда не передавать.

use std::{
    fmt,
    io::Write,
    time::{SystemTime, UNIX_EPOCH},
};

pub fn write(args: fmt::Arguments<'_>) {
    let s = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let (h, m, s) = (s / 3600 % 24, s / 60 % 60, s % 60);
    // eprintln! паникует, если stderr закрыт.
    let _ = writeln!(std::io::stderr(), "{h:02}:{m:02}:{s:02}Z {args}");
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
