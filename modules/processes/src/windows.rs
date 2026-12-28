use crate::{not_found, same_start, Process};
use homectl_module_sdk::Fail;
use std::{collections::HashMap, io, mem::offset_of, ptr};
use windows_sys::{
    Wdk::System::SystemInformation::{NtQuerySystemInformation, SystemProcessInformation},
    Win32::{
        Foundation::{
            CloseHandle, ERROR_ACCESS_DENIED, ERROR_INVALID_PARAMETER, FILETIME, HANDLE,
            STATUS_INFO_LENGTH_MISMATCH, UNICODE_STRING, WAIT_OBJECT_0,
        },
        Security::{
            GetLengthSid, GetTokenInformation, LookupAccountSidW, TokenUser, TOKEN_QUERY,
            TOKEN_USER,
        },
        System::Threading::{
            GetProcessTimes, OpenProcess, OpenProcessToken, TerminateProcess, WaitForSingleObject,
            PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
        },
    },
};

/// 0: бездействие, 4: System.
pub const LAST_SYSTEM_PID: u32 = 4;

/// Начало SYSTEM_PROCESS_INFORMATION. В windows-sys времена и ppid скрыты в `Reserved`,
/// но раскладка не менялась и одним вызовом даёт всё, в том числе по чужим процессам.
#[repr(C)]
struct Info {
    next: u32,
    threads: u32,
    reserved: [u64; 3],
    created: i64,
    user_time: i64,
    kernel_time: i64,
    name: UNICODE_STRING,
    priority: i32,
    pid: usize,
    ppid: usize,
    handles: u32,
    session: u32,
    key: usize,
    peak_virtual: usize,
    virtual_size: usize,
    faults: u32,
    peak_working_set: usize,
    working_set: usize,
}

const _: () = assert!(size_of::<usize>() != 8 || offset_of!(Info, working_set) == 0x90);

struct Handle(HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: дескриптор открыт нами и закрывается один раз.
        unsafe { CloseHandle(self.0) };
    }
}

fn open(pid: u32, access: u32) -> io::Result<Handle> {
    // SAFETY: обычный вызов, результат проверяется.
    let h = unsafe { OpenProcess(access, 0, pid) };
    if h.is_null() {
        return Err(io::Error::last_os_error());
    }
    Ok(Handle(h))
}

/// 100 нс с 1601 года в секунды Unix.
fn unix_seconds(t: i64) -> u64 {
    (t / 10_000_000 - 11_644_473_600).max(0) as u64
}

/// Вызывает `f` для каждого процесса; имя `None` у процесса бездействия.
fn each(mut f: impl FnMut(&Info, Option<String>)) -> io::Result<()> {
    let mut size = 512 * 1024usize;
    // Между вызовами процессов может прибавиться, поэтому с запасом и несколько попыток.
    let buf = 'ready: {
        for _ in 0..8 {
            // u64 даёт выравнивание, нужное ядру.
            let mut buf = vec![0u64; size.div_ceil(8)];
            let mut used = 0u32;
            // SAFETY: длина буфера передана верно.
            let status = unsafe {
                NtQuerySystemInformation(
                    SystemProcessInformation,
                    buf.as_mut_ptr().cast(),
                    (buf.len() * 8) as u32,
                    &mut used,
                )
            };
            if status == STATUS_INFO_LENGTH_MISMATCH {
                size = size.max(used as usize) + 256 * 1024;
                continue;
            }
            if status < 0 {
                return Err(io::Error::other(format!("NTSTATUS {status:#x}")));
            }
            break 'ready buf;
        }
        return Err(io::Error::other("список процессов растёт быстрее чтения"));
    };
    let base = buf.as_ptr().cast::<u8>();
    let mut at = 0usize;
    while at + size_of::<Info>() <= buf.len() * 8 {
        // SAFETY: запись целиком внутри буфера; read_unaligned не требует выравнивания.
        let info = unsafe { base.add(at).cast::<Info>().read_unaligned() };
        let name = (!info.name.Buffer.is_null()).then(|| {
            // SAFETY: ядро кладёт имя в этот же буфер, длина в байтах.
            let chars = unsafe {
                std::slice::from_raw_parts(info.name.Buffer, info.name.Length as usize / 2)
            };
            String::from_utf16_lossy(chars)
        });
        f(&info, name);
        if info.next == 0 {
            break;
        }
        at += info.next as usize;
    }
    Ok(())
}

