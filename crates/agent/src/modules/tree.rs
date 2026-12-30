//! Дерево процессов модуля: Job Object на Windows, группа процессов на Linux.

use super::launch::Child;
#[cfg(all(unix, not(target_os = "android")))]
use homectl_module_sdk::session;
use std::io;

/// На Android внешние модули не запускаются, и терминалов за ними нет.
#[cfg(target_os = "android")]
mod session {
    pub struct Session;

    impl Session {
        pub fn opened_by(_: i32, _: i32) -> Option<Self> {
            None
        }

        pub fn destroy(&self) {}
    }

    pub fn terminals_of(_: i32) -> Vec<i32> {
        Vec::new()
    }

    pub fn destroy(_: i32) {}
}

#[cfg(windows)]
pub struct Tree(std::os::windows::io::OwnedHandle);

#[cfg(windows)]
impl Tree {
    pub fn new() -> io::Result<Self> {
        use std::os::windows::io::{FromRawHandle, OwnedHandle};
        use windows_sys::Win32::System::JobObjects::{
            CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_BREAKAWAY_OK,
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        };
        // SAFETY: дескриптор жив всё время вызовов, структура нужного типа и размера.
        unsafe {
            let raw = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if raw.is_null() {
                return Err(io::Error::last_os_error());
            }
            let job = OwnedHandle::from_raw_handle(raw);
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags =
                JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_BREAKAWAY_OK;
            crate::win::check_bool(SetInformationJobObject(
                raw,
                JobObjectExtendedLimitInformation,
                (&raw const info).cast(),
                size_of_val(&info) as u32,
            ))?;
            Ok(Self(job))
        }
    }

    pub fn job(&self) -> windows_sys::Win32::Foundation::HANDLE {
        std::os::windows::io::AsRawHandle::as_raw_handle(&self.0)
    }

    /// Из задания терминал не выпадает.
    pub fn add_session(&self, _: i32) {}

    pub fn kill(&self) {
        use windows_sys::Win32::System::JobObjects::TerminateJobObject;
        // SAFETY: дескриптор задания принадлежит self.
        unsafe { TerminateJobObject(self.job(), 1) };
    }

    /// Ждёт сам модуль, потом убивает оставшихся потомков.
    pub fn wait(&self, child: &mut Child) -> Option<i32> {
        let code = child.wait();
        self.kill();
        code
    }
}

#[cfg(unix)]
pub struct Tree {
    pgid: libc::pid_t,
    /// После сбора лидера номер группы может достаться чужому процессу.
    reaped: std::sync::Mutex<bool>,
    /// Терминалы, о которых модуль сообщил: после его смерти их уже не найти.
    sessions: std::sync::Mutex<Vec<session::Session>>,
}

#[cfg(unix)]
impl Tree {
    pub fn prepare(cmd: &mut std::process::Command) {
        std::os::unix::process::CommandExt::process_group(cmd, 0);
    }

    pub fn attach(child: &Child) -> Self {
        Self {
            pgid: child.id() as libc::pid_t,
            reaped: std::sync::Mutex::new(false),
            sessions: std::sync::Mutex::default(),
        }
    }

    pub fn add_session(&self, id: i32) {
        let mut known = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        if known.len() < 16 {
            known.extend(session::Session::opened_by(self.pgid, id));
        }
    }

    fn kill_locked(&self, reaped: bool) {
        if !reaped {
            // Искать до убийства: потом терминал уже не связать с модулем.
            let terminals = session::terminals_of(self.pgid);
            // SAFETY: группа создана нами, её лидер ещё не собран, номер не переиспользован.
            unsafe { libc::kill(-self.pgid, libc::SIGKILL) };
            terminals.into_iter().for_each(session::destroy);
            let known = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            known.iter().for_each(session::Session::destroy);
        }
    }

    pub fn kill(&self) {
        self.kill_locked(*self.reaped.lock().unwrap_or_else(|e| e.into_inner()));
    }

    pub fn wait(&self, child: &mut Child) -> Option<i32> {
        // WNOWAIT: узнать о конце, но оставить зомби, пока не убиты остальные.
        loop {
            // SAFETY: siginfo_t допускает нули, указатель живёт весь вызов.
            let r = unsafe {
                let mut info: libc::siginfo_t = std::mem::zeroed();
                let flags = libc::WEXITED | libc::WNOWAIT;
                libc::waitid(libc::P_PID, self.pgid as libc::id_t, &mut info, flags)
            };
            if r == 0 || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                break;
            }
        }
        let mut reaped = self.reaped.lock().unwrap_or_else(|e| e.into_inner());
        self.kill_locked(*reaped);
        let status = child.wait();
        *reaped = true;
        status.ok()?.code()
    }
}
