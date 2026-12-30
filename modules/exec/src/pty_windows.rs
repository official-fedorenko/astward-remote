//! ConPTY на Windows (10 версии 1809 и новее).

use crate::args::Place;
use std::{
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    fs::File,
    io,
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::PathBuf,
    ptr::{null, null_mut},
    sync::Mutex,
};
use windows_sys::Win32::{
    Foundation::HANDLE,
    System::{
        Console::{
            ClosePseudoConsole, CreatePseudoConsole, ResizePseudoConsole, SetConsoleCtrlHandler,
            COORD, HPCON,
        },
        Pipes::CreatePipe,
        Threading::{
            CreateProcessW, DeleteProcThreadAttributeList, GetExitCodeProcess,
            InitializeProcThreadAttributeList, UpdateProcThreadAttribute, WaitForSingleObject,
            CREATE_UNICODE_ENVIRONMENT, EXTENDED_STARTUPINFO_PRESENT, INFINITE,
            LPPROC_THREAD_ATTRIBUTE_LIST, PROCESS_INFORMATION, PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE,
            STARTF_USESTDHANDLES, STARTUPINFOEXW,
        },
    },
};

/// PSReadLine 2.0.0 через ConPTY иногда теряет заглавные русские буквы, пока им явно не назначен
/// обычный ввод. А Ctrl с буквой он при русской раскладке понимает как Ctrl с русской буквой той же
/// клавиши: Ctrl+C вместо отмены строки печатал «с». Русским сочетаниям назначается то же, что
/// английским. Выполняется после профиля пользователя, до первого приглашения.
const PREPARE: &str = "if(Get-Module PSReadLine){&{@(0x401)+(0x410..0x42F)|\
    %{Set-PSReadLineKeyHandler -Chord ([string][char]$_) -Function SelfInsert};\
    $h=@{};Get-PSReadLineKeyHandler -Bound|%{$h[$_.Key]=$_.Function};\
    $e='qwertyuiopasdfghjklzxcvbnm';$r='йцукенгшщзфывапролдячсмить';\
    0..25|%{$f=$h['Ctrl+'+$e[$_]];if($f){\
    try{Set-PSReadLineKeyHandler -Chord ('Ctrl+'+$r[$_]) -Function $f -EA Stop}catch{}}};\
    $Error.Clear()}}";

pub struct Pty(Mutex<Option<HPCON>>);

pub type Child = OwnedHandle;

fn check(ok: i32) -> io::Result<()> {
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn hresult(hr: i32) -> io::Result<()> {
    if hr < 0 {
        return Err(io::Error::other(format!("ConPTY: 0x{hr:08x}")));
    }
    Ok(())
}

/// Читающий и пишущий концы.
fn pipe() -> io::Result<(OwnedHandle, OwnedHandle)> {
    let (mut r, mut w) = (null_mut(), null_mut());
    // SAFETY: при успехе оба дескриптора наши.
    unsafe {
        check(CreatePipe(&mut r, &mut w, null(), 0))?;
        Ok((
            OwnedHandle::from_raw_handle(r),
            OwnedHandle::from_raw_handle(w),
        ))
    }
}

fn wide(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain([0]).collect()
}

/// Блок окружения: `ИМЯ=значение\0...\0`, имена без учёта регистра и по порядку.
fn environment(extra: &[(String, String)]) -> Vec<u16> {
    let mut all: BTreeMap<String, (OsString, OsString)> = BTreeMap::new();
    let extra = extra.iter().map(|(k, v)| (k.into(), v.into()));
    for (k, v) in std::env::vars_os().chain(extra) {
        all.insert(k.to_string_lossy().to_uppercase(), (k, v));
    }
    let mut block = Vec::new();
    for (k, v) in all.values() {
        block.extend(k.encode_wide());
        block.push(u16::from(b'='));
        block.extend(v.encode_wide());
        block.push(0);
    }
    block.push(0);
    block
}

fn coord(cols: u16, rows: u16) -> COORD {
    COORD {
        X: cols as i16,
        Y: rows as i16,
    }
}

/// Список из одного атрибута; память выровнена под указатели.
struct Attributes(Vec<usize>);

impl Attributes {
    fn new(console: HPCON) -> io::Result<Self> {
        let mut size = 0;
        // SAFETY: первый вызов только сообщает размер; дальше буфер не меньше него.
        unsafe {
            InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut size);
            let mut a = Self(vec![0; size.div_ceil(size_of::<usize>())]);
            check(InitializeProcThreadAttributeList(a.list(), 1, 0, &mut size))?;
            check(UpdateProcThreadAttribute(
                a.list(),
                0,
                PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
                // Сам описатель, а не указатель на него: так устроен этот атрибут.
                console as *const _,
                size_of::<HPCON>(),
                null_mut(),
                null(),
            ))?;
            Ok(a)
        }
    }

    fn list(&mut self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        self.0.as_mut_ptr().cast()
    }
}

