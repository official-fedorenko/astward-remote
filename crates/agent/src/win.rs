//! Общие мелочи Windows API.

use crate::invalid;
use std::{
    ffi::{OsStr, OsString},
    fs::File,
    io,
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Path, PathBuf},
    sync::OnceLock,
};
use windows_sys::{
    core::PWSTR,
    Win32::{
        Foundation::{LocalFree, WAIT_TIMEOUT},
        Security::{
            Authorization::ConvertSidToStringSidW, GetTokenInformation, TokenUser, PSID,
            TOKEN_QUERY, TOKEN_USER,
        },
        Storage::FileSystem::{
            GetFileType, GetFinalPathNameByHandleW, FILE_TYPE_DISK, FILE_TYPE_PIPE,
            FILE_TYPE_UNKNOWN,
        },
        System::{
            Com::{CoInitializeEx, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE},
            Console::{
                AllocConsole, AttachConsole, FreeConsole, GetStdHandle, SetStdHandle,
                ATTACH_PARENT_PROCESS, STD_ERROR_HANDLE, STD_HANDLE, STD_INPUT_HANDLE,
                STD_OUTPUT_HANDLE,
            },
            ProcessStatus::K32EnumProcesses,
            Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ},
            Threading::{
                GetCurrentProcess, GetExitCodeProcess, GetProcessId, OpenProcess, OpenProcessToken,
                QueryFullProcessImageNameW, TerminateProcess, WaitForSingleObject, INFINITE,
                PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
            },
        },
        UI::Shell::{
            ShellExecuteExW, SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS,
            SHELLEXECUTEINFOW,
        },
    },
};

/// Ввод идёт из файла или канала, то есть программу запустила другая программа.
pub fn is_input_redirected() -> bool {
    // SAFETY: без указателей. Проводник может оставить здесь посторонний описатель, и у него
    // тип неизвестен.
    let kind = unsafe { GetFileType(GetStdHandle(STD_INPUT_HANDLE)) };
    kind == FILE_TYPE_DISK || kind == FILE_TYPE_PIPE
}

/// Ввода нет совсем: так программу запускают Проводник и оболочки, которые её не ждут.
pub fn has_no_input() -> bool {
    // SAFETY: без указателей.
    unsafe { GetFileType(GetStdHandle(STD_INPUT_HANDLE)) == FILE_TYPE_UNKNOWN }
}

/// Программа собрана без своей консоли, чтобы она не мелькала при двойном щелчке. Командная
/// строка печатает в консоль того, кто её запустил. Перенаправленный вывод не трогается.
pub fn attach_console() {
    // SAFETY: без указателей; нет консоли у родителя, значит, печатать некуда.
    unsafe {
        if AttachConsole(ATTACH_PARENT_PROCESS) != 0 {
            use_console(false);
        }
    }
}

/// Отдельная консоль для разговора: ввод из чужой делила бы с нами оболочка.
pub fn open_console() {
    // SAFETY: без указателей.
    unsafe {
        FreeConsole();
        if AllocConsole() != 0 {
            use_console(true);
        }
    }
}

unsafe fn use_console(all: bool) {
    let std: [(STD_HANDLE, &str); 3] = [
        (STD_INPUT_HANDLE, "CONIN$"),
        (STD_OUTPUT_HANDLE, "CONOUT$"),
        (STD_ERROR_HANDLE, "CONOUT$"),
    ];
    for (id, name) in std {
        let is_given = GetFileType(GetStdHandle(id)) != FILE_TYPE_UNKNOWN;
        if !all && (is_given || id == STD_INPUT_HANDLE) {
            continue;
        }
        if let Ok(f) = File::options().read(true).write(true).open(name) {
            // Остаётся открытым до конца работы.
            SetStdHandle(id, std::os::windows::io::IntoRawHandle::into_raw_handle(f));
        }
    }
}

/// Программа с правами администратора.
pub struct Elevated(OwnedHandle);

impl Elevated {
    pub fn pid(&self) -> u32 {
        // SAFETY: описатель процесса наш.
        unsafe { GetProcessId(self.0.as_raw_handle()) }
    }

    /// Закончилась ли за `ms`.
    pub fn wait(&self, ms: u32) -> bool {
        // SAFETY: описатель процесса наш.
        unsafe { WaitForSingleObject(self.0.as_raw_handle(), ms) != WAIT_TIMEOUT }
    }

    /// Ждёт конца и отдаёт код выхода.
    pub fn finish(self) -> io::Result<u32> {
        self.wait(INFINITE);
        let mut code = 0;
        // SAFETY: описатель процесса наш.
        check_bool(unsafe { GetExitCodeProcess(self.0.as_raw_handle(), &mut code) })?;
        Ok(code)
    }
}

