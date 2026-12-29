use crate::{
    invalid, log,
    place::{Place, DEFAULT_NAME},
    runner::Stopper,
    setup::{self, End},
    state::Data,
    win::{check_bool, wide},
    PRODUCT,
};
use homectl_manifest::sha256_hex;
use std::{
    env,
    ffi::{c_void, OsString},
    fs, io,
    os::windows::{
        ffi::OsStringExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    ptr::{null, null_mut},
    sync::{
        atomic::{AtomicPtr, Ordering},
        OnceLock,
    },
    thread,
    time::{Duration, Instant},
};
use windows_sys::{
    core::{GUID, PWSTR},
    Win32::{
        Foundation::INVALID_HANDLE_VALUE,
        Storage::FileSystem::{CommitTransaction, CreateTransaction, MoveFileTransactedW},
        System::{
            Com::CoTaskMemFree,
            Registry::{
                RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegQueryValueExW, RegSetValueExW,
                HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, REG_SZ,
            },
            Services::*,
            SystemInformation::GetSystemDirectoryW,
            Threading::{
                CreateEventW, CreateProcessW, OpenEventW, SetEvent, WaitForSingleObject,
                CREATE_NO_WINDOW, DETACHED_PROCESS, EVENT_MODIFY_STATE, INFINITE,
                PROCESS_INFORMATION, STARTUPINFOW,
            },
        },
        UI::Shell::{FOLDERID_ProgramData, FOLDERID_ProgramFiles, SHGetKnownFolderPath},
    },
};

const STOP: Duration = Duration::from_secs(20);
const ERROR_SERVICE_DOES_NOT_EXIST: i32 = 1060;
const ERROR_SERVICE_NOT_ACTIVE: i32 = 1062;
const ERROR_SERVICE_ALREADY_RUNNING: i32 = 1056;
const ERROR_SERVICE_MARKED_FOR_DELETE: i32 = 1072;
/// С таким кодом служба выходит, чтобы система запустила новую программу.
const ERROR_RESTART_APPLICATION: u32 = 1467;

/// Не из переменных окружения: их пользователь меняет и для своих повышенных программ.
fn known_folder(id: &GUID) -> io::Result<PathBuf> {
    let mut p: PWSTR = null_mut();
    // SAFETY: строка завершена нулём и освобождается после копирования.
    unsafe {
        let hr = SHGetKnownFolderPath(id, 0, null_mut(), &mut p);
        let len = if hr < 0 { 0 } else { len(p) };
        let path = (hr >= 0).then(|| OsString::from_wide(std::slice::from_raw_parts(p, len)));
        CoTaskMemFree(p.cast());
        path.map(PathBuf::from)
            .ok_or_else(|| invalid("системный каталог неизвестен"))
    }
}

pub fn system_dirs(name: &str) -> io::Result<(PathBuf, PathBuf)> {
    Ok((
        known_folder(&FOLDERID_ProgramFiles)?.join(name),
        known_folder(&FOLDERID_ProgramData)?.join(name),
    ))
}

fn system32() -> PathBuf {
    let mut buf = [0u16; 260];
    // SAFETY: длина буфера передана.
    let n = unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
    if n == 0 || n >= buf.len() {
        return r"C:\Windows\System32".into();
    }
    OsString::from_wide(&buf[..n]).into()
}

/// На Windows это токен активного сеанса, имя не нужно.
pub fn default_user() -> Option<String> {
    None
}

pub fn hint(_: &Place) -> Option<String> {
    None
}

fn command_line(place: &Place, mode: &str) -> String {
    format!("\"{}\" {mode}", place.exe().display())
}

// --- Служба ---

struct Sc(SC_HANDLE);

impl Drop for Sc {
    fn drop(&mut self) {
        // SAFETY: описатель открыт нами.
        unsafe { CloseServiceHandle(self.0) };
    }
}

fn sc(h: SC_HANDLE) -> io::Result<Sc> {
    if h.is_null() {
        return Err(io::Error::last_os_error());
    }
    Ok(Sc(h))
}

fn manager(access: u32) -> io::Result<Sc> {
    // SAFETY: без указателей.
    sc(unsafe { OpenSCManagerW(null(), null(), access) })
}

/// `None`: такой службы нет.
fn open(place: &Place, access: u32) -> io::Result<Option<Sc>> {
    let m = manager(SC_MANAGER_CONNECT)?;
    // SAFETY: строка завершена нулём.
    match sc(unsafe { OpenServiceW(m.0, wide(&place.name).as_ptr(), access) }) {
        Ok(s) => Ok(Some(s)),
        Err(e) if e.raw_os_error() == Some(ERROR_SERVICE_DOES_NOT_EXIST) => Ok(None),
        Err(e) => Err(e),
    }
}

fn current(s: &Sc) -> io::Result<u32> {
    // SAFETY: структура допускает нули.
    unsafe {
        let mut st: SERVICE_STATUS = std::mem::zeroed();
        check_bool(QueryServiceStatus(s.0, &mut st))?;
        Ok(st.dwCurrentState)
    }
}

fn wait_state(s: &Sc, wanted: u32) -> io::Result<()> {
    let until = Instant::now() + STOP;
    while current(s)? != wanted {
        if Instant::now() > until {
            return Err(io::Error::other("служба не отвечает"));
        }
        thread::sleep(Duration::from_millis(50));
    }
    Ok(())
}

pub fn exists(place: &Place) -> io::Result<bool> {
    if place.service {
        return Ok(open(place, SERVICE_QUERY_STATUS)?.is_some());
    }
    Ok(run_value(&place.name)?.is_some())
}

/// Ведёт ли автозапуск с этим именем на нашу программу. Нет его совсем: чужого тоже нет.
pub fn is_ours(place: &Place) -> io::Result<bool> {
    let (line, mode) = if place.service {
        let Some(s) = open(place, SERVICE_QUERY_CONFIG)? else {
            return Ok(true);
        };
        (service_line(&s)?, "-service")
    } else {
        let Some(line) = run_value(&place.name)? else {
            return Ok(true);
        };
        (line, "-background")
    };
    Ok(line.to_lowercase() == command_line(place, mode).to_lowercase())
}

fn service_line(s: &Sc) -> io::Result<String> {
    // Предел Windows для этой структуры; выравнивание под указатели.
    let mut buf = [0usize; 1024];
    let mut need = 0;
    // SAFETY: размер буфера передан, строка лежит в нём и завершена нулём.
    unsafe {
        let c = buf.as_mut_ptr().cast::<QUERY_SERVICE_CONFIGW>();
        check_bool(QueryServiceConfigW(
            s.0,
            c,
            size_of_val(&buf) as u32,
            &mut need,
        ))?;
        Ok(text(std::slice::from_raw_parts(
            (*c).lpBinaryPathName,
            len((*c).lpBinaryPathName),
        )))
    }
}

/// # Safety
/// Строка завершена нулём.
unsafe fn len(p: *const u16) -> usize {
    (0..).take_while(|&i| *p.add(i) != 0).count()
}

fn text(s: &[u16]) -> String {
    OsString::from_wide(s).to_string_lossy().into_owned()
}

pub fn enable(place: &Place) -> io::Result<()> {
    if !place.service {
        return set_run_value(&place.name, &command_line(place, "-background"));
    }
    if open(place, SERVICE_QUERY_STATUS)?.is_some() {
        return Ok(());
    }
    let m = manager(SC_MANAGER_CREATE_SERVICE)?;
    let name = wide(&place.name);
    // Видимые имена служб тоже не должны повторяться.
    let title = wide(if place.name == DEFAULT_NAME {
        PRODUCT.into()
    } else {
        format!("{PRODUCT} ({})", place.name)
    });
    let line = wide(command_line(place, "-service"));
    let mut about =
        wide("Astward Remote: удалённое управление этим компьютером с сервера владельца.");
    // SAFETY: строки и структуры живут до конца вызовов.
    unsafe {
        let s = sc(CreateServiceW(
            m.0,
            name.as_ptr(),
            title.as_ptr(),
            SERVICE_ALL_ACCESS,
            SERVICE_WIN32_OWN_PROCESS,
            SERVICE_AUTO_START,
            SERVICE_ERROR_NORMAL,
            line.as_ptr(),
            null(),
            null_mut(),
            null(),
            null(),
            null(),
        ))?;
        let d = SERVICE_DESCRIPTIONW {
            lpDescription: about.as_mut_ptr(),
        };
        check_bool(ChangeServiceConfig2W(
            s.0,
            SERVICE_CONFIG_DESCRIPTION,
            (&raw const d).cast(),
        ))?;
        // Последнее действие повторяется без конца, счётчик сбрасывается через час.
        let mut actions = [1000, 5000, 30_000].map(|delay| SC_ACTION {
            Type: SC_ACTION_RESTART,
            Delay: delay,
        });
        let f = SERVICE_FAILURE_ACTIONSW {
            dwResetPeriod: 3600,
            lpRebootMsg: null_mut(),
            lpCommand: null_mut(),
            cActions: actions.len() as u32,
            lpsaActions: actions.as_mut_ptr(),
        };
        check_bool(ChangeServiceConfig2W(
            s.0,
            SERVICE_CONFIG_FAILURE_ACTIONS,
            (&raw const f).cast(),
        ))?;
        // Перезапускать и после выхода с ошибкой, а не только после падения.
        let flag = SERVICE_FAILURE_ACTIONS_FLAG {
            fFailureActionsOnNonCrashFailures: 1,
        };
        check_bool(ChangeServiceConfig2W(
            s.0,
            SERVICE_CONFIG_FAILURE_ACTIONS_FLAG,
            (&raw const flag).cast(),
        ))
    }
}

pub fn start(place: &Place) -> io::Result<()> {
    if !place.service {
        return start_background(place);
    }
    let Some(s) = open(place, SERVICE_START | SERVICE_QUERY_STATUS)? else {
        return Err(io::Error::from_raw_os_error(ERROR_SERVICE_DOES_NOT_EXIST));
    };
    // SAFETY: без аргументов службы.
    match check_bool(unsafe { StartServiceW(s.0, 0, null()) }) {
        Err(e) if e.raw_os_error() != Some(ERROR_SERVICE_ALREADY_RUNNING) => Err(e),
        _ => wait_state(&s, SERVICE_RUNNING),
    }
}

/// Не `Command`: он передаёт все наследуемые описатели, а среди них бывает канал оболочки.
/// Агент держал бы его открытым, и читающий вывод установки ждал бы вечно.
fn start_background(place: &Place) -> io::Result<()> {
    let exe = wide(place.exe());
    let mut line = wide(command_line(place, "-background"));
    let dir = wide(system32());
    // SAFETY: структуры допускают нули, строки живут до конца вызова, описатели наши.
    unsafe {
        let mut si: STARTUPINFOW = std::mem::zeroed();
        si.cb = size_of::<STARTUPINFOW>() as u32;
        let mut pi: PROCESS_INFORMATION = std::mem::zeroed();
        check_bool(CreateProcessW(
            exe.as_ptr(),
            line.as_mut_ptr(),
            null(),
            null(),
            0,
            DETACHED_PROCESS,
            null(),
            dir.as_ptr(),
            &si,
            &mut pi,
        ))?;
        for h in [pi.hThread, pi.hProcess] {
            drop(OwnedHandle::from_raw_handle(h));
        }
    }
    Ok(())
}

/// Автозапуск пользователя только получает сигнал; его конец виден по блокировке данных.
pub fn stop(place: &Place) -> io::Result<()> {
    if !place.service {
        let name = wide(event_name(&place.data));
        // SAFETY: описатель закрывается сам; события нет, значит нет и агента.
        unsafe {
            let h = OpenEventW(EVENT_MODIFY_STATE, 0, name.as_ptr());
            if !h.is_null() {
                let h = OwnedHandle::from_raw_handle(h);
                check_bool(SetEvent(h.as_raw_handle()))?;
            }
        }
        return Ok(());
    }
    let Some(s) = open(place, SERVICE_STOP | SERVICE_QUERY_STATUS)? else {
        return Ok(());
    };
    // SAFETY: структура допускает нули.
    let r = unsafe {
        let mut st: SERVICE_STATUS = std::mem::zeroed();
        check_bool(ControlService(s.0, SERVICE_CONTROL_STOP, &mut st))
    };
    match r {
        Err(e) if e.raw_os_error() == Some(ERROR_SERVICE_NOT_ACTIVE) => Ok(()),
        Err(e) => Err(e),
        Ok(()) => wait_state(&s, SERVICE_STOPPED),
    }
}

/// Работающая служба исчезнет, как только остановится.
pub fn disable(place: &Place) -> io::Result<()> {
    if !place.service {
        return delete_run_value(&place.name);
    }
    // DELETE из стандартных прав.
    let Some(s) = open(place, 0x0001_0000)? else {
        return Ok(());
    };
    // SAFETY: описатель открыт с нужным правом.
    match check_bool(unsafe { DeleteService(s.0) }) {
        Err(e) if e.raw_os_error() != Some(ERROR_SERVICE_MARKED_FOR_DELETE) => Err(e),
        _ => Ok(()),
    }
}

pub fn state(place: &Place) -> String {
    if !place.service {
        return match run_value(&place.name) {
            Ok(Some(_)) => "включён".into(),
            Ok(None) => "нет в реестре".into(),
            Err(e) => e.to_string(),
        };
    }
    match open(place, SERVICE_QUERY_STATUS).and_then(|s| s.as_ref().map(current).transpose()) {
        Ok(None) => "не зарегистрирована".into(),
        Ok(Some(SERVICE_RUNNING)) => "работает".into(),
        Ok(Some(SERVICE_STOPPED)) => "остановлена".into(),
        Ok(Some(n)) => format!("переходное состояние {n}"),
        Err(e) => e.to_string(),
    }
}

/// Не остановлена ли служба. Неизвестно: `true`.
pub fn is_active(place: &Place) -> bool {
    let state = open(place, SERVICE_QUERY_STATUS).and_then(|s| s.as_ref().map(current).transpose());
    !matches!(state, Ok(Some(SERVICE_STOPPED)))
}

static PLACE: OnceLock<Place> = OnceLock::new();
static STOPPER: OnceLock<Stopper> = OnceLock::new();
static HANDLE: AtomicPtr<c_void> = AtomicPtr::new(null_mut());

/// Вызывается диспетчером служб; из консоли вернёт ошибку.
pub fn run_service(place: Place) -> io::Result<()> {
    let mut name = wide(&place.name);
    let _ = PLACE.set(place);
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: name.as_mut_ptr(),
            lpServiceProc: Some(service_main),
        },
        SERVICE_TABLE_ENTRYW {
            lpServiceName: null_mut(),
            lpServiceProc: None,
        },
    ];
    // SAFETY: таблица завершена пустой записью и живёт весь вызов.
    check_bool(unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) })
}