impl Drop for Attributes {
    fn drop(&mut self) {
        // SAFETY: список создан в `new`.
        unsafe { DeleteProcThreadAttributeList(self.list()) };
    }
}

impl Pty {
    pub fn open(cols: u16, rows: u16, place: &Place) -> io::Result<(Self, File, File, Child)> {
        let (input_read, input_write) = pipe()?;
        let (output_read, output_write) = pipe()?;
        let mut console: HPCON = 0;
        // SAFETY: дескрипторы живы; после вызова их копии держит сама консоль.
        unsafe {
            hresult(CreatePseudoConsole(
                coord(cols, rows),
                input_read.as_raw_handle(),
                output_write.as_raw_handle(),
                0,
                &mut console,
            ))?;
        }
        let pty = Self(Mutex::new(Some(console)));
        drop((input_read, output_write));
        let child = start(console, place)?;
        Ok((pty, File::from(output_read), File::from(input_write), child))
    }

    pub fn wait(&self, child: Child) -> i32 {
        let mut code = 0;
        // SAFETY: дескриптор процесса наш.
        unsafe {
            WaitForSingleObject(child.as_raw_handle(), INFINITE);
            GetExitCodeProcess(child.as_raw_handle(), &mut code);
        }
        code as i32
    }

    pub fn resize(&self, cols: u16, rows: u16) {
        let console = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(c) = *console {
            // SAFETY: консоль ещё не закрыта, замок это гарантирует.
            unsafe { ResizePseudoConsole(c, coord(cols, rows)) };
        }
    }

    /// Конца ввода у консоли Windows нет; ближайшее по смыслу: закрыть терминал.
    pub fn end_input(&self, _: &mut File) {
        self.close();
    }

    /// Завершает всех, кто подключён к консоли, и дописывает остаток вывода.
    /// До Windows 11 24H2 ждёт, пока вывод прочтут, поэтому читатель работает параллельно.
    pub fn close(&self) {
        let console = self.0.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(c) = console {
            // SAFETY: `take` не даёт закрыть дважды.
            unsafe { ClosePseudoConsole(c) };
        }
    }

    /// Остальное дерево убивает задание агента сразу после `done`.
    pub fn hangup(&self) {}
}

fn start(console: HPCON, place: &Place) -> io::Result<OwnedHandle> {
    let root = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
    let exe = PathBuf::from(root).join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
    let app = wide(exe.as_os_str());
    let line = format!("powershell.exe -NoLogo -NoExit -Command \"{PREPARE}\"");
    let mut line = wide(line.as_ref());
    let env = environment(&place.env);
    let cwd = place.cwd.as_ref().map(|d| wide(d.as_os_str()));
    let mut attributes = Attributes::new(console)?;
    // SAFETY: все строки и список атрибутов живут до конца вызова, структуры допускают нули.
    unsafe {
        // Запрет Ctrl+C наследуется от того, кто запустил агента: снять до запуска оболочки.
        SetConsoleCtrlHandler(None, 0);
        let mut si: STARTUPINFOEXW = std::mem::zeroed();
        si.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
        // Пустые дескрипторы: иначе оболочка возьмёт каналы модуля вместо консоли.
        si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        si.lpAttributeList = attributes.list();
        let mut pi: PROCESS_INFORMATION = std::mem::zeroed();
        check(CreateProcessW(
            app.as_ptr(),
            line.as_mut_ptr(),
            null(),
            null(),
            0,
            EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT,
            env.as_ptr().cast(),
            cwd.as_ref().map_or(null(), |d| d.as_ptr()),
            &si.StartupInfo,
            &mut pi,
        ))?;
        drop(OwnedHandle::from_raw_handle(pi.hThread as HANDLE));
        Ok(OwnedHandle::from_raw_handle(pi.hProcess))
    }
}
