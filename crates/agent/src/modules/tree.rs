//! Дерево процессов модуля: Job Object на Windows, группа процессов на Linux.

#[cfg(unix)]
use homectl_module_sdk::session;
use std::{
    io,
    process::{Child, Command},
};

#[cfg(windows)]
pub struct Tree(std::os::windows::io::OwnedHandle);

#[cfg(windows)]
impl Tree {
    pub fn prepare(cmd: &mut Command) {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    /// Модуль ничего не запускает до строки `start`, поэтому потомки в задание попадут.
    pub fn attach(child: &Child) -> io::Result<Self> {
        use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
        use windows_sys::Win32::System::JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
            SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JOB_OBJECT_LIMIT_BREAKAWAY_OK, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        };
        // SAFETY: дескрипторы живы всё время вызовов, структура нужного типа и размера.
        unsafe {
            let raw = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if raw.is_null() {
                return Err(io::Error::last_os_error());
            }
            let job = OwnedHandle::from_raw_handle(raw);
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags =
                JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_BREAKAWAY_OK;
            let ok = SetInformationJobObject(
                raw,
                JobObjectExtendedLimitInformation,
                (&raw const info).cast(),
                size_of_val(&info) as u32,
            ) != 0
                && AssignProcessToJobObject(raw, child.as_raw_handle()) != 0;
            if !ok {
                return Err(io::Error::last_os_error());
            }
            Ok(Self(job))
        }
    }

    pub fn kill(&self) {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::JobObjects::TerminateJobObject;
        // SAFETY: дескриптор задания принадлежит self.
        unsafe { TerminateJobObject(self.0.as_raw_handle(), 1) };
    }

    /// Ждёт сам модуль, потом убивает оставшихся потомков.
    pub fn wait(&self, child: &mut Child) -> Option<i32> {
        let status = child.wait();
        self.kill();
        status.ok()?.code()
    }
}

#[cfg(unix)]
pub struct Tree {
    pgid: libc::pid_t,
    /// После сбора лидера номер группы может достаться чужому процессу.
    reaped: std::sync::Mutex<bool>,
}

#[cfg(unix)]
impl Tree {
    pub fn prepare(cmd: &mut Command) {
        std::os::unix::process::CommandExt::process_group(cmd, 0);
    }

    pub fn attach(child: &Child) -> io::Result<Self> {
        Ok(Self {
            pgid: child.id() as libc::pid_t,
            reaped: std::sync::Mutex::new(false),
        })
    }

    fn kill_locked(&self, reaped: bool) {
        if !reaped {
            // Искать до убийства: потом терминал уже не связать с модулем.
            let terminals = session::terminals_of(self.pgid);
            // SAFETY: группа создана нами, её лидер ещё не собран, номер не переиспользован.
            unsafe { libc::kill(-self.pgid, libc::SIGKILL) };
            terminals.into_iter().for_each(session::destroy);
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
