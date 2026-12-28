//! pty на Linux.

use crate::{args::Place, platform};
use homectl_module_sdk::session;
use std::{
    fs::File,
    io::{self, Write},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::process::CommandExt,
    },
    path::Path,
    process::{Child, Command},
    thread,
    time::{Duration, Instant},
};

/// Сколько программы терминала могут прощаться; агент ждёт 2 с.
const GRACE: Duration = Duration::from_secs(1);

pub struct Pty {
    master: OwnedFd,
    /// Pid оболочки, он же номер сессии.
    session: i32,
}

fn user_shell() -> String {
    let found = std::env::var("SHELL").ok();
    let found = found.filter(|s| s.starts_with('/') && Path::new(s).is_file());
    let bash = || Path::new("/bin/bash").is_file().then(|| "/bin/bash".into());
    found.or_else(bash).unwrap_or_else(|| "/bin/sh".into())
}

impl Pty {
    pub fn open(cols: u16, rows: u16, place: &Place) -> io::Result<(Self, File, File, Child)> {
        let (mut master, mut slave) = (-1, -1);
        let size = winsize(cols, rows);
        let null = std::ptr::null_mut();
        // SAFETY: openpty заполняет оба дескриптора или возвращает ошибку.
        let (master, slave) = unsafe {
            if libc::openpty(&mut master, &mut slave, null, null.cast(), &size) != 0 {
                return Err(io::Error::last_os_error());
            }
            (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave))
        };
        for fd in [&master, &slave] {
            // SAFETY: дескриптор живой. Без флага его унаследовала бы оболочка.
            unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) };
        }
        let mut c = Command::new(user_shell());
        c.stdin(slave.try_clone()?)
            .stdout(slave.try_clone()?)
            .stderr(slave)
            .env("TERM", "xterm-256color");
        let locale = ["LC_ALL", "LC_CTYPE", "LANG"];
        if locale.iter().all(|n| std::env::var_os(n).is_none()) {
            // У службы локали нет, а терминал обещает UTF-8.
            c.env("LANG", "C.UTF-8");
        }
        c.envs(place.env.iter().map(|(k, v)| (k, v)));
        if let Some(d) = &place.cwd {
            c.current_dir(d);
        }
        // SAFETY: setsid и ioctl безопасны между fork и exec.
        unsafe {
            c.pre_exec(|| {
                if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = c.spawn()?;
        // Вместе с `c` закрываются последние копии ведомой стороны, иначе чтение не кончится.
        drop(c);
        let reader = File::from(master.try_clone()?);
        let writer = File::from(master.try_clone()?);
        let session = child.id() as i32;
        Ok((Self { master, session }, reader, writer, child))
    }

    pub fn session(&self) -> i32 {
        self.session
    }

    pub fn wait(&self, mut child: Child) -> i32 {
        child.wait().map_or(-1, platform::exit_code)
    }

    pub fn resize(&self, cols: u16, rows: u16) {
        let size = winsize(cols, rows);
        // SAFETY: дескриптор и структура живут весь вызов.
        unsafe { libc::ioctl(self.master.as_raw_fd(), libc::TIOCSWINSZ, &size) };
    }

    /// Ctrl+D: оболочка выйдет, а читающая программа увидит конец ввода.
    pub fn end_input(&self, writer: &mut File) {
        let _ = writer.write_all(&[4]);
    }

    /// Оболочка вышла: остальных в её сессии убить.
    pub fn close(&self) {
        session::destroy(self.session);
    }

    /// Терминал закрыли снаружи.
    pub fn hangup(&self) {
        session::hangup(self.session);
        let until = Instant::now() + GRACE;
        while Instant::now() < until && !session::is_empty(self.session) {
            thread::sleep(Duration::from_millis(20));
        }
        session::destroy(self.session);
    }
}

fn winsize(cols: u16, rows: u16) -> libc::winsize {
    libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    }
}