/// Замена запросу Windows в проверках: ответ человека. Программа запускается без новых прав.
pub static FAKE_CONSENT: OnceLock<fn() -> bool> = OnceLock::new();

/// Запускает `exe` с теми же аргументами и `extra`, но от администратора. Вызвавший ждёт её конца:
/// пока он держит файл открытым, подменить его между запросом прав и запуском нельзя.
/// `None`: человек не согласился.
pub fn run_elevated(exe: &Path, extra: &[&str]) -> io::Result<Option<Elevated>> {
    const ERROR_CANCELLED: i32 = 1223;
    const SHOW_NORMAL: i32 = 1;
    let args = std::env::args_os().skip(1);
    let args = wide(join(args.chain(extra.iter().map(Into::into))));
    let verb = match FAKE_CONSENT.get() {
        Some(ask) if !ask() => return Ok(None),
        Some(_) => "open",
        None => "runas",
    };
    let (exe, verb) = (wide(exe), wide(verb));
    // SAFETY: структура допускает нули, строки живут до конца вызова, описатель процесса наш.
    unsafe {
        CoInitializeEx(
            std::ptr::null(),
            (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32,
        );
        let mut e: SHELLEXECUTEINFOW = std::mem::zeroed();
        e.cbSize = size_of::<SHELLEXECUTEINFOW>() as u32;
        e.fMask = SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI | SEE_MASK_NOCLOSEPROCESS;
        e.hwnd = crate::window::owner();
        e.lpVerb = verb.as_ptr();
        e.lpFile = exe.as_ptr();
        e.lpParameters = args.as_ptr();
        e.nShow = SHOW_NORMAL;
        match check_bool(ShellExecuteExW(&mut e)) {
            Err(e) if e.raw_os_error() == Some(ERROR_CANCELLED) => return Ok(None),
            r => r?,
        }
        if e.hProcess.is_null() {
            return Err(io::Error::other("процесс не создан"));
        }
        Ok(Some(Elevated(OwnedHandle::from_raw_handle(e.hProcess))))
    }
}

/// Путь открытого файла без ссылок по дороге.
pub fn final_path(f: &File) -> Option<PathBuf> {
    let mut buf = [0u16; 1024];
    // SAFETY: длина буфера передана.
    let n = unsafe {
        GetFinalPathNameByHandleW(f.as_raw_handle(), buf.as_mut_ptr(), buf.len() as u32, 0)
    } as usize;
    let path = String::from_utf16(buf.get(..n).filter(|p| !p.is_empty())?).ok()?;
    // Запуск от администратора вид `\\?\` не понимает.
    let path = path.strip_prefix(r"\\?\")?;
    let path = match path.strip_prefix(r"UNC\") {
        Some(share) => format!(r"\\{share}"),
        None => path.to_owned(),
    };
    (path.len() < 260).then(|| path.into())
}

/// Каталог профиля из системного реестра. SID пришёл аргументом, поэтому путь оттуда не берётся.
pub fn profile_dir(sid: &str) -> Option<PathBuf> {
    let good = |c: char| c.is_ascii_digit() || c == '-';
    if sid.len() > 184 || !sid.strip_prefix("S-1-")?.chars().all(good) {
        return None;
    }
    let key = format!(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\ProfileList\{sid}");
    let mut buf = [0u16; 1024];
    let mut size = size_of_val(&buf) as u32;
    // SAFETY: размер буфера в байтах передан.
    let e = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            wide(key).as_ptr(),
            wide("ProfileImagePath").as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            buf.as_mut_ptr().cast(),
            &mut size,
        )
    };
    let end = buf.iter().position(|&c| c == 0)?;
    (e == 0 && end > 0).then(|| OsString::from_wide(&buf[..end]).into())
}

/// Завершает программы, запущенные из этого каталога. Чьи они, решает полный путь файла, а не
/// имя. Описатель один на проверку и завершение, поэтому номер процесса смениться не может.
pub fn stop_inside(dir: &Path) {
    let Ok(dir) = std::fs::canonicalize(dir) else {
        return;
    };
    let dir = dir.to_string_lossy().to_lowercase();
    let dir = dir.strip_prefix(r"\\?\").unwrap_or(&dir).to_owned() + r"\";
    let mut pids = [0u32; 8192];
    let mut size = 0;
    // SAFETY: размер буфера в байтах передан.
    if unsafe { K32EnumProcesses(pids.as_mut_ptr(), size_of_val(&pids) as u32, &mut size) } == 0 {
        return;
    }
    let me = std::process::id();
    for &pid in &pids[..size as usize / size_of::<u32>()] {
        const ACCESS: u32 =
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE | PROCESS_SYNCHRONIZE;
        if pid == 0 || pid == me {
            continue;
        }
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        // SAFETY: описатель наш, длина буфера передана.
        unsafe {
            let raw = OpenProcess(ACCESS, 0, pid);
            if raw.is_null() {
                continue;
            }
            let process = OwnedHandle::from_raw_handle(raw);
            let raw = process.as_raw_handle();
            if QueryFullProcessImageNameW(raw, 0, buf.as_mut_ptr(), &mut len) == 0 {
                continue;
            }
            let path = String::from_utf16_lossy(&buf[..len as usize]).to_lowercase();
            if path.starts_with(&dir) && TerminateProcess(raw, 1) != 0 {
                WaitForSingleObject(raw, 1000);
            }
        }
    }
}

/// Командная строка по правилам `CommandLineToArgvW`.
fn join(args: impl Iterator<Item = OsString>) -> String {
    let mut line = String::new();
    for arg in args {
        if !line.is_empty() {
            line.push(' ');
        }
        line.push('"');
        let mut slashes = 0;
        for c in arg.to_string_lossy().chars() {
            // Перед кавычкой каждая обратная черта удваивается.
            if c == '"' {
                line.extend(std::iter::repeat_n('\\', slashes + 1));
            }
            slashes = if c == '\\' { slashes + 1 } else { 0 };
            line.push(c);
        }
        line.extend(std::iter::repeat_n('\\', slashes));
        line.push('"');
    }
    line
}

pub fn wide(s: impl AsRef<OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain([0]).collect()
}

pub fn check_bool(ok: i32) -> io::Result<()> {
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Память, которую освобождает `LocalFree`.
pub struct Local(pub *mut std::ffi::c_void);

impl Drop for Local {
    fn drop(&mut self) {
        // SAFETY: указатель получен от API, которое велит звать LocalFree.
        unsafe { LocalFree(self.0) };
    }
}

/// # Safety
/// `sid` указывает на верный SID.
pub unsafe fn sid_text(sid: PSID) -> io::Result<String> {
    let mut text: PWSTR = std::ptr::null_mut();
    check_bool(ConvertSidToStringSidW(sid, &mut text))?;
    let _free = Local(text.cast());
    let len = (0..200).take_while(|&i| *text.add(i) != 0).count();
    Ok(String::from_utf16_lossy(std::slice::from_raw_parts(
        text, len,
    )))
}

pub fn own_token(access: u32) -> io::Result<OwnedHandle> {
    let mut token = std::ptr::null_mut();
    // SAFETY: при успехе токен наш.
    unsafe {
        check_bool(OpenProcessToken(GetCurrentProcess(), access, &mut token))?;
        Ok(OwnedHandle::from_raw_handle(token))
    }
}

pub fn my_sid() -> io::Result<String> {
    let token = own_token(TOKEN_QUERY)?;
    let mut buf = [0u64; 32];
    let mut got = 0;
    // SAFETY: буфер выровнен и больше наибольшего TOKEN_USER; SID лежит в нём же.
    unsafe {
        check_bool(GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            buf.as_mut_ptr().cast(),
            size_of_val(&buf) as u32,
            &mut got,
        ))?;
        if (got as usize) < size_of::<TOKEN_USER>() {
            return Err(invalid("TokenUser"));
        }
        sid_text((*buf.as_ptr().cast::<TOKEN_USER>()).User.Sid)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::UI::Shell::CommandLineToArgvW;

    #[test]
    fn profile_comes_from_the_registry() {
        let home = profile_dir(&my_sid().unwrap()).unwrap();
        assert!(home.is_dir(), "{home:?}");
        for bad in ["", "S-1-", r"S-1-5\..\x", "x", "S-1-5-21-0"] {
            assert_eq!(profile_dir(bad), None, "{bad}");
        }
    }

    #[test]
    fn arguments_survive_the_command_line() {
        let args = [
            "--install-dir",
            r"C:\Мои файлы\x\",
            r#"a"b\"c"#,
            "",
            r"\\s\",
        ];
        let line = wide(format!("x {}", join(args.iter().map(Into::into))));
        let mut n = 0;
        // SAFETY: строка завершена нулём, список освобождается `Local`.
        unsafe {
            let list = CommandLineToArgvW(line.as_ptr(), &mut n);
            let _free = Local(list.cast());
            assert_eq!(n as usize, args.len() + 1);
            for (i, want) in args.iter().enumerate() {
                let p = *list.add(i + 1);
                let len = (0..).take_while(|&k| *p.add(k) != 0).count();
                let got = String::from_utf16(std::slice::from_raw_parts(p, len)).unwrap();
                assert_eq!(got, *want);
            }
        }
    }
}
