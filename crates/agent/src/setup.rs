//! Установка, удаление и `-status`.

use crate::{
    endpoint, invalid, log,
    place::{same_file, Place},
    runner::{Agent, Exit, Stopper},
    service,
    state::{Data, Status},
    sysinfo, VERSION,
};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

const STOP: Duration = Duration::from_secs(20);
/// Сколько установка ждёт первого ответа сервера.
const FIRST_CONTACT: Duration = Duration::from_secs(15);

#[derive(Default)]
pub struct Options {
    pub connect: Option<String>,
    pub service_name: Option<String>,
    pub bin_name: Option<String>,
    pub install_dir: Option<PathBuf>,
    pub run_user: Option<String>,
}

macro_rules! say {
    ($($t:tt)*) => { let _ = writeln!(io::stdout(), $($t)*); };
}

impl Options {
    fn place(&self, service: bool) -> io::Result<Place> {
        Place::new(
            service,
            self.service_name.as_deref(),
            self.bin_name.as_deref(),
            self.install_dir.as_deref(),
        )
    }

    /// Существующая установка: своя, указанная или под стандартным именем.
    pub fn find(&self) -> io::Result<Option<Place>> {
        if self.service_name.is_none() && self.install_dir.is_none() {
            if let Some(p) = Place::own() {
                return Ok(Some(p));
            }
        }
        let first = sysinfo::privileged();
        for service in [first, !first] {
            let wanted = self.place(service)?;
            match Place::read(&wanted.program) {
                Ok(p) => return Ok(Some(p)),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        Ok(None)
    }
}

/// `ask` запрашивает строку подключения, если без неё не обойтись.
pub fn install(o: &Options, ask: impl FnOnce() -> io::Result<String>) -> io::Result<()> {
    let service = sysinfo::privileged();
    let mut place = o.place(service)?;
    let old = match Place::read(&place.program) {
        Ok(p) => Some(p),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    if let Some(old) = &old {
        if old.service != place.service || old.name != place.name {
            return Err(invalid(format!(
                "в {} уже стоит другая установка: {}",
                place.program.display(),
                old.name
            )));
        }
        if o.bin_name.is_none() {
            place.bin.clone_from(&old.bin);
        } else if place.bin != old.bin {
            return Err(invalid("чтобы сменить имя программы, сначала -uninstall"));
        }
    } else if service::exists(&place)? {
        // Чужую службу с тем же именем трогать нельзя.
        return Err(invalid(format!("имя {} уже занято", place.name)));
    }

    // Всё, что может не понравиться во вводе, выясняется до первых изменений.
    let configured = || Data::peek(&place.data, &place.program).config();
    let has_endpoints = place.data.exists() && !configured()?.endpoints.is_empty();
    let connect = match &o.connect {
        Some(c) => Some(c.clone()),
        None if has_endpoints => None,
        None => Some(ask()?),
    };
    if let Some(c) = &connect {
        endpoint::parse_connect(c)?;
    }

    place.create()?;
    if old.is_some() {
        service::stop(&place)?;
    }
    let data = place.open()?;
    let lock = wait_lock(&data)?;
    if let Some(c) = &connect {
        if data.register(c)? {
            say!("создан новый ключ машины");
        } else {
            say!("эта строка подключения уже использована, ключ прежний");
        }
    }
    if let Some(user) = o.run_user.clone().or_else(service::default_user) {
        let mut c = data.config()?;
        if o.run_user.is_some() || c.run_user.is_none() {
            c.run_user = Some(user);
            data.save_config(&c)?;
        }
    }
    data.forget_status();
    place.save()?;
    copy_program(&place)?;
    drop(lock);
    service::enable(&place)?;
    service::start(&place)?;

    say!("homectl-agent {VERSION} установлен");
    say!("  {}: {}", kind(&place), place.name);
    say!("  программа: {}", place.exe().display());
    say!("  данные: {}", place.data.display());
    if !service {
        say!("  работает от вашего имени; службой ставится от администратора (root)");
    }
    if let Some(hint) = service::hint(&place) {
        say!("  {hint}");
    }
    match first_contact(&data) {
        Some(s) if s.state == "online" => {
            say!("на связи: {}", s.endpoint);
        }
        Some(s) => {
            say!("связи пока нет ({}); агент продолжит попытки", s.detail);
        }
        None => {
            say!("агент ещё не ответил, проверьте -status");
        }
    }
    Ok(())
}

fn kind(p: &Place) -> &'static str {
    if p.service {
        "служба"
    } else {
        "автозапуск пользователя"
    }
}

fn first_contact(data: &Data) -> Option<Status> {
    let until = Instant::now() + FIRST_CONTACT;
    loop {
        let s = data.status().filter(|s| s.state != "connecting");
        let settled = s.as_ref().is_some_and(|s| s.state != "offline");
        if settled || Instant::now() > until {
            return s;
        }
        thread::sleep(Duration::from_millis(100));
    }
}

/// Прежний агент мог ещё не выйти.
fn wait_lock(data: &Data) -> io::Result<File> {
    let until = Instant::now() + STOP;
    loop {
        match data.lock()? {
            Some(l) => return Ok(l),
            None if Instant::now() > until => {
                return Err(io::Error::other("прежний агент не остановился"))
            }
            None => thread::sleep(Duration::from_millis(50)),
        }
    }
}

fn copy_program(place: &Place) -> io::Result<()> {
    let (from, to) = (std::env::current_exe()?, place.exe());
    if same_file(&from, &to) {
        return Ok(());
    }
    let new = place.program.join(format!("{}.new", place.bin));
    let _ = fs::remove_file(&new);
    let mut open = OpenOptions::new();
    open.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut open, 0o755);
    let mut f = open.open(&new)?;
    // Не fs::copy: оно перенесло бы права источника и метку «скачано из интернета».
    io::copy(&mut File::open(from)?, &mut f)?;
    f.sync_all()?;
    drop(f);
    // Windows отпускает файл закончившегося процесса не сразу.
    retry(|| fs::rename(&new, &to))
}

fn retry(f: impl Fn() -> io::Result<()>) -> io::Result<()> {
    let until = Instant::now() + Duration::from_secs(5);
    loop {
        match f() {
            Err(e) if cfg!(windows) && Instant::now() < until => {
                if e.kind() == io::ErrorKind::NotFound {
                    return Err(e);
                }
                thread::sleep(Duration::from_millis(50));
            }
            r => return r,
        }
    }
}

pub fn uninstall(place: &Place) -> io::Result<()> {
    if place.service && !sysinfo::privileged() {
        return Err(io::Error::other(
            "службу удаляет только администратор (root)",
        ));
    }
    service::stop(place)?;
    let data = Data::peek(&place.data, &place.program);
    if place.data.is_dir() {
        drop(wait_lock(&data)?);
    }
    remove(place)?;
    say!("{} {} удалён", kind(place), place.name);
    Ok(())
}

/// Агент уже остановлен (или это он сам и есть, в самом конце работы).
fn remove(place: &Place) -> io::Result<()> {
    service::disable(place)?;
    let gone = |r: io::Result<()>| match r {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        r => r,
    };
    // Только своё: каталог мог выбрать и пользователь.
    gone(retry(|| fs::remove_dir_all(place.program.join("modules"))))?;
    for path in Data::files(&place.data) {
        gone(retry(|| fs::remove_file(&path)))?;
    }
    if place.data != place.program {
        let _ = fs::remove_dir(&place.data);
    }
    let _ = fs::remove_file(place.program.join(format!("{}.new", place.bin)));
    gone(fs::remove_file(place.file()))?;
    service::remove_program(&place.exe(), &place.program)
}

/// Работа службы и автозапуска. `ready` получает способ остановить агента.
pub fn work(place: &Place, ready: impl FnOnce(Stopper)) -> io::Result<()> {
    let data = place.open()?;
    let Some(lock) = data.lock()? else {
        return Err(io::Error::other("агент с этим каталогом уже запущен"));
    };
    log!("homectl-agent {VERSION}, {} {}", kind(place), place.name);
    let mut agent = Agent::new(data)?;
    agent.set_installed();
    ready(agent.stopper());
    if agent.run() == Exit::Uninstall {
        log!("удаление по команде сервера");
        drop((agent, lock));
        log::close_file();
        remove(place)?;
    }
    Ok(())
}

pub fn status(place: Option<&Place>, dir: PathBuf) -> io::Result<()> {
    let mut out = io::stdout().lock();
    writeln!(out, "homectl-agent {VERSION}")?;
    let data = match place {
        Some(p) => {
            writeln!(out, "{}: {} ({})", kind(p), p.name, service::state(p))?;
            writeln!(out, "программа: {}", p.exe().display())?;
            Data::peek(&p.data, &p.program)
        }
        None => Data::peek(&dir, &dir),
    };
    writeln!(out, "данные: {}", data.path().display())?;
    let r = details(&data, &mut out);
    if matches!(&r, Err(e) if e.kind() == io::ErrorKind::PermissionDenied) {
        writeln!(out, "подробности видны только администратору (root)")?;
        return Ok(());
    }
    r
}

/// Ничего не создаёт: `-status` не должен заводить каталог.
fn details(data: &Data, out: &mut impl Write) -> io::Result<()> {
    if !exists(data.path())? {
        return writeln!(out, "не настроен");
    }
    let config = data.config()?;
    let running = data.is_running()?;
    writeln!(out, "запущен: {}", if running { "да" } else { "нет" })?;
    for e in &config.endpoints {
        writeln!(out, "адрес: {} (приоритет {})", e.url, e.priority)?;
    }
    if config.previous_endpoints.is_some() {
        writeln!(out, "адреса новые, на испытании")?;
    }
    if let Some(s) = data.status() {
        let was = if running {
            "состояние"
        } else {
            "последнее состояние"
        };
        writeln!(out, "{was}: {} {} {}", s.state, s.endpoint, s.detail)?;
    }
    if let Some(u) = &config.run_user {
        writeln!(out, "действия от пользователя: {u}")?;
    }
    for name in &config.disabled_modules {
        writeln!(out, "отключён модуль: {name}")?;
    }
    Ok(())
}

fn exists(dir: &Path) -> io::Result<bool> {
    match fs::metadata(dir) {
        Ok(m) => Ok(m.is_dir()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}
