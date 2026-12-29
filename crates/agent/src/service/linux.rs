use crate::{
    invalid, log,
    place::Place,
    runner::Stopper,
    setup::{self, End},
    state::write_file,
    PRODUCT,
};
use std::{
    env, fs, io,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

pub fn system_dirs(name: &str) -> io::Result<(PathBuf, PathBuf)> {
    Ok((Path::new("/opt").join(name), Path::new("/etc").join(name)))
}

/// Кто вызвал `sudo`: от его имени и пойдут действия с `run_as=user`.
pub fn default_user() -> Option<String> {
    if !crate::sysinfo::privileged() {
        return None;
    }
    env::var("SUDO_USER")
        .ok()
        .filter(|u| !u.is_empty() && u != "root")
}

fn unit_dir(place: &Place) -> io::Result<PathBuf> {
    if place.service {
        return Ok("/etc/systemd/system".into());
    }
    let dir = |name: &str| {
        env::var_os(name)
            .map(PathBuf::from)
            .filter(|d| d.is_absolute())
    };
    dir("XDG_CONFIG_HOME")
        .or_else(|| dir("HOME").map(|h| h.join(".config")))
        .map(|d| d.join("systemd/user"))
        .ok_or_else(|| invalid("HOME не задан"))
}

fn unit_name(place: &Place) -> String {
    format!("{}.service", place.name)
}

/// Путь программы в кавычках по правилам systemd: `%` он раскрывает, а `$` здесь нет.
fn quoted(path: &Path) -> String {
    let mut s = String::from("\"");
    for c in path.to_string_lossy().chars() {
        match c {
            '\\' => s.push_str("\\\\"),
            '"' => s.push_str("\\\""),
            '%' => s.push_str("%%"),
            c => s.push(c),
        }
    }
    s.push('"');
    s
}

/// KillMode=process: программы, запущенные `exec.spawn`, остановку агента переживают,
/// а процессы задач агент завершает сам.
fn unit(place: &Place) -> String {
    let (after, wanted) = if place.service {
        (
            "Wants=network-online.target\nAfter=network-online.target\n",
            "multi-user.target",
        )
    } else {
        ("", "default.target")
    };
    let start = exec_start(place);
    format!(
        "[Unit]\nDescription={PRODUCT}\n{after}StartLimitIntervalSec=0\n\n\
         [Service]\n{start}\nRestart=always\nRestartSec=5\n\
         KillMode=process\nUMask=0022\n\n\
         [Install]\nWantedBy={wanted}\n"
    )
}

fn systemctl(place: &Place, args: &[&str]) -> io::Result<String> {
    let mut c = Command::new("systemctl");
    if !place.service {
        c.arg("--user");
    }
    let out = c.args(args).stdin(Stdio::null()).output()?;
    let text = |b: &[u8]| String::from_utf8_lossy(b).trim().to_owned();
    if !out.status.success() {
        let why = text(&out.stderr);
        return Err(io::Error::other(format!("systemctl {}: {why}", args[0])));
    }
    Ok(text(&out.stdout))
}

pub fn exists(place: &Place) -> io::Result<bool> {
    if !Path::new("/run/systemd/system").is_dir() {
        return Err(io::Error::other(
            "нет systemd; агента можно запускать через -run",
        ));
    }
    if unit_dir(place)?.join(unit_name(place)).exists() {
        return Ok(true);
    }
    // Unit из пакета лежит в другом каталоге, и свой с тем же именем его бы перекрыл.
    let load = systemctl(place, &["show", "-P", "LoadState", &unit_name(place)])?;
    Ok(load != "not-found")
}

fn exec_start(place: &Place) -> String {
    format!("ExecStart={} -service", quoted(&place.exe()))
}

/// Ведёт ли автозапуск с этим именем на нашу программу. Нет его совсем: чужого тоже нет.
pub fn is_ours(place: &Place) -> io::Result<bool> {
    match fs::read_to_string(unit_dir(place)?.join(unit_name(place))) {
        Ok(text) => Ok(text.lines().any(|l| l == exec_start(place))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(e) => Err(e),
    }
}

pub fn enable(place: &Place) -> io::Result<()> {
    let dir = unit_dir(place)?;
    fs::create_dir_all(&dir)?;
    let name = unit_name(place);
    write_file(&dir, &name, unit(place).as_bytes(), false)?;
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(dir.join(&name), fs::Permissions::from_mode(0o644))?;
    systemctl(place, &["daemon-reload"])?;
    systemctl(place, &["enable", &name]).map(drop)
}

pub fn start(place: &Place) -> io::Result<()> {
    systemctl(place, &["restart", &unit_name(place)]).map(drop)
}

pub fn stop(place: &Place) -> io::Result<()> {
    if !unit_dir(place)?.join(unit_name(place)).exists() {
        return Ok(());
    }
    systemctl(place, &["stop", &unit_name(place)]).map(drop)
}

/// Сама служба при этом может ещё работать: без unit systemd её уже не перезапустит.
pub fn disable(place: &Place) -> io::Result<()> {
    let name = unit_name(place);
    let path = unit_dir(place)?.join(&name);
    if !path.exists() {
        return Ok(());
    }
    systemctl(place, &["disable", &name])?;
    fs::remove_file(path)?;
    systemctl(place, &["daemon-reload"]).map(drop)
}

pub fn state(place: &Place) -> String {
    let get = |p| systemctl(place, &["show", "-P", p, &unit_name(place)]);
    get("ActiveState").unwrap_or_else(|e| e.to_string())
}

/// Не остановлена ли служба. Неизвестно: `true`.
pub fn is_active(place: &Place) -> bool {
    !matches!(state(place).as_str(), "inactive" | "failed")
}

pub fn hint(place: &Place) -> Option<String> {
    let user = env::var("USER").ok()?;
    let lingers = Path::new("/var/lib/systemd/linger").join(&user).exists();
    (!place.service && !lingers).then(|| {
        format!(
            "работает, пока вы в системе; чтобы и без входа: sudo loginctl enable-linger {user}"
        )
    })
}

pub fn remove_program(place: &Place) -> io::Result<()> {
    fs::remove_file(place.exe())?;
    let _ = fs::remove_file(place.old_exe());
    let _ = fs::remove_dir(&place.program);
    Ok(())
}

/// Ставит `<bin>.new` на место программы: на диске всегда есть либо прежняя, либо новая.
pub fn replace_program(place: &Place) -> io::Result<()> {
    let old = place.old_exe();
    let _ = fs::remove_file(&old);
    // Без копии обновление всё равно годится, только вернуться после него будет не к чему.
    if let Err(e) = fs::hard_link(place.exe(), &old) {
        log!("прежняя программа не сохранена: {e}");
    }
    fs::rename(place.new_exe(), place.exe())?;
    // Замена уже видна, и отказ `fsync` её не отменяет.
    let _ = fs::File::open(&place.program).and_then(|d| d.sync_all());
    Ok(())
}

pub fn put_back(place: &Place) -> io::Result<()> {
    fs::rename(place.old_exe(), place.exe())?;
    fs::File::open(&place.program)?.sync_all()
}

/// Запущена ли эта программа задачей агента: `sudo` и смена пользователя стирают окружение,
/// но не родителей. Отсоединённую программу родитель вот-вот отпустит, это надо переждать.
pub fn is_started_by(place: &Place) -> bool {
    let until = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while has_ancestor(place) {
        if std::time::Instant::now() > until {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    false
}

fn has_ancestor(place: &Place) -> bool {
    let ours = [place.exe(), place.new_exe(), place.old_exe()];
    let mut pid = std::process::id();
    // Предел на случай, если номера сменятся во время обхода.
    for _ in 0..64 {
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
        // Имя программы в скобках может содержать что угодно, после него состояние и родитель.
        let mut rest = stat.rsplit(')').next().unwrap_or("").split_whitespace();
        pid = rest.nth(1).and_then(|p| p.parse().ok()).unwrap_or(0);
        if pid <= 1 {
            return false;
        }
        let exe = fs::read_link(format!("/proc/{pid}/exe")).unwrap_or_default();
        let exe = exe.to_string_lossy();
        let exe = Path::new(exe.strip_suffix(" (deleted)").unwrap_or(&exe));
        // Команда самого агента, `-install` из `-install`, задачей не считается.
        let line = fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
        let mode = line.split(|&b| b == 0).nth(1).unwrap_or(b"");
        if ours.iter().any(|o| o == exe) && [&b"-service"[..], b"-trial"].contains(&mode) {
            return true;
        }
    }
    false
}

pub fn run_service(place: Place) -> io::Result<()> {
    let signals = Signals::block();
    match setup::work(&place, |s| signals.stop(s))? {
        End::Stopped => Ok(()),
        // Тот же процесс для systemd, поэтому это не падение и не перезапуск службы.
        End::Restart => {
            use std::os::unix::process::CommandExt;
            Err(Command::new(place.exe()).arg("-service").exec())
        }
    }
}

/// Закрытые `Signals::block` сигналы унаследовали бы модуль, терминал и всё запущенное в нём:
/// Ctrl+C и `kill` на них бы не действовали. Так же наследуется и отключение сигнала:
/// с ним запускает программы `nohup` и фоновый запуск из сценария.
pub fn default_signals(cmd: &mut Command) {
    use std::os::unix::process::CommandExt;
    // SAFETY: между fork и exec только безопасные вызовы.
    unsafe {
        cmd.pre_exec(|| {
            for sig in [libc::SIGINT, libc::SIGQUIT, libc::SIGTERM, libc::SIGHUP] {
                libc::signal(sig, libc::SIG_DFL);
            }
            let mut set: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            match libc::pthread_sigmask(libc::SIG_SETMASK, &set, std::ptr::null_mut()) {
                0 => Ok(()),
                e => Err(io::Error::from_raw_os_error(e)),
            }
        });
    }
}

/// Остановка по SIGTERM и SIGINT: иначе остались бы без присмотра процессы задач.
pub struct Signals(libc::sigset_t);

impl Signals {
    /// Звать до запуска потоков: маску они наследуют.
    pub fn block() -> Self {
        // SAFETY: набор живёт весь вызов.
        unsafe {
            let mut set: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            libc::sigaddset(&mut set, libc::SIGTERM);
            libc::sigaddset(&mut set, libc::SIGINT);
            libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
            Self(set)
        }
    }

    pub fn stop(self, stopper: Stopper) {
        let wait = move || {
            let mut sig = 0;
            // SAFETY: указатели живут весь вызов.
            unsafe { libc::sigwait(&self.0, &mut sig) }
        };
        let _ = std::thread::Builder::new().spawn(move || {
            wait();
            stopper.stop();
            // Второй сигнал: ждать надоело.
            wait();
            std::process::exit(1);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unit_quotes_the_path() {
        let dir = Path::new("/srv/a b%c$d");
        let p = Place::new(true, Some("x"), Some("n"), Some(dir)).unwrap();
        let u = unit(&p);
        assert!(
            u.contains("ExecStart=\"/srv/a b%%c$d/n\" -service\n"),
            "{u}"
        );
    }
}
