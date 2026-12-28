//! Отличия Windows и Linux.

pub use imp::*;

#[cfg(windows)]
mod imp {
    use std::{
        os::windows::process::CommandExt,
        path::PathBuf,
        process::{Command, ExitStatus},
    };
    use windows_sys::Win32::{
        Globalization::{MultiByteToWideChar, CP_OEMCP},
        System::{
            Console::{SetConsoleCP, SetConsoleOutputCP},
            Threading::{CREATE_BREAKAWAY_FROM_JOB, CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW},
        },
    };

    pub const MULTILINE: bool = false;
    const CP_UTF8: u32 = 65001;

    pub fn shell(cmd: &str) -> Command {
        let root = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
        let mut c = Command::new(PathBuf::from(root).join(r"System32\cmd.exe"));
        // /S снимает ровно внешние кавычки, строка доходит до cmd без изменений. /D: без AutoRun.
        c.raw_arg(format!("/D /S /C \"{cmd}\""));
        c
    }

    /// Консоль модуля скрытая и своя, её наследует команда. Программы, которые
    /// спрашивают кодировку у консоли, сразу пишут UTF-8.
    pub fn prepare() {
        // SAFETY: только меняет настройку консоли; без консоли вернёт ошибку.
        unsafe {
            SetConsoleOutputCP(CP_UTF8);
            SetConsoleCP(CP_UTF8);
        }
    }

    fn oem_to_utf8(bytes: &[u8]) -> Vec<u8> {
        if bytes.is_empty() {
            return Vec::new();
        }
        let mut wide = vec![0u16; bytes.len()];
        let len = bytes.len() as i32;
        // SAFETY: символов UTF-16 в OEM-кодировках не больше, чем байт.
        let n = unsafe {
            MultiByteToWideChar(CP_OEMCP, 0, bytes.as_ptr(), len, wide.as_mut_ptr(), len)
        };
        String::from_utf16_lossy(&wide[..n.max(0) as usize]).into_bytes()
    }

    pub const TO_UTF8: Option<crate::text::Convert> = Some(oem_to_utf8);

    pub fn detach(c: &mut Command) {
        c.creation_flags(CREATE_BREAKAWAY_FROM_JOB | CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
    }

    pub fn home() -> Option<PathBuf> {
        std::env::var_os("USERPROFILE").map(PathBuf::from)
    }

    pub fn exit_code(s: ExitStatus) -> i32 {
        s.code().unwrap_or(-1)
    }

    /// `false`: мягкой остановки нет, всё дерево убьёт задание агента.
    pub fn terminate(_pid: u32) -> bool {
        false
    }

    /// Задание закрывается вместе с агентом, доделывать нечего.
    pub fn kill_if_orphaned() {}
}

#[cfg(unix)]
mod imp {
    use std::{
        os::unix::process::{CommandExt, ExitStatusExt},
        path::PathBuf,
        process::{Command, ExitStatus},
    };

    pub const MULTILINE: bool = true;

    pub fn shell(cmd: &str) -> Command {
        let mut c = Command::new("/bin/sh");
        c.arg("-c").arg(cmd);
        c
    }

    static PARENT: std::sync::OnceLock<libc::pid_t> = std::sync::OnceLock::new();

    pub fn prepare() {
        // SAFETY: без аргументов.
        PARENT.get_or_init(|| unsafe { libc::getppid() });
    }

    pub const TO_UTF8: Option<crate::text::Convert> = None;

    pub fn detach(c: &mut Command) {
        // SAFETY: setsid безопасен между fork и exec.
        unsafe {
            c.pre_exec(|| {
                if libc::setsid() < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }

    pub fn home() -> Option<PathBuf> {
        std::env::var_os("HOME").map(PathBuf::from)
    }

    /// Как в оболочке: 128 + номер сигнала.
    pub fn exit_code(s: ExitStatus) -> i32 {
        s.code().unwrap_or_else(|| 128 + s.signal().unwrap_or(0))
    }

    extern "C" fn ignore(_: libc::c_int) {}

    /// Просит группу завершиться. Остальное через 2 с убьёт агент.
    pub fn terminate(pid: u32) -> bool {
        // SAFETY: обработчик пустой; группа своя, только если модуль её лидер.
        unsafe {
            if libc::getpgrp() == libc::getpid() {
                let handler = ignore as extern "C" fn(libc::c_int);
                libc::signal(libc::SIGTERM, handler as libc::sighandler_t);
                libc::kill(0, libc::SIGTERM);
            } else {
                libc::kill(pid as libc::pid_t, libc::SIGTERM);
            }
        }
        true
    }

    /// Агент упал: убить свою группу больше некому.
    pub fn kill_if_orphaned() {
        // SAFETY: только запросы и сигнал своей группе.
        unsafe {
            let orphan = PARENT.get().is_some_and(|&p| p != libc::getppid());
            if orphan && libc::getpgrp() == libc::getpid() {
                libc::kill(0, libc::SIGKILL);
            }
        }
    }
}