fn report(state: u32, error: u32) {
    let h = HANDLE.load(Ordering::SeqCst);
    let st = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: if state == SERVICE_RUNNING {
            SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN
        } else {
            0
        },
        dwWin32ExitCode: error,
        dwServiceSpecificExitCode: 0,
        dwCheckPoint: 0,
        dwWaitHint: if state == SERVICE_STOP_PENDING {
            STOP.as_millis() as u32
        } else {
            0
        },
    };
    // SAFETY: описатель выдан RegisterServiceCtrlHandlerExW и не закрывается.
    unsafe { SetServiceStatus(h.cast(), &st) };
}

unsafe extern "system" fn control(code: u32, _: u32, _: *mut c_void, _: *mut c_void) -> u32 {
    const ERROR_CALL_NOT_IMPLEMENTED: u32 = 120;
    match code {
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
            report(SERVICE_STOP_PENDING, 0);
            if let Some(s) = STOPPER.get() {
                s.stop();
            }
            0
        }
        SERVICE_CONTROL_INTERROGATE => 0,
        _ => ERROR_CALL_NOT_IMPLEMENTED,
    }
}

unsafe extern "system" fn service_main(_: u32, _: *mut PWSTR) {
    let Some(place) = PLACE.get() else {
        return;
    };
    let h = RegisterServiceCtrlHandlerExW(wide(&place.name).as_ptr(), Some(control), null());
    if h.is_null() {
        return;
    }
    HANDLE.store(h.cast(), Ordering::SeqCst);
    report(SERVICE_START_PENDING, 0);
    log::to_file(Data::log_path(&place.data));
    let result = setup::work(place, |s| {
        let _ = STOPPER.set(s);
        report(SERVICE_RUNNING, 0);
    });
    let code = match &result {
        Ok(End::Stopped) => 0,
        Ok(End::Restart) => ERROR_RESTART_APPLICATION,
        Err(e) => {
            log!("агент не работает: {e}");
            e.raw_os_error().filter(|&c| c > 0).unwrap_or(1) as u32
        }
    };
    report(SERVICE_STOPPED, code);
}

