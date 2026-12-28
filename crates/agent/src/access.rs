//! Права на каталоги агента. Кто может писать рядом с агентом, работающим с повышенными
//! правами, тот может и выполнить с ними что угодно; кто может читать `agent.key`, тот
//! может выдать себя за эту машину.

use crate::invalid;
use std::{io, path::Path};

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Access {
    /// Ключ и конфиг: только владелец агента (и администраторы Windows).
    Private,
    /// Ключ и конфиг службы: только SYSTEM и администраторы, на Linux root.
    Service,
    /// Программа и модули службы: остальным чтение и запуск.
    Program,
}

/// Создаёт каталог и недостающих родителей с явными правами. Существующий проверяет.
pub fn create_dir(dir: &Path, access: Access) -> io::Result<()> {
    if dir.symlink_metadata().is_ok() {
        return check_dir(dir, access);
    }
    if let Some(parent) = dir.parent().filter(|p| !p.exists()) {
        create_dir(parent, access)?;
    }
    imp::create(dir, access)?;
    check_dir(dir, access)
}

/// Отказ, если каталог открыт чужим.
pub fn check_dir(dir: &Path, access: Access) -> io::Result<()> {
    if !dir.is_dir() {
        return Err(invalid(format!("{}: это не каталог", dir.display())));
    }
    check(dir, access)?;
    if !crate::sysinfo::privileged() {
        return Ok(());
    }
    // Кто может переименовать родителя, подменит каталог целиком.
    let real = dir.canonicalize()?;
    for p in dir.ancestors().chain(real.ancestors()).skip(1) {
        if !p.as_os_str().is_empty() && p != real {
            imp::check(p, Need::Ancestor).map_err(|e| explain(p, e))?;
        }
    }
    Ok(())
}

pub fn check(path: &Path, access: Access) -> io::Result<()> {
    let need = match access {
        Access::Program => Need::NoWrite,
        _ => Need::NoAccess,
    };
    imp::check(path, need).map_err(|e| explain(path, e))
}

/// Файл с секретом: чужие не должны его и читать.
pub fn check_secret(path: &Path, access: Access) -> io::Result<()> {
    check(path, access)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let mode = std::fs::metadata(path)?.mode() & 0o7777;
        if mode & 0o077 != 0 {
            return Err(explain(path, invalid(format!("права {mode:o}"))));
        }
    }
    Ok(())
}