pub fn list() -> Result<Vec<Process>, Fail> {
    let mut users = HashMap::new();
    let mut all = Vec::new();
    each(|info, name| {
        all.push(Process {
            pid: info.pid as u32,
            ppid: info.ppid as u32,
            name: name.unwrap_or_else(|| "System Idle Process".into()),
            memory: info.working_set as u64,
            cpu_ms: (info.user_time.saturating_add(info.kernel_time) / 10_000).max(0) as u64,
            started: unix_seconds(info.created),
            user: user(info.pid as u32, &mut users),
        })
    })?;
    Ok(all)
}

/// Владелец процесса, если хватает прав. Имена запоминаются: их поиск бывает медленным.
fn user(pid: u32, known: &mut HashMap<Vec<u8>, Option<String>>) -> Option<String> {
    let process = open(pid, PROCESS_QUERY_LIMITED_INFORMATION).ok()?;
    // u64 даёт выравнивание для TOKEN_USER; SID не длиннее 68 байт.
    let mut buf = [0u64; 32];
    // SAFETY: SID лежит внутри `buf`, который живёт до конца функции.
    unsafe {
        let mut token = ptr::null_mut();
        if OpenProcessToken(process.0, TOKEN_QUERY, &mut token) == 0 {
            return None;
        }
        let token = Handle(token);
        let mut len = 0;
        let size = size_of_val(&buf) as u32;
        if GetTokenInformation(token.0, TokenUser, buf.as_mut_ptr().cast(), size, &mut len) == 0 {
            return None;
        }
        let sid = (*buf.as_ptr().cast::<TOKEN_USER>()).User.Sid;
        let key = std::slice::from_raw_parts(sid.cast::<u8>(), GetLengthSid(sid) as usize);
        if let Some(name) = known.get(key) {
            return name.clone();
        }
        let (mut name, mut domain) = ([0u16; 257], [0u16; 257]);
        let (mut name_len, mut domain_len, mut kind) = (257, 257, 0);
        let found = LookupAccountSidW(
            ptr::null(),
            sid,
            name.as_mut_ptr(),
            &mut name_len,
            domain.as_mut_ptr(),
            &mut domain_len,
            &mut kind,
        ) != 0;
        let text = found.then(|| String::from_utf16_lossy(&name[..name_len as usize]));
        known.insert(key.to_vec(), text.clone());
        text
    }
}

pub fn parent() -> Option<u32> {
    let me = std::process::id() as usize;
    let mut found = None;
    each(|info, _| {
        if info.pid == me {
            found = Some(info.ppid as u32);
        }
    })
    .ok()?;
    found
}

/// Мягкого завершения чужого процесса в Windows нет, поэтому `force` ничего не меняет.
pub fn kill(pid: u32, started: Option<u64>, _force: bool) -> Result<bool, Fail> {
    let access = PROCESS_TERMINATE | PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION;
    let explain = |e: io::Error| match e.raw_os_error().map(|c| c as u32) {
        Some(ERROR_INVALID_PARAMETER) => not_found(pid),
        Some(ERROR_ACCESS_DENIED) => Fail::new("no_privilege", e.to_string()),
        _ => e.into(),
    };
    // Открытый дескриптор держит pid: проверка времени относится к тому же процессу.
    let process = open(pid, access).map_err(explain)?;
    let zero = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let (mut created, mut a, mut b, mut c) = (zero, zero, zero, zero);
    // SAFETY: дескриптор открыт с нужными правами, указатели на локальные переменные.
    unsafe {
        if GetProcessTimes(process.0, &mut created, &mut a, &mut b, &mut c) == 0 {
            return Err(io::Error::last_os_error().into());
        }
        let time = (i64::from(created.dwHighDateTime) << 32) | i64::from(created.dwLowDateTime);
        same_start(started, unix_seconds(time))?;
        if WaitForSingleObject(process.0, 0) == WAIT_OBJECT_0 {
            return Err(not_found(pid));
        }
        if TerminateProcess(process.0, 1) == 0 {
            return Err(explain(io::Error::last_os_error()));
        }
        Ok(WaitForSingleObject(process.0, 2000) == WAIT_OBJECT_0)
    }
}