// --- Автозапуск пользователя ---

struct Key(HKEY);

impl Drop for Key {
    fn drop(&mut self) {
        // SAFETY: ключ открыт нами.
        unsafe { RegCloseKey(self.0) };
    }
}

fn run_key() -> io::Result<Key> {
    let path = wide(r"Software\Microsoft\Windows\CurrentVersion\Run");
    let mut key = null_mut();
    // SAFETY: строка завершена нулём, необязательные указатели нулевые.
    let e = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            path.as_ptr(),
            0,
            null(),
            0,
            KEY_READ | KEY_WRITE,
            null(),
            &mut key,
            null_mut(),
        )
    };
    reg(e).map(|()| Key(key))
}

fn reg(e: u32) -> io::Result<()> {
    if e == 0 {
        return Ok(());
    }
    Err(io::Error::from_raw_os_error(e as i32))
}

fn run_value(name: &str) -> io::Result<Option<String>> {
    let key = run_key()?;
    let mut buf = [0u16; 1024];
    let mut size = size_of_val(&buf) as u32;
    // SAFETY: размер буфера в байтах передан.
    let e = unsafe {
        RegQueryValueExW(
            key.0,
            wide(name).as_ptr(),
            null(),
            null_mut(),
            buf.as_mut_ptr().cast(),
            &mut size,
        )
    };
    match reg(e) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        r => r.map(|()| {
            let value = &buf[..size as usize / 2];
            let end = value.iter().position(|&c| c == 0).unwrap_or(value.len());
            Some(text(&value[..end]))
        }),
    }
}

