//! `run_as=user` у агента с повышенными правами: от чьего имени запускать модуль.

pub use imp::User;

#[cfg(unix)]
mod imp {
    use crate::invalid;
    use std::{
        collections::BTreeMap,
        ffi::{CStr, CString, OsString},
        fs, io,
        os::unix::{ffi::OsStringExt, fs::MetadataExt, process::CommandExt},
        process::Command,
    };

    pub struct User {
        uid: libc::uid_t,
        gid: libc::gid_t,
        groups: Vec<libc::gid_t>,
        env: BTreeMap<OsString, OsString>,
    }

    impl User {
        /// `run_user` из конфига. Без него или с root действий от пользователя нет.
        pub fn find(name: Option<&str>) -> io::Result<Option<Self>> {
            let Some(name) = name else {
                return Ok(None);
            };
            let c_name = CString::new(name).map_err(|_| invalid("run_user"))?;
            let mut buf = vec![0 as libc::c_char; 16 * 1024];
            let mut groups = vec![0; 256];
            let mut n = groups.len() as libc::c_int;
            // SAFETY: строки pw ведут в buf, который живёт до конца функции.
            let (pw, text) = unsafe {
                let mut pw: libc::passwd = std::mem::zeroed();
                let mut found = std::ptr::null_mut();
                let size = buf.len();
                let r =
                    libc::getpwnam_r(c_name.as_ptr(), &mut pw, buf.as_mut_ptr(), size, &mut found);
                if r != 0 || found.is_null() {
                    return Err(invalid(format!("run_user: пользователя {name} нет")));
                }
                let (cname, gid) = (c_name.as_ptr(), pw.pw_gid);
                if libc::getgrouplist(cname, gid, groups.as_mut_ptr(), &mut n) < 0 {
                    return Err(invalid("run_user: слишком много групп"));
                }
                let text = |p| OsString::from_vec(CStr::from_ptr(p).to_bytes().to_vec());
                (pw, [text(pw.pw_dir), text(pw.pw_shell)])
            };
            if pw.pw_uid == 0 {
                return Ok(None);
            }
            groups.truncate(n as usize);
            let [home, shell] = text;
            let mut env = desktop(pw.pw_uid);
            env.insert("HOME".into(), home);
            env.insert("SHELL".into(), shell);
            env.insert("USER".into(), name.into());
            env.insert("LOGNAME".into(), name.into());
            let path = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
            env.insert("PATH".into(), path.into());
            let run = format!("/run/user/{}", pw.pw_uid);
            if fs::metadata(&run).is_ok_and(|m| m.uid() == pw.pw_uid) {
                env.insert("XDG_RUNTIME_DIR".into(), run.into());
            }
            Ok(Some(Self {
                uid: pw.pw_uid,
                gid: pw.pw_gid,
                groups,
                env,
            }))
        }

        pub fn home(&self) -> &std::ffi::OsStr {
            &self.env[std::ffi::OsStr::new("HOME")]
        }