/// Убирает чужим чтение. Право записи не трогает: такой файл могли уже подменить.
#[cfg(unix)]
pub fn hide(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mode = match std::fs::metadata(path) {
        Ok(m) => m.permissions().mode() & 0o7777,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    if mode & 0o055 != 0 && mode & 0o022 == 0 {
        crate::log!("{}: чтение чужими убрано", path.display());
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

fn explain(path: &Path, e: io::Error) -> io::Error {
    if e.kind() == io::ErrorKind::InvalidData {
        let text = "доступен чужим учётным записям; закройте доступ или выберите другой каталог";
        return invalid(format!("{} {text} ({e})", path.display()));
    }
    io::Error::new(e.kind(), format!("{}: {e}", path.display()))
}

#[derive(Clone, Copy, PartialEq)]
enum Need {
    /// Чужие не читают и не пишут.
    NoAccess,
    NoWrite,
    /// Чужие не могут удалить или переименовать лежащее внутри.
    Ancestor,
}

#[cfg(unix)]
mod imp {
    use super::{Access, Need};
    use crate::invalid;
    use std::{
        fs, io,
        os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt},
        path::Path,
    };

    pub fn create(dir: &Path, access: Access) -> io::Result<()> {
        let mode = match access {
            Access::Program => 0o755,
            _ => 0o700,
        };
        fs::DirBuilder::new().mode(mode).create(dir)?;
        // `umask` мог убрать нужное.
        fs::set_permissions(dir, fs::Permissions::from_mode(mode))
    }

    /// Чтение каталога чужими допустимо: сами ключ и конфиг создаются с 0600.
    pub fn check(path: &Path, need: Need) -> io::Result<()> {
        let m = fs::metadata(path)?;
        // SAFETY: без аргументов.
        let me = unsafe { libc::geteuid() };
        if m.uid() != me && m.uid() != 0 {
            return Err(invalid(format!("владелец uid {}", m.uid())));
        }
        let sticky = need == Need::Ancestor && m.mode() & 0o1000 != 0;
        if m.mode() & 0o022 != 0 && !sticky {
            return Err(invalid(format!("права {:o}", m.mode() & 0o7777)));
        }
        Ok(())
    }
}

#[cfg(windows)]
mod imp {
    use super::{Access, Need};
    use crate::{invalid, win::*};
    use std::{io, path::Path, ptr::null_mut};
    use windows_sys::Win32::{
        Security::{
            Authorization::{
                ConvertStringSecurityDescriptorToSecurityDescriptorW, GetNamedSecurityInfoW,
                SE_FILE_OBJECT,
            },
            GetAce, ACCESS_ALLOWED_ACE, ACL, DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION,
            SECURITY_ATTRIBUTES,
        },
        Storage::FileSystem::CreateDirectoryW,
    };

    const TRUSTED: [&str; 3] = [
        "S-1-5-18",                                                       // SYSTEM
        "S-1-5-32-544",                                                   // Администраторы
        "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464", // TrustedInstaller
    ];
    const CREATOR_OWNER: &str = "S-1-3-0";
    const GENERIC_ALL: u32 = 0x1000_0000;
    /// DELETE, WRITE_DAC, WRITE_OWNER, FILE_DELETE_CHILD.
    const REPLACE: u32 = 0x000D_0040 | GENERIC_ALL;
    /// Плюс создание и изменение файлов, GENERIC_WRITE.
    const WRITE: u32 = REPLACE | 0x4000_0016;
    /// Плюс FILE_READ_DATA, GENERIC_READ.
    const ANY: u32 = WRITE | 0x8000_0001;

    pub fn create(dir: &Path, access: Access) -> io::Result<()> {
        const ADMINS: &str = "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";
        let owner = if crate::sysinfo::privileged() {
            "O:BAG:BA"
        } else {
            ""
        };
        let sddl = match access {
            Access::Private => format!("{owner}{ADMINS}(A;OICI;FA;;;{})", my_sid()?),
            Access::Service => format!("{owner}{ADMINS}"),
            // BU: встроенная группа «Пользователи», чтение и запуск.
            Access::Program => format!("{owner}{ADMINS}(A;OICI;0x1200a9;;;BU)"),
        };
        let mut sd = null_mut();
        // SAFETY: строки завершены нулём, описатель освобождает Local.
        unsafe {
            let text = wide(&sddl);
            check_bool(ConvertStringSecurityDescriptorToSecurityDescriptorW(
                text.as_ptr(),
                1,
                &mut sd,
                null_mut(),
            ))?;
            let sd = Local(sd);
            let sa = SECURITY_ATTRIBUTES {
                nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: sd.0,
                bInheritHandle: 0,
            };
            check_bool(CreateDirectoryW(wide(dir).as_ptr(), &sa))
        }
    }

    pub fn check(path: &Path, need: Need) -> io::Result<()> {
        let me = my_sid()?;
        let trusted = |sid: &str| TRUSTED.contains(&sid) || sid == me;
        let (mut owner, mut dacl, mut sd) = (null_mut(), null_mut::<ACL>(), null_mut());
        // SAFETY: owner и dacl ведут внутрь sd, который живёт до конца функции.
        unsafe {
            let e = GetNamedSecurityInfoW(
                wide(path).as_ptr(),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                &mut owner,
                null_mut(),
                &mut dacl,
                null_mut(),
                &mut sd,
            );
            if e != 0 {
                return Err(io::Error::from_raw_os_error(e as i32));
            }
            let _sd = Local(sd);
            let owner = sid_text(owner)?;
            if !trusted(&owner) {
                return Err(invalid(format!("владелец {owner}")));
            }
            let Some(acl) = dacl.as_ref() else {
                return Err(invalid("прав нет вовсе, доступ у всех"));
            };
            let forbidden = match need {
                Need::NoAccess => ANY,
                Need::NoWrite => WRITE,
                Need::Ancestor => REPLACE,
            };
            for i in 0..u32::from(acl.AceCount) {
                let mut ace = null_mut();
                check_bool(GetAce(dacl, i, &mut ace))?;
                let ace = &*ace.cast::<ACCESS_ALLOWED_ACE>();
                const INHERIT_ONLY: u8 = 8;
                let inherit_only = ace.Header.AceFlags & INHERIT_ONLY != 0;
                match ace.Header.AceType {
                    // Запреты доступа не добавляют.
                    1 | 6 | 10 | 12 => continue,
                    0 | 9 => {}
                    t => return Err(invalid(format!("незнакомая запись прав {t}"))),
                }
                if ace.Mask & forbidden == 0 || inherit_only && need == Need::Ancestor {
                    continue;
                }
                let sid = sid_text((&raw const ace.SidStart).cast_mut().cast())?;
                // Песочнице приложения Windows такой записи мало: нужны ещё права её
                // пользователя, а он проверен отдельно.
                let sandbox = sid.starts_with("S-1-15-");
                if !(trusted(&sid) || sandbox || inherit_only && sid == CREATOR_OWNER) {
                    return Err(invalid(format!("права у {sid}")));
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    struct Temp(std::path::PathBuf);
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn created_dir_is_private() {
        let name = format!("homectl-access-{}", std::process::id());
        let t = Temp(std::env::temp_dir().join(name));
        let dir = t.0.join("a").join("b");
        create_dir(&dir, Access::Private).unwrap();
        create_dir(&dir, Access::Private).unwrap();
        fs::write(dir.join("f"), "x").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
                0o700
            );
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o770)).unwrap();
            let e = create_dir(&dir, Access::Private).unwrap_err().to_string();
            assert!(e.contains("770"), "{e}");
        }
        #[cfg(windows)]
        {
            let out = std::process::Command::new("icacls")
                .arg(&dir)
                .output()
                .unwrap();
            let text = String::from_utf8_lossy(&out.stdout).into_owned();
            // Три записи: SYSTEM, администраторы и сам пользователь, ничего унаследованного.
            assert_eq!(text.matches("(F)").count(), 3, "{text}");
            assert!(!text.contains("(I)"), "{text}");
        }
    }

    /// Проверка идёт только с повышенными правами, поэтому здесь зовётся напрямую.
    #[cfg(windows)]
    #[test]
    fn system_folders_pass_and_open_ones_do_not() {
        let env = |n: &str| std::path::PathBuf::from(std::env::var_os(n).unwrap());
        for dir in [env("ProgramFiles"), env("ProgramData"), env("LOCALAPPDATA")] {
            for p in dir.ancestors() {
                imp::check(p, Need::Ancestor).unwrap_or_else(|e| panic!("{p:?}: {e}"));
            }
        }
        imp::check(&env("ProgramFiles"), Need::NoWrite).unwrap();
        assert!(imp::check(&env("ProgramFiles"), Need::NoAccess).is_err());
        // Сюда может писать любой пользователь.
        assert!(imp::check(&env("ProgramData"), Need::NoWrite).is_err());
        let t = Temp(std::env::temp_dir().join(format!("homectl-acl-{}", std::process::id())));
        create_dir(&t.0, Access::Private).unwrap();
        imp::check(&t.0, Need::NoAccess).unwrap();
        let grant = ["/grant", "*S-1-5-11:(OI)(CI)M"];
        let icacls = std::process::Command::new("icacls")
            .arg(&t.0)
            .args(grant)
            .output();
        assert!(icacls.unwrap().status.success());
        for need in [Need::NoAccess, Need::NoWrite, Need::Ancestor] {
            assert!(imp::check(&t.0, need).is_err());
        }
    }
}