fn set_run_value(name: &str, line: &str) -> io::Result<()> {
    let key = run_key()?;
    let value = wide(line);
    if value.len() > 260 {
        return Err(invalid("слишком длинный путь для автозапуска"));
    }
    // SAFETY: размер в байтах вместе с нулём.
    reg(unsafe {
        RegSetValueExW(
            key.0,
            wide(name).as_ptr(),
            0,
            REG_SZ,
            value.as_ptr().cast(),
            value.len() as u32 * 2,
        )
    })
}

fn delete_run_value(name: &str) -> io::Result<()> {
    let key = run_key()?;
    // SAFETY: строка завершена нулём.
    match reg(unsafe { RegDeleteValueW(key.0, wide(name).as_ptr()) }) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        r => r,
    }
}

fn event_name(data: &Path) -> String {
    let path = data.to_string_lossy().to_lowercase();
    let hash = sha256_hex(path.as_bytes());
    format!(r"Local\homectl-stop-{}", &hash[..16])
}

/// Агент пользователя без окна.
pub fn run_background(place: Place) -> io::Result<()> {
    log::to_file(Data::log_path(&place.data));
    let name = wide(event_name(&place.data));
    // SAFETY: строка завершена нулём, событие живёт в потоке ожидания.
    let event = unsafe {
        let h = CreateEventW(null(), 0, 0, name.as_ptr());
        check_bool(i32::from(!h.is_null()))?;
        OwnedHandle::from_raw_handle(h)
    };
    let r = setup::work(&place, |s| {
        let _ = thread::Builder::new().spawn(move || {
            // SAFETY: описатель принадлежит этому потоку.
            unsafe { WaitForSingleObject(event.as_raw_handle(), INFINITE) };
            s.stop();
        });
    });
    if let Err(e) = &r {
        log!("агент не работает: {e}");
    }
    match r? {
        End::Stopped => Ok(()),
        End::Restart => {
            // Кроме этого процесса, запустить новую программу до следующего входа некому.
            let until = Instant::now() + Duration::from_secs(120);
            loop {
                match start(&place) {
                    Err(e) if Instant::now() < until => log!("новая программа не запускается: {e}"),
                    r => return r,
                }
                thread::sleep(Duration::from_secs(2));
            }
        }
    }
}

