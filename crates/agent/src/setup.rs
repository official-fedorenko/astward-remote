//! Установка, удаление и `-status`.

use crate::{
    endpoint,
    installer::{Identity, Ui},
    invalid, log,
    own::Own,
    place::{same_file, Place},
    runner::{Agent, Exit, Stopper},
    service,
    state::{Data, Status},
    sysinfo,
    update::{self, Outcome},
    PRODUCT, VERSION,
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
    ($($t:tt)*) => {{ let _ = writeln!(io::stdout(), $($t)*); }};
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
            if let Some(p) = self.at(service)? {
                return Ok(Some(p));
            }
        }
        Ok(None)
    }

    /// Данные такой установки, даже если `install.json` пропал.
    pub(crate) fn data(&self, service: bool) -> io::Result<Data> {
        let p = match self.at(service)? {
            Some(p) => p,
            None => self.place(service)?,
        };
        Ok(Data::peek(&p.data, &p.program))
    }

    /// Установка для всей системы или для этого пользователя.
    pub(crate) fn at(&self, service: bool) -> io::Result<Option<Place>> {
        match Place::read(&self.place(service)?.program) {
            // Запись о службе в каталоге пользователя подложена.
            Ok(p) if p.service != service => Ok(None),
            Ok(p) if self.service_name.as_ref().is_some_and(|n| *n != p.name) => Ok(None),
            Ok(p) => Ok(Some(p)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }
}

/// Каталог данных агента, чьей задачей запущена программа.
const TASK_OF: &str = homectl_module_sdk::TASK_OF;

/// Всё, что запустит этот процесс, будет знать, чьей задачей оно запущено.
pub(crate) fn mark_tasks(place: &Place) {
    std::env::set_var(TASK_OF, &place.data);
}

/// Остановка агента завершила бы его задачу вместе с этой программой на полпути.
fn refuse_own_task(place: &Place) -> io::Result<()> {
    let marked = std::env::var_os(TASK_OF).is_some_and(|d| same_file(Path::new(&d), &place.data));
    if marked || service::is_started_by(place) {
        return Err(io::Error::other(
            "эта команда запущена через самого агента, и его остановка её прервёт; \
             обновляйте и удаляйте агента из панели или запустите через exec.spawn",
        ));
    }
    Ok(())
}

fn refuse_foreign(place: &Place) -> io::Result<()> {
    if service::is_ours(place)? {
        return Ok(());
    }
    let (name, exe) = (&place.name, place.exe());
    Err(invalid(format!(
        "автозапуск {name} ведёт не на {}",
        exe.display()
    )))
}

/// Проверки, которые ничего не меняют: куда ставить и что там уже стоит.
fn prepare(o: &Options) -> io::Result<(Place, Option<Place>)> {
    let mut place = o.place(sysinfo::privileged())?;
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

    refuse_own_task(&place)?;
    refuse_foreign(&place)?;
    if let Some(user) = &o.run_user {
        crate::modules::check_run_user(user)?;
    }
    Ok((place, old))
}

/// Помешает ли что-нибудь установщику.
pub(crate) fn check_free(o: &Options) -> io::Result<(Place, Option<Place>)> {
    let (place, old) = prepare(o)?;
    let data = Data::peek(&place.data, &place.program);
    let dir = place.data.display();
    // Испорченные настройки не дали бы закончить установку.
    data.config()
        .map_err(|e| invalid(format!("{e}; исправьте или удалите {dir}")))?;
    if old.is_none() && data.path().exists() && data.is_running()? {
        return Err(io::Error::other(format!(
            "агент с каталогом {dir} уже запущен без установки"
        )));
    }
    Ok((place, old))
}

/// Установка принятой машины. Неудача убирает всё, что успело появиться, но ключ и запреты
/// прежней установки не трогает. Возвращает и то, на связи ли машина.
pub(crate) fn install_machine(
    o: &Options,
    identity: Identity,
    own: &Own,
    ui: &mut dyn Ui,
) -> io::Result<(Place, bool)> {
    let (place, old) = check_free(o)?;
    let data = Data::peek(&place.data, &place.program);
    let is_new = data.known().is_none();
    let done = place
        .create()
        .and_then(|()| replace(o, &place, identity, Some(own), old.is_some()));
    if let Err(e) = done {
        if !is_new {
            return Err(e);
        }
        let _ = service::stop(&place);
        let _ = wait_lock(&data);
        let _ = remove(&place);
        let _ = fs::remove_dir(&place.program);
        return Err(e);
    }
    ui.say(&format!(
        "  {}: {}\n  программа: {}",
        place.kind(),
        place.name,
        place.exe().display()
    ));
    if let Some(hint) = service::hint(&place) {
        ui.say(&format!("  {hint}"));
    }
    let online = first_contact(&data).is_some_and(|s| s.state == "online");
    Ok((place, online))
}

/// Неизвестно: считается, что работает, и трогать её незачем.
pub(crate) fn is_working(place: &Place) -> bool {
    let data = Data::peek(&place.data, &place.program);
    // Данные службы видит только администратор.
    data.is_running()
        .unwrap_or_else(|_| !place.service || service::is_active(place))
}

/// Запускает стоящую программу. `true`: она уже на связи.
pub(crate) fn wake(place: &Place) -> io::Result<bool> {
    refuse_foreign(place)?;
    let data = Data::peek(&place.data, &place.program);
    data.forget_status();
    service::start(place)?;
    let status = first_contact(&data);
    if !data.is_running()? {
        return Err(io::Error::other("программа сразу закрылась"));
    }
    Ok(status.is_some_and(|s| s.state == "online"))
}

/// `ask` запрашивает строку подключения, если без неё не обойтись.
pub fn install(o: &Options, ask: impl FnOnce() -> io::Result<String>) -> io::Result<()> {
    let (place, old) = prepare(o)?;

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
    let identity = connect.as_deref().map_or(Identity::Keep, Identity::Connect);
    replace(o, &place, identity, None, old.is_some()).inspect_err(|_| {
        // Прежняя программа цела, и без неё машина пропала бы.
        if old.is_some() && place.exe().exists() && service::start(&place).is_ok() {
            say!("установка не удалась, прежний агент запущен снова");
        }
    })?;
    let data = Data::peek(&place.data, &place.program);

    say!("{PRODUCT} {VERSION}: установлено");
    say!("  {}: {}", place.kind(), place.name);
    say!("  программа: {}", place.exe().display());
    say!("  данные: {}", place.data.display());
    if !place.service {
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

/// Остановка прежнего агента, замена программы и запуск.
fn replace(
    o: &Options,
    place: &Place,
    identity: Identity,
    own: Option<&Own>,
    had_old: bool,
) -> io::Result<()> {
    if had_old {
        service::stop(place)?;
    }
    let data = place.open()?;
    let lock = wait_lock(&data)?;
    match identity {
        Identity::Keep => {}
        Identity::Connect(c) if data.register(c)? => say!("создан новый ключ машины"),
        Identity::Connect(_) => say!("эта строка подключения уже использована, ключ прежний"),
        Identity::Accepted(m) => data.adopt(&m.key, &m.endpoints)?,
    }
    if let Some(user) = o.run_user.clone().or_else(service::default_user) {
        let mut c = data.config()?;
        if o.run_user.is_some() || c.run_user.is_none() {
            c.run_user = Some(user);
            data.save_config(&c)?;
        }
    }
    data.forget_status();
    // Поставленное вручную важнее незаконченного обновления и прошлых неудач.
    data.forget_journal();
    place.save()?;
    copy_program(place, own)?;
    drop(lock);
    service::enable(place)?;
    service::start(place)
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

pub(crate) fn create_program(path: &Path) -> io::Result<File> {
    let _ = fs::remove_file(path);
    let mut open = OpenOptions::new();
    open.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut open, 0o755);
    open.open(path)
}

/// `own`: файл, открытый с начала работы.
fn copy_program(place: &Place, own: Option<&Own>) -> io::Result<()> {
    let to = place.exe();
    if same_file(&std::env::current_exe()?, &to) {
        return Ok(());
    }
    let new = place.new_exe();
    let mut f = create_program(&new)?;
    // Не fs::copy: оно перенесло бы права источника и метку «скачано из интернета».
    match own {
        Some(own) => own.copy_to(&mut f)?,
        None => Own::open()?.copy_to(&mut f)?,
    }
    f.sync_all()?;
    drop(f);
    // Windows отпускает файл закончившегося процесса не сразу.
    retry(|| fs::rename(&new, &to))
}

pub(crate) fn retry(f: impl FnMut() -> io::Result<()>) -> io::Result<()> {
    retry_for(Duration::from_secs(5), f)
}

fn retry_for(limit: Duration, mut f: impl FnMut() -> io::Result<()>) -> io::Result<()> {
    let until = Instant::now() + limit;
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
    refuse_own_task(place)?;
    refuse_foreign(place)?;
    service::stop(place)?;
    let data = Data::peek(&place.data, &place.program);
    if place.data.is_dir() {
        drop(wait_lock(&data)?);
    }
    if let Err(e) = begin_removal(place) {
        // Пусть агент работает, как работал.
        let _ = service::start(place);
        return Err(e);
    }
    remove(place)?;
    say!("{PRODUCT}: удалено ({} {})", place.kind(), place.name);
    Ok(())
}

fn gone(r: io::Result<()>) -> io::Result<()> {
    match r {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        r => r,
    }
}

/// Каталог модулей на время удаления.
fn old_modules(place: &Place) -> PathBuf {
    place.program.join("modules.old")
}

/// После ошибки всё остаётся на месте: и модули, и автозапуск.
fn begin_removal(place: &Place) -> io::Result<()> {
    release_modules(place)?;
    disable_or_restore(place, service::disable).inspect_err(|_| {
        // Отключиться он мог наполовину.
        let _ = service::enable(place);
    })
}

fn disable_or_restore(
    place: &Place,
    disable: impl FnOnce(&Place) -> io::Result<()>,
) -> io::Result<()> {
    let Err(e) = disable(place) else {
        return Ok(());
    };
    let back = retry(|| fs::rename(old_modules(place), place.program.join("modules")));
    if let Err(e) = gone(back) {
        log!("каталог модулей не вернулся на место: {e}");
    }
    let text = format!("автозапуск не отключён, ничего не удалено: {e}");
    Err(io::Error::new(e.kind(), text))
}

/// Первый шаг удаления и единственный, которому может помешать чужая программа. Каталог
/// переименовывается целиком или остаётся нетронутым, поэтому при неудаче агент работает дальше.
fn release_modules(place: &Place) -> io::Result<()> {
    let (dir, old) = (place.program.join("modules"), old_modules(place));
    let r = retry_for(update::rules().release, || {
        // Полоска на экране переживает свою задачу и держит файл.
        #[cfg(windows)]
        crate::win::stop_inside(&dir);
        gone(fs::remove_dir_all(&old))?;
        fs::rename(&dir, &old)
    });
    gone(r).map_err(|e| {
        let dir = dir.display();
        io::Error::new(e.kind(), format!("{dir} занят, ничего не удалено: {e}"))
    })
}

/// Агент уже остановлен (или это он сам и есть, в самом конце работы), модули отпущены,
/// автозапуск отключён.
/// Отсюда назад пути нет: неудача одного шага не отменяет остальных.
fn remove(place: &Place) -> io::Result<()> {
    let mut failed = None;
    let mut step = |path: &Path, r: io::Result<()>| {
        if let Err(e) = gone(r) {
            let text = format!("{}: {e}", path.display());
            failed.get_or_insert(io::Error::new(e.kind(), text));
        }
    };
    // Только своё: каталог мог выбрать и пользователь.
    let old = old_modules(place);
    step(&old, retry(|| fs::remove_dir_all(&old)));
    for path in Data::files(&place.data) {
        step(&path, retry(|| fs::remove_file(&path)));
    }
    if place.data != place.program {
        let _ = fs::remove_dir(&place.data);
    }
    for path in [place.new_exe(), place.file()] {
        step(&path, retry(|| fs::remove_file(&path)));
    }
    step(&place.program, service::remove_program(place));
    failed.map_or(Ok(()), Err)
}

/// Чем закончилась работа установленного агента.
#[derive(Debug, PartialEq)]
pub enum End {
    Stopped,
    /// Программа заменена новой: автозапуск должен запустить её.
    Restart,
}

/// Работа службы и автозапуска. `ready` получает способ остановить агента.
pub fn work(place: &Place, ready: impl FnOnce(Stopper)) -> io::Result<End> {
    let data = place.open()?;
    let Some(lock) = data.lock()? else {
        return Err(io::Error::other("агент с этим каталогом уже запущен"));
    };
    mark_tasks(place);
    let version = &update::rules().version;
    log!("homectl-agent {version}, {} {}", place.kind(), place.name);
    if update::was_put_back() {
        return Ok(End::Restart);
    }
    let stopper = Stopper::new()?;
    let mut ready = Some(ready);
    let mut trial = update::recover(place, &data);
    loop {
        let mut uninstall = false;
        if let Some(t) = trial.take() {
            if let Some(f) = ready.take() {
                f(stopper.clone());
            }
            match update::watch(place, &data, t, &stopper) {
                Outcome::Stopped => return Ok(End::Stopped),
                Outcome::Replaced => return Ok(End::Restart),
                Outcome::Uninstall => uninstall = true,
                Outcome::Returned => {}
            }
        }
        if uninstall {
            match begin_removal(place) {
                Ok(()) => break,
                // Файл программы мог уже смениться, а этот процесс прежний. По кругу это не
                // пойдёт: испытание закончено или считает запуски, а команда уже выполнена.
                Err(e) => {
                    log!("удаление отменено: {e}");
                    if stopper.is_set() {
                        return Ok(End::Stopped);
                    }
                    return Ok(End::Restart);
                }
            }
        }
        let mut agent = Agent::with_stopper(data.clone(), stopper.clone())?;
        agent.set_installed(Some(place));
        if let Some(f) = ready.take() {
            f(stopper.clone());
        }
        match agent.run() {
            Exit::Stopped => {
                update::stopped_normally(&data);
                return Ok(End::Stopped);
            }
            Exit::Uninstall => match begin_removal(place) {
                Ok(()) => break,
                Err(e) => log!("удаление отменено: {e}"),
            },
            Exit::Leave => trial = update::recover(place, &data),
        }
    }
    log!("удаление по команде сервера");
    drop(lock);
    log::close_file();
    remove(place)?;
    Ok(End::Stopped)
}

pub fn status(place: Option<&Place>, dir: PathBuf) -> io::Result<()> {
    let mut out = io::stdout().lock();
    writeln!(out, "{PRODUCT} {VERSION}")?;
    let data = match place {
        Some(p) => {
            writeln!(out, "{}: {} ({})", p.kind(), p.name, service::state(p))?;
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
    let update = data.journal();
    if let Some(t) = &update.trial {
        writeln!(out, "обновление: версия {} на испытании", t.build.version)?;
    }
    for f in update.failures.values() {
        let (version, count) = (&f.version, f.count);
        writeln!(
            out,
            "обновление: версия {version} не подошла, неудач: {count}"
        )?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modules_return_if_autostart_stays() {
        let name = format!("homectl-undo-{}", std::process::id());
        let dir = std::env::temp_dir().join(&name);
        let place = Place {
            service: false,
            name,
            bin: "node".into(),
            program: dir.clone(),
            data: dir.clone(),
        };
        let file = dir.join("modules").join("m").join("manifest.json");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "x").unwrap();
        release_modules(&place).unwrap();
        assert!(!file.exists());
        let e = disable_or_restore(&place, |_| Err(io::Error::other("нельзя"))).unwrap_err();
        assert!(e.to_string().contains("нельзя"), "{e}");
        let (is_back, has_old) = (file.exists(), old_modules(&place).exists());
        fs::remove_dir_all(&dir).unwrap();
        assert!(is_back && !has_old);
    }
}
