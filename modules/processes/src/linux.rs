use crate::{not_found, same_start, Process};
use homectl_module_sdk::Fail;
use std::{
    collections::HashMap,
    fs, io,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::fs::MetadataExt,
    },
    thread::sleep,
    time::{Duration, Instant},
};

/// 1: init.
pub const LAST_SYSTEM_PID: u32 = 1;

pub fn parent() -> Option<u32> {
    Some(std::os::unix::process::parent_id())
}

struct Stat {
    name: String,
    zombie: bool,
    ppid: u32,
    ticks: u64,
    start: u64,
    pages: u64,
}

/// Имя в скобках может само содержать скобки и пробелы, поэтому ищем последнюю `)`.
fn parse_stat(text: &str) -> Option<Stat> {
    let (head, tail) = text.rsplit_once(')')?;
    let name = head.split_once('(')?.1.to_owned();
    // Первое поле здесь третье по proc(5).
    let f: Vec<&str> = tail.split_ascii_whitespace().collect();
    let num = |n: usize| f.get(n - 3)?.parse::<u64>().ok();
    Some(Stat {
        name,
        zombie: matches!(*f.first()?, "Z" | "X"),
        ppid: num(4)? as u32,
        ticks: num(14)?.saturating_add(num(15)?),
        start: num(22)?,
        pages: num(24)?,
    })
}

fn read_stat(pid: u32) -> io::Result<Stat> {
    let raw = fs::read(format!("/proc/{pid}/stat"))?;
    parse_stat(&String::from_utf8_lossy(&raw)).ok_or_else(|| io::ErrorKind::InvalidData.into())
}

fn config(name: libc::c_int) -> u64 {
    // SAFETY: у sysconf нет предусловий.
    let v = unsafe { libc::sysconf(name) };
    u64::try_from(v).unwrap_or(1).max(1)
}

fn boot_time() -> u64 {
    let text = fs::read_to_string("/proc/stat").unwrap_or_default();
    text.lines()
        .find_map(|l| l.strip_prefix("btime ")?.trim().parse().ok())
        .unwrap_or(0)
}

/// Без NSS: статический musl его не поддерживает. Незнакомый uid показывается числом.
fn users() -> HashMap<u32, String> {
    let text = fs::read("/etc/passwd").unwrap_or_default();
    String::from_utf8_lossy(&text)
        .lines()
        .filter_map(|l| {
            let mut f = l.split(':');
            let name = f.next()?;
            Some((f.nth(1)?.parse().ok()?, name.to_owned()))
        })
        .collect()
}

pub fn list() -> Result<Vec<Process>, Fail> {
    let (tick, page) = (config(libc::_SC_CLK_TCK), config(libc::_SC_PAGESIZE));
    let (boot, users) = (boot_time(), users());
    let mut all = Vec::new();
    for entry in fs::read_dir("/proc")? {
        let entry = entry?;
        let Some(pid) = entry.file_name().to_str().and_then(|n| n.parse().ok()) else {
            continue;
        };
        // Процесс мог закончиться, пока читали каталог.
        let (Ok(s), Ok(m)) = (read_stat(pid), entry.metadata()) else {
            continue;
        };
        let user = users.get(&m.uid()).cloned();
        all.push(Process {
            pid,
            ppid: s.ppid,
            name: s.name,
            memory: s.pages.saturating_mul(page),
            cpu_ms: s.ticks.saturating_mul(1000) / tick,
            started: boot + s.start / tick,
            user: Some(user.unwrap_or_else(|| m.uid().to_string())),
        });
    }
    Ok(all)
}

/// Дескриптор держит именно этот процесс, даже если pid выдадут заново.
/// `None` на ядрах старше 5.3.
fn pidfd(pid: u32) -> Option<OwnedFd> {
    // SAFETY: новый дескриптор больше никому не принадлежит.
    unsafe {
        let fd = libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0);
        (fd >= 0).then(|| OwnedFd::from_raw_fd(fd as i32))
    }
}

pub fn kill(pid: u32, started: u64, force: bool) -> Result<bool, Fail> {
    // Сначала дескриптор, потом проверка времени: между ней и сигналом pid уже не подменить.
    let fd = pidfd(pid);
    let first = read_stat(pid).map_err(|_| not_found(pid))?;
    same_start(
        started,
        boot_time() + first.start / config(libc::_SC_CLK_TCK),
    )?;
    let signal = if force { libc::SIGKILL } else { libc::SIGTERM };
    // SAFETY: дескриптор открыт; pid положительный и помещается в i32, проверено вызывающим.
    let sent = unsafe {
        match &fd {
            Some(fd) => {
                let none = std::ptr::null::<libc::siginfo_t>();
                libc::syscall(libc::SYS_pidfd_send_signal, fd.as_raw_fd(), signal, none, 0)
            }
            None => libc::kill(pid as i32, signal).into(),
        }
    };
    if sent != 0 {
        let e = io::Error::last_os_error();
        return Err(match e.raw_os_error() {
            Some(libc::ESRCH) => not_found(pid),
            Some(libc::EPERM) => Fail::new("no_privilege", e.to_string()),
            _ => e.into(),
        });
    }
    let end = Instant::now() + Duration::from_secs(2);
    loop {
        match read_stat(pid) {
            Ok(s) if s.start == first.start && !s.zombie => {}
            _ => return Ok(true),
        }
        if Instant::now() >= end {
            return Ok(false);
        }
        sleep(Duration::from_millis(20));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stat_with_odd_name() {
        let s = parse_stat(
            "7 (a) R (b c) S 3 7 7 0 -1 4 1 0 0 0 11 22 0 0 20 0 1 0 555 1000 66 18446744073709551615\n",
        )
        .unwrap();
        assert_eq!(s.name, "a) R (b c");
        assert_eq!((s.ppid, s.ticks, s.start, s.pages), (3, 33, 555, 66));
        assert!(!s.zombie);
        assert!(parse_stat("").is_none() && parse_stat("1 (x) S 1").is_none());
    }
}