/// Ставит `<bin>.new` на место программы. Работающую программу Windows заменить не даёт,
/// только переименовать, а между двумя переименованиями автозапуску было бы нечего запускать.
/// Поэтому оба идут одной транзакцией NTFS.
/// Занятый файл это ошибка, которую стоит повторить: прежняя программа остаётся на месте.
pub fn replace_program(place: &Place) -> io::Result<()> {
    let (exe, new, old) = (place.exe(), place.new_exe(), place.old_exe());
    match fs::remove_file(&old) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    rename_pair([(&exe, &old), (&new, &exe)])
}

pub fn put_back(place: &Place) -> io::Result<()> {
    let (exe, new, old) = (place.exe(), place.new_exe(), place.old_exe());
    let _ = fs::remove_file(&new);
    setup::retry(|| rename_pair([(&exe, &new), (&old, &exe)]))
}

/// Метка в окружении задач доходит и до программ пользователя.
pub fn is_started_by(_: &Place) -> bool {
    false
}

/// Первое переименование освобождает место второму.
fn rename_pair(moves: [(&Path, &Path); 2]) -> io::Result<()> {
    const INVALID_FUNCTION: i32 = 1;
    const NOT_SUPPORTED: i32 = 50;
    const NOT_IMPLEMENTED: i32 = 120;
    const TRANSACTIONAL_CONFLICT: i32 = 6800;
    let Err(e) = rename_both(moves) else {
        return Ok(());
    };
    let unsupported = e.raw_os_error().is_some_and(|c| match c {
        INVALID_FUNCTION | NOT_SUPPORTED | NOT_IMPLEMENTED => true,
        TRANSACTIONAL_CONFLICT => false,
        // Ошибки диспетчера транзакций и транзакций NTFS.
        c => (6700..6900).contains(&c),
    });
    if !unsupported {
        return Err(e);
    }
    log!("замена одной транзакцией не удалась: {e}");
    let [(exe, aside), (from, _)] = moves;
    fs::rename(exe, aside)?;
    setup::retry(|| fs::rename(from, exe)).inspect_err(|_| {
        let _ = setup::retry(|| fs::rename(aside, exe));
    })
}

