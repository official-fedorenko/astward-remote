//! Для тестов агента и модулей: откуда программа Windows берёт библиотеки.
//! Подключается через `#[path]`, поэтому обходится без зависимостей.

use std::{
    collections::BTreeSet,
    ffi::{c_void, OsString},
    fs, io,
    os::windows::{ffi::OsStringExt, process::CommandExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

const LIST: &str = include_str!("dlls.txt");
const SYSTEM: &str = r"C:\Windows\System32";

/// Программа работает рядом с копиями системных библиотек, и ни одна копия не загружается.
/// `runs`: с какими аргументами запускать.
pub fn only_from_system32(program: &Path, runs: &[&[&str]]) {
    let known = known_dlls();
    let listed: BTreeSet<_> = LIST.lines().map(str::to_owned).collect();
    let direct = imports(program);
    assert!(!direct.is_empty());
    // Эти две загружены раньше любого поиска.
    let early = ["kernel32.dll", "ntdll.dll"];
    let mut needed: BTreeSet<_> = direct
        .iter()
        .filter(|n| !early.contains(&n.as_str()))
        .cloned()
        .collect();
    let mut todo: Vec<_> = direct.into_iter().filter(|n| !known.contains(n)).collect();
    while let Some(name) = todo.pop() {
        for n in imports(&Path::new(SYSTEM).join(&name)) {
            if !known.contains(&n) && needed.insert(n.clone()) {
                todo.push(n);
            }
        }
    }
    let forgotten: Vec<_> = needed.difference(&listed).collect();
    assert!(forgotten.is_empty(), "дописать в dlls.txt: {forgotten:?}");

    let dir = Temp::new();
    let copy = dir.0.join(program.file_name().unwrap());
    fs::copy(program, &copy).unwrap();
    let mut loaded = BTreeSet::new();
    for args in runs {
        for path in run(&copy, args) {
            loaded.insert(file_name(&path));
        }
    }
    let planted: BTreeSet<_> = loaded
        .union(&needed)
        .chain(&listed)
        .filter(|n| fs::copy(Path::new(SYSTEM).join(n), dir.0.join(n)).is_ok())
        .collect();
    assert!(planted.len() > needed.len() / 2, "{planted:?}");
    let own = file_name(&dir.0);
    for args in runs {
        let list = run(&copy, args);
        assert!(!list.is_empty());
        let foreign: Vec<_> = list
            .iter()
            .filter(|p| p.to_string_lossy().to_lowercase().contains(&own))
            .collect();
        assert!(foreign.is_empty(), "загружены из каталога: {foreign:?}");
    }
}

struct Temp(PathBuf);

impl Temp {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("homectl-dll-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        // Windows отпускает файл закончившегося процесса не сразу.
        for _ in 0..50 {
            if fs::remove_dir_all(&self.0).is_ok() {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

fn file_name(p: &Path) -> String {
    p.file_name()
        .unwrap()
        .to_string_lossy()
        .to_lowercase()
        .to_string()
}

/// Их система берёт из готового списка, а не ищет; то же и с их собственными библиотеками.
fn known_dlls() -> BTreeSet<String> {
    let out = Command::new(format!(r"{SYSTEM}\reg.exe"))
        .arg("query")
        .arg(r"HKLM\SYSTEM\CurrentControlSet\Control\Session Manager\KnownDLLs")
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout).to_lowercase();
    let names = text.split_whitespace().filter(|w| w.ends_with(".dll"));
    let mut known: BTreeSet<_> = names.map(str::to_owned).collect();
    known.extend(["ntdll.dll".into(), "kernelbase.dll".into()]);
    assert!(known.contains("kernel32.dll"));
    known
}

/// Имена из таблицы импорта PE32+, кроме наборов API: это не файлы.
fn imports(path: &Path) -> BTreeSet<String> {
    let Ok(d) = fs::read(path) else {
        return BTreeSet::new();
    };
    let u16_at = |i: usize| u16::from_le_bytes(d[i..i + 2].try_into().unwrap()) as usize;
    let u32_at = |i: usize| u32::from_le_bytes(d[i..i + 4].try_into().unwrap()) as usize;
    let pe = u32_at(60);
    let optional = pe + 24;
    assert_eq!(u16_at(optional), 0x20b, "{path:?}");
    let sections = optional + u16_at(pe + 20);
    let offset = |rva: usize| {
        (0..u16_at(pe + 6))
            .map(|i| sections + 40 * i)
            .find(|s| (u32_at(s + 12)..u32_at(s + 12) + u32_at(s + 16)).contains(&rva))
            .map(|s| rva - u32_at(s + 12) + u32_at(s + 20))
    };
    let mut names = BTreeSet::new();
    let mut at = offset(u32_at(optional + 120));
    while let Some(i) = at.filter(|i| u32_at(i + 12) != 0) {
        let name = offset(u32_at(i + 12)).unwrap();
        let end = d[name..].iter().position(|&b| b == 0).unwrap();
        names.insert(String::from_utf8_lossy(&d[name..name + end]).to_lowercase());
        at = Some(i + 20);
    }
    names.retain(|n| !n.starts_with("api-ms-") && !n.starts_with("ext-ms-"));
    names
}

/// `DEBUG_EVENT` для x64: код, процесс, поток и объединение в 160 байт.
#[repr(C)]
struct Event {
    code: u32,
    process: u32,
    thread: u32,
    data: [usize; 20],
}

#[link(name = "kernel32")]
extern "system" {
    fn WaitForDebugEvent(e: *mut Event, ms: u32) -> i32;
    fn ContinueDebugEvent(process: u32, thread: u32, status: u32) -> i32;
    fn GetFinalPathNameByHandleW(h: *mut c_void, buf: *mut u16, len: u32, flags: u32) -> u32;
    fn CloseHandle(h: *mut c_void) -> i32;
}

/// Все библиотеки, загруженные за время работы: о каждой система сообщает отладчику.
fn run(program: &Path, args: &[&str]) -> Vec<PathBuf> {
    const DEBUG_ONLY_THIS_PROCESS: u32 = 2;
    const CREATE_PROCESS: u32 = 3;
    const EXCEPTION: u32 = 1;
    const EXIT_PROCESS: u32 = 5;
    const LOAD_DLL: u32 = 6;
    const BREAKPOINT: u32 = 0x8000_0003;
    const DBG_CONTINUE: u32 = 0x0001_0002;
    const NOT_HANDLED: u32 = 0x8001_0001;
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(DEBUG_ONLY_THIS_PROCESS)
        .spawn()
        .unwrap();
    let mut out = Vec::new();
    let until = Instant::now() + Duration::from_secs(30);
    loop {
        let mut e = Event {
            code: 0,
            process: 0,
            thread: 0,
            data: [0; 20],
        };
        // SAFETY: размер структуры соответствует x64; описатели файлов закрываются один раз.
        unsafe {
            if WaitForDebugEvent(&mut e, 1000) == 0 {
                assert!(Instant::now() < until, "{}", io::Error::last_os_error());
                continue;
            }
            let file = e.data[0] as *mut c_void;
            let mut status = DBG_CONTINUE;
            match e.code {
                LOAD_DLL => {
                    let mut buf = [0u16; 1024];
                    let n = GetFinalPathNameByHandleW(file, buf.as_mut_ptr(), 1024, 0) as usize;
                    assert!(n > 0 && n < buf.len());
                    out.push(OsString::from_wide(&buf[..n]).into());
                    CloseHandle(file);
                }
                CREATE_PROCESS => {
                    CloseHandle(file);
                }
                EXCEPTION if e.data[0] as u32 != BREAKPOINT => status = NOT_HANDLED,
                _ => {}
            }
            ContinueDebugEvent(e.process, e.thread, status);
        }
        if e.code == EXIT_PROCESS {
            break;
        }
    }
    child.wait().unwrap();
    out
}