        pub fn apply(&self, cmd: &mut Command) {
            cmd.env_clear().envs(&self.env);
            let (uid, gid, groups) = (self.uid, self.gid, self.groups.clone());
            // Порядок важен: после setuid менять группы уже нельзя.
            // SAFETY: только системные вызовы, память не выделяется.
            unsafe {
                cmd.pre_exec(move || {
                    if libc::setgroups(groups.len(), groups.as_ptr()) != 0
                        || libc::setgid(gid) != 0
                        || libc::setuid(uid) != 0
                    {
                        return Err(io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }
    }

    /// Переменные графического сеанса берутся у любой его программы: службе их взять негде,
    /// а без них не сделать снимок экрана.
    fn desktop(uid: libc::uid_t) -> BTreeMap<OsString, OsString> {
        const NAMES: [&[u8]; 4] = [
            b"DISPLAY",
            b"XAUTHORITY",
            b"WAYLAND_DISPLAY",
            b"DBUS_SESSION_BUS_ADDRESS",
        ];
        let mut best = BTreeMap::new();
        for p in fs::read_dir("/proc").into_iter().flatten().flatten() {
            if !p.metadata().is_ok_and(|m| m.uid() == uid) {
                continue;
            }
            let Ok(text) = fs::read(p.path().join("environ")) else {
                continue;
            };
            let vars = text.split(|&b| b == 0).filter_map(|v| {
                let eq = v.iter().position(|&b| b == b'=')?;
                let (name, value) = (&v[..eq], &v[eq + 1..]);
                let os = |b: &[u8]| OsString::from_vec(b.to_vec());
                NAMES.contains(&name).then(|| (os(name), os(value)))
            });
            let vars: BTreeMap<_, _> = vars.collect();
            if vars.contains_key(std::ffi::OsStr::new("DISPLAY")) && vars.len() > best.len() {
                best = vars;
            }
        }
        best
    }
}

#[cfg(windows)]
mod imp {
    use crate::win::check_bool;
    use std::{
        io,
        os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
        ptr::null_mut,
    };
    use windows_sys::Win32::{
        Foundation::HANDLE,
        System::{
            Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock},
            RemoteDesktop::{
                WTSActive, WTSEnumerateSessionsW, WTSFreeMemory, WTSGetActiveConsoleSessionId,
                WTSQueryUserToken,
            },
        },
    };

    /// Токен пользователя, чей сеанс сейчас активен. У администратора с UAC это обычный,
    /// не повышенный токен.
    pub struct User(OwnedHandle);

    impl User {
        /// Токен выдают только SYSTEM: в консоли администратора сеанса не найдётся.
        pub fn find(_: Option<&str>) -> io::Result<Option<Self>> {
            let (mut list, mut n) = (null_mut(), 0);
            // SAFETY: список из n записей освобождается после чтения.
            let mut ids: Vec<u32> = unsafe {
                check_bool(WTSEnumerateSessionsW(null_mut(), 0, 1, &mut list, &mut n))?;
                let all = std::slice::from_raw_parts(list, n as usize);
                let active = all.iter().filter(|s| s.State == WTSActive);
                let ids = active.map(|s| s.SessionId).collect();
                WTSFreeMemory(list.cast());
                ids
            };
            // SAFETY: без аргументов.
            let console = unsafe { WTSGetActiveConsoleSessionId() };
            // Сначала тот, кто сидит за самой машиной.
            ids.sort_by_key(|&id| id != console);
            Ok(ids.into_iter().find_map(|id| {
                let mut token = null_mut();
                // SAFETY: при успехе токен наш.
                unsafe {
                    (WTSQueryUserToken(id, &mut token) != 0)
                        .then(|| Self(OwnedHandle::from_raw_handle(token)))
                }
            }))
        }

        /// Свой же токен: путь `CreateProcessAsUser` проверяется без службы.
        #[cfg(test)]
        pub fn myself() -> Self {
            const MAXIMUM_ALLOWED: u32 = 0x0200_0000;
            Self(crate::win::own_token(MAXIMUM_ALLOWED).unwrap())
        }

        pub fn token(&self) -> HANDLE {
            self.0.as_raw_handle()
        }

        pub fn environment(&self) -> io::Result<Environment> {
            let mut p = null_mut();
            // SAFETY: блок копируется до двойного нуля и освобождается.
            let mut block = unsafe {
                check_bool(CreateEnvironmentBlock(&mut p, self.token(), 0))?;
                let start = p.cast::<u16>();
                let len = (0..).take_while(|&i| *start.add(i) != 0 || *start.add(i + 1) != 0);
                let block = std::slice::from_raw_parts(start, len.count() + 1).to_vec();
                DestroyEnvironmentBlock(p);
                block
            };
            const TASK_OF: &str = homectl_module_sdk::TASK_OF;
            if let Some(dir) = std::env::var_os(TASK_OF) {
                let mut line = std::ffi::OsString::from(format!("{TASK_OF}="));
                line.push(dir);
                block.extend(crate::win::wide(line));
            }
            block.push(0);
            Ok(Environment(block))
        }
    }

    /// `ИМЯ=значение`, каждая строка завершена нулём, в конце ещё один.
    pub struct Environment(pub Vec<u16>);
}