fn rename_both(moves: [(&Path, &Path); 2]) -> io::Result<()> {
    // SAFETY: строки живут до конца вызовов. Закрытая без CommitTransaction транзакция
    // отменяется.
    unsafe {
        let h = CreateTransaction(null_mut(), null_mut(), 0, 0, 0, 0, null());
        check_bool(i32::from(h != INVALID_HANDLE_VALUE && !h.is_null()))?;
        let t = OwnedHandle::from_raw_handle(h);
        for (from, to) in moves {
            let (from, to) = (wide(from), wide(to));
            check_bool(MoveFileTransactedW(
                from.as_ptr(),
                to.as_ptr(),
                None,
                null(),
                0,
                t.as_raw_handle(),
            ))?;
        }
        check_bool(CommitTransaction(t.as_raw_handle()))
    }
}

/// Работающую программу Windows удалить не даёт. Себя убирает `cmd`: он ждёт выхода.
pub fn remove_program(place: &Place) -> io::Result<()> {
    let (exe, old, dir) = (place.exe(), place.old_exe(), &place.program);
    if !env::current_exe().is_ok_and(|me| crate::place::same_file(&me, &exe)) {
        for path in [&exe, &old] {
            match setup::retry(|| fs::remove_file(path)) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                _ => {}
            }
        }
        let _ = fs::remove_dir(dir);
        return Ok(());
    }
    // `.old`: этот процесс, если его программу только что заменили.
    let script = "for /L %i in (1,1,60) do @(del /F /Q \"%HC_EXE%\" \"%HC_OLD%\" & \
                  rmdir \"%HC_DIR%\" & \
                  if not exist \"%HC_EXE%\" if not exist \"%HC_OLD%\" exit 0) & \"%HC_PING%\" -n 2 127.0.0.1";
    let env = [("HC_EXE", exe), ("HC_OLD", old), ("HC_DIR", dir.clone())];
    cmd_later(script, &system32(), &env)
}

/// Скрипт, который переживёт эту программу. Пути передаются через окружение: их содержимое cmd
/// как команды не разбирает. В `HC_PING` путь к `ping`, им ждут.
pub fn cmd_later(script: &str, dir: &Path, env: &[(&str, PathBuf)]) -> io::Result<()> {
    let sys = system32();
    Command::new(sys.join("cmd.exe"))
        .raw_arg(format!("/D /S /C \"{script}\""))
        .envs(env.iter().map(|(k, v)| (k, v)))
        .env("HC_PING", sys.join("ping.exe"))
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map(drop)
}
