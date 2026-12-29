//! Запуск процесса модуля: каналы, дерево процессов, смена пользователя.

use super::{installed::Installed, tree::Tree, user::User};
use std::{fs::File, io};

pub struct Started {
    pub stdin: File,
    pub stdout: File,
    pub stderr: File,
    pub child: Child,
    pub tree: Tree,
}

pub use imp::{launch, Child};

#[cfg(unix)]
mod imp {
    use super::*;
    use std::{
        os::fd::OwnedFd,
        process::Stdio,
        thread,
        time::{Duration, Instant},
    };

    pub use std::process::Child;

    /// Пока другой поток запускал процесс, тот на миг унаследовал открытый на запись
    /// бинарник только что установленного модуля.
    const BUSY: Duration = Duration::from_secs(2);

    pub fn launch(m: &Installed, user: Option<&User>) -> io::Result<Started> {
        let file = m.verified()?;
        let mut cmd = m.command(&file);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        Tree::prepare(&mut cmd);
        crate::service::default_signals(&mut cmd);
        if let Some(u) = user {
            u.apply(&mut cmd);
        }
        let until = Instant::now() + BUSY;
        let mut child = loop {
            match cmd.spawn() {
                Err(e) if e.raw_os_error() == Some(libc::ETXTBSY) && Instant::now() < until => {
                    thread::sleep(Duration::from_millis(10));
                }
                r => break r?,
            }
        };
        let tree = Tree::attach(&child);
        let (Some(stdin), Some(stdout), Some(stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            return Err(io::Error::other("нет каналов модуля"));
        };
        Ok(Started {
            stdin: OwnedFd::from(stdin).into(),
            stdout: OwnedFd::from(stdout).into(),
            stderr: OwnedFd::from(stderr).into(),
            child,
            tree,
        })
    }
}

#[cfg(windows)]
mod imp {
    use super::*;
    use crate::win::{check_bool, wide};
    use std::{
        ffi::c_void,
        os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
        ptr::{null, null_mut},
    };
    use windows_sys::Win32::{
        Foundation::{SetHandleInformation, HANDLE, HANDLE_FLAG_INHERIT},
        System::{Pipes::CreatePipe, Threading::*},
    };

    pub struct Child(OwnedHandle);

    impl Child {
        pub fn wait(&mut self) -> Option<i32> {
            let mut code = 0;
            // SAFETY: дескриптор процесса наш.
            let ok = unsafe {
                WaitForSingleObject(self.0.as_raw_handle(), INFINITE);
                GetExitCodeProcess(self.0.as_raw_handle(), &mut code)
            };
            (ok != 0).then_some(code as i32)
        }
    }

    /// Наш конец и конец модуля; наследуется только второй.
    fn pipe(module_reads: bool) -> io::Result<(File, OwnedHandle)> {
        let (mut r, mut w) = (null_mut(), null_mut());
        // SAFETY: при успехе оба дескриптора наши.
        unsafe {
            check_bool(CreatePipe(&mut r, &mut w, null(), 0))?;
            let (r, w) = (
                OwnedHandle::from_raw_handle(r),
                OwnedHandle::from_raw_handle(w),
            );
            let (ours, theirs) = if module_reads { (w, r) } else { (r, w) };
            check_bool(SetHandleInformation(
                theirs.as_raw_handle(),
                HANDLE_FLAG_INHERIT,
                HANDLE_FLAG_INHERIT,
            ))?;
            Ok((ours.into(), theirs))
        }
    }

    /// Память выровнена под указатели.
    struct Attributes(Vec<usize>);

    impl Attributes {
        fn new(count: u32) -> io::Result<Self> {
            let mut size = 0;
            // SAFETY: первый вызов только сообщает размер.
            unsafe {
                InitializeProcThreadAttributeList(null_mut(), count, 0, &mut size);
                let mut a = Self(vec![0; size.div_ceil(size_of::<usize>())]);
                check_bool(InitializeProcThreadAttributeList(
                    a.list(),
                    count,
                    0,
                    &mut size,
                ))?;
                Ok(a)
            }
        }

        fn list(&mut self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
            self.0.as_mut_ptr().cast()
        }

        /// # Safety
        /// `value` должен дожить до создания процесса.
        unsafe fn set<T>(&mut self, attribute: u32, value: &[T]) -> io::Result<()> {
            check_bool(UpdateProcThreadAttribute(
                self.list(),
                0,
                attribute as usize,
                value.as_ptr().cast::<c_void>(),
                size_of_val(value),
                null_mut(),
                null(),
            ))
        }
    }

    impl Drop for Attributes {
        fn drop(&mut self) {
            // SAFETY: список создан в `new`.
            unsafe { DeleteProcThreadAttributeList(self.list()) };
        }
    }

    pub fn launch(m: &Installed, user: Option<&User>) -> io::Result<Started> {
        // Открыт до конца функции: файл нельзя подменить до создания процесса.
        let _verified = m.verified()?;
        let (stdin, child_in) = pipe(true)?;
        let (stdout, child_out) = pipe(false)?;
        let (stderr, child_err) = pipe(false)?;
        let tree = Tree::new()?;

        let handles = [&child_in, &child_out, &child_err].map(|h| h.as_raw_handle());
        let jobs: [HANDLE; 1] = [tree.job()];
        let mut attributes = Attributes::new(2)?;
        let app = wide(m.binary());
        let mut line = wide(format!("\"{}\"", m.binary().display()));
        let dir = wide(m.dir());
        let mut desktop = wide("winsta0\\default");
        let env = user.map(User::environment).transpose()?;
        let env = env
            .as_ref()
            .map_or(null(), |e| e.0.as_ptr().cast::<c_void>());
        let flags = CREATE_NO_WINDOW | EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT;
        // SAFETY: всё, на что ведут указатели, живёт до конца функции.
        let child = unsafe {
            attributes.set(PROC_THREAD_ATTRIBUTE_HANDLE_LIST, &handles)?;
            // Сразу в задании: ни модуль, ни его потомки из него не выпадут.
            attributes.set(PROC_THREAD_ATTRIBUTE_JOB_LIST, &jobs)?;
            let mut si: STARTUPINFOEXW = std::mem::zeroed();
            si.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
            si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
            [
                si.StartupInfo.hStdInput,
                si.StartupInfo.hStdOutput,
                si.StartupInfo.hStdError,
            ] = handles;
            si.lpAttributeList = attributes.list();
            let mut pi: PROCESS_INFORMATION = std::mem::zeroed();
            let (app, line, dir) = (app.as_ptr(), line.as_mut_ptr(), dir.as_ptr());
            let ok = if let Some(u) = user {
                si.StartupInfo.lpDesktop = desktop.as_mut_ptr();
                let (si, token) = (&si.StartupInfo, u.token());
                CreateProcessAsUserW(
                    token,
                    app,
                    line,
                    null(),
                    null(),
                    1,
                    flags,
                    env,
                    dir,
                    si,
                    &mut pi,
                )
            } else {
                let si = &si.StartupInfo;
                CreateProcessW(
                    app,
                    line,
                    null(),
                    null(),
                    1,
                    flags,
                    null(),
                    dir,
                    si,
                    &mut pi,
                )
            };
            check_bool(ok)?;
            drop(OwnedHandle::from_raw_handle(pi.hThread));
            Child(OwnedHandle::from_raw_handle(pi.hProcess))
        };
        Ok(Started {
            stdin,
            stdout,
            stderr,
            child,
            tree,
        })
    }
}
