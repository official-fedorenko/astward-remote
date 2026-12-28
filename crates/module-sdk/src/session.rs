//! Сессии терминала на Linux. Оболочка в pty живёт в своей сессии, вне группы процессов
//! модуля, поэтому убивать её приходится отдельно: модулю в конце работы, агенту при зависании.

use std::fs;

const SIGHUP: i32 = 1;
const SIGKILL: i32 = 9;

extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
}

struct Stat {
    state: char,
    session: i32,
    tty: i32,
}

fn stat(pid: i32) -> Option<Stat> {
    let text = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // Имя программы в скобках может содержать что угодно, даже скобки.
    let mut f = text.rsplit_once(')')?.1.split_whitespace();
    Some(Stat {
        state: f.next()?.chars().next()?,
        session: f.nth(2)?.parse().ok()?,
        tty: f.next()?.parse().ok()?,
    })
}

/// Сессии терминалов, открытых процессом `pid`. Отсоединённые процессы (`exec.spawn`)
/// тоже лидеры сессий, но терминала у них нет.
pub fn terminals_of(pid: i32) -> Vec<i32> {
    let Ok(threads) = fs::read_dir(format!("/proc/{pid}/task")) else {
        return Vec::new();
    };
    threads
        .flatten()
        .filter_map(|t| fs::read_to_string(t.path().join("children")).ok())
        .flat_map(|list| {
            let pids = list.split_whitespace().filter_map(|p| p.parse().ok());
            pids.collect::<Vec<i32>>()
        })
        .filter(|&p| stat(p).is_some_and(|s| s.session == p && s.tty != 0))
        .collect()
}

fn members(session: i32) -> Vec<i32> {
    let Ok(list) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    list.flatten()
        .filter_map(|e| e.file_name().to_str()?.parse().ok())
        .filter(|&p| stat(p).is_some_and(|s| s.session == session && s.state != 'Z'))
        .collect()
}

/// Закрытие терминала: программы могут сохранить своё состояние.
pub fn hangup(session: i32) {
    for pid in members(session) {
        // SAFETY: kill не трогает память.
        unsafe { kill(pid, SIGHUP) };
    }
}

pub fn is_empty(session: i32) -> bool {
    members(session).is_empty()
}

pub fn destroy(session: i32) {
    // Несколько проходов: между списком и сигналом процесс мог породить новый.
    for _ in 0..10 {
        let list = members(session);
        if list.is_empty() {
            return;
        }
        for pid in list {
            // SAFETY: kill не трогает память.
            unsafe { kill(pid, SIGKILL) };
        }
    }
}
