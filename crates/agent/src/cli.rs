//! Командная строка агента. См. docs/design.md.

use crate::{
    installer, log,
    own::Own,
    place::{Place, DEFAULT_NAME},
    runner::Agent,
    service,
    setup::{self, Options},
    state::Data,
    update, VERSION,
};
use std::{
    io::{self, IsTerminal, Write},
    path::PathBuf,
    process::ExitCode,
};

const USAGE: &str = "\
homectl-agent -install [--connect СТРОКА | --connect-file ПУТЬ] [--service-name ИМЯ]
              [--install-dir ПУТЬ] [--bin-name ИМЯ] [--run-user ПОЛЬЗОВАТЕЛЬ]
homectl-agent -uninstall [--service-name ИМЯ | --install-dir ПУТЬ]
homectl-agent -status [--service-name ИМЯ | --install-dir ПУТЬ | --data КАТАЛОГ]
homectl-agent -run [--connect СТРОКА | --connect-file ПУТЬ] [--data КАТАЛОГ]

От администратора (root) ставится служба, иначе автозапуск вашего пользователя.
--run-user: от чьего имени служба Linux выполняет действия с run_as=user.
--connect без режима только регистрирует машину. Строка в аргументах видна другим
программам этого пользователя; --connect-file безопаснее.";

#[derive(Default, Clone, Copy, PartialEq)]
enum Mode {
    #[default]
    None,
    Run,
    Status,
    Install,
    Uninstall,
    /// Запускает система, не человек.
    Service,
    Background,
    /// Запускает прежняя программа при обновлении.
    Trial,
    /// Без режима у файла с настройками подключения.
    Installer,
}

#[derive(Default)]
struct Args {
    mode: Mode,
    options: Options,
    data: Option<PathBuf>,
    no_elevate: bool,
    from_user: Option<String>,
    remove: bool,
}

/// `installer`: отсутствие режима значит установщик.
fn parse(mut list: impl Iterator<Item = String>, installer: bool) -> Result<Args, String> {
    let mut a = Args::default();
    while let Some(arg) = list.next() {
        let name = arg.strip_prefix("--").or_else(|| arg.strip_prefix('-'));
        let mut value = || list.next().ok_or(format!("{arg}: нужно значение"));
        let o = &mut a.options;
        let mode = match name {
            Some("run") => Mode::Run,
            Some("status") => Mode::Status,
            Some("install") => Mode::Install,
            Some("uninstall") => Mode::Uninstall,
            Some("service") => Mode::Service,
            Some("background") if cfg!(windows) => Mode::Background,
            Some("trial") => Mode::Trial,
            Some("connect") => {
                o.connect = Some(value()?);
                continue;
            }
            Some("connect-file") => {
                let path = PathBuf::from(value()?);
                let text = crate::state::read_small(&path);
                o.connect = Some(text.map_err(|e| format!("{}: {e}", path.display()))?);
                continue;
            }
            Some("service-name") => {
                o.service_name = Some(value()?);
                continue;
            }
            Some("bin-name") => {
                o.bin_name = Some(value()?);
                continue;
            }
            Some("install-dir") => {
                o.install_dir = Some(value()?.into());
                continue;
            }
            Some("run-user") if cfg!(unix) => {
                o.run_user = Some(value()?);
                continue;
            }
            Some("data") => {
                a.data = Some(value()?.into());
                continue;
            }
            _ if installer && arg == installer::NO_ELEVATE => {
                a.no_elevate = true;
                continue;
            }
            _ if installer && arg == installer::REMOVE => {
                a.remove = true;
                continue;
            }
            _ if installer && arg == installer::FROM_USER => {
                a.from_user = Some(value()?);
                continue;
            }
            // Сам аргумент не печатается: это могла быть строка подключения.
            _ => return Err("неизвестный аргумент".into()),
        };
        if a.mode != Mode::None {
            return Err("нужен один режим".into());
        }
        a.mode = mode;
    }
    let o = &a.options;
    if installer && a.mode == Mode::None && o.connect.is_none() && a.data.is_none() {
        a.mode = Mode::Installer;
    }
    let names = o.service_name.is_some() || o.bin_name.is_some() || o.install_dir.is_some();
    let fits = match a.mode {
        Mode::None => o.connect.is_some() && !names,
        Mode::Run => !names,
        Mode::Installer => true,
        Mode::Install => a.data.is_none(),
        Mode::Uninstall => a.data.is_none() && o.connect.is_none(),
        Mode::Status => o.connect.is_none(),
        Mode::Service | Mode::Background | Mode::Trial => {
            !names && o.connect.is_none() && a.data.is_none()
        }
    };
    if !fits || o.run_user.is_some() && !matches!(a.mode, Mode::Install | Mode::Installer) {
        return Err("аргументы не подходят к режиму".into());
    }
    Ok(a)
}

pub fn main() -> ExitCode {
    homectl_module_sdk::keep_stdio_private();
    homectl_module_sdk::only_system_dlls();
    // args() паникует на аргументе не в Unicode.
    let list = std::env::args_os().skip(1);
    let list: Vec<_> = list.map(|a| a.to_string_lossy().into_owned()).collect();
    // Правило выбора: установщик открывает окно всегда, кроме перенаправленного ввода
    // (канал или файл). Тогда это текстовый режим: вопросы в вывод, ответы из ввода.
    #[cfg(windows)]
    let is_text = crate::win::is_input_redirected();
    // Настройки ищутся, только если режим не задан: службе свой файл открывать незачем.
    if let Ok(a) = parse(list.iter().cloned(), true) {
        if a.mode == Mode::Installer {
            match Own::open() {
                Ok(own) if own.setup.is_none() => {}
                #[cfg(windows)]
                own if !is_text => return run_window(own, a),
                own => return run_installer(own, &a),
            }
        }
    }
    #[cfg(windows)]
    if !is_text {
        let is_talk = crate::win::has_no_input()
            && match parse(list.iter().cloned(), false) {
                Ok(a) => a.mode == Mode::Install && a.options.connect.is_none(),
                Err(_) => list.is_empty(),
            };
        if is_talk {
            crate::win::open_console();
        } else if !list.iter().any(|a| a == "-service" || a == "-background") {
            crate::win::attach_console();
        }
        if is_talk && !list.is_empty() {
            let r = parse(list.into_iter(), false).map_err(io::Error::other);
            return finish(r.and_then(execute), true);
        }
    }
    if list.is_empty() && io::stdin().is_terminal() {
        return finish(double_click(), true);
    }
    match parse(list.into_iter(), false) {
        Ok(a) => finish(execute(a), false),
        Err(e) => {
            let _ = writeln!(io::stderr(), "{e}\n\n{USAGE}");
            ExitCode::from(2)
        }
    }
}

fn run_installer(own: io::Result<Own>, a: &Args) -> ExitCode {
    let run = |own: Own| {
        let start = installer::Start {
            own: &own,
            options: &a.options,
            may_elevate: !a.no_elevate,
            from_user: a.from_user.as_deref(),
            remove: a.remove,
        };
        let end = installer::run(&start, &mut Console);
        // Файл закрывается, когда человек уже дочитал окно.
        match end {
            Ok(installer::End::HandedOver) => ExitCode::SUCCESS,
            Ok(installer::End::Told) => installer::TOLD.into(),
            r => finish(r.map(drop), false),
        }
    };
    own.map_or_else(|e| finish(Err(e), false), run)
}

#[cfg(windows)]
fn run_window(own: io::Result<Own>, a: Args) -> ExitCode {
    use installer::Ui;
    let done = crate::window::run(move |ui| {
        let own = match own {
            Ok(own) => own,
            Err(e) => {
                ui.tell("Не получилось", &sentence(&e.to_string()));
                return false;
            }
        };
        let start = installer::Start {
            own: &own,
            options: &a.options,
            may_elevate: !a.no_elevate,
            from_user: a.from_user.as_deref(),
            remove: a.remove,
        };
        loop {
            match installer::run(&start, ui) {
                Ok(end) => return end != installer::End::Told,
                Err(_) if ui.closed => return false,
                Err(e) if !ui.again(&sentence(&e.to_string())) => return false,
                Err(_) => {}
            }
        }
    });
    match done {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => installer::TOLD.into(),
        Err(e) => {
            crate::window::alert(&format!(
                "Не удалось показать окно установщика: {e}.\nЗапустите этот файл ещё раз."
            ));
            installer::TOLD.into()
        }
    }
}

/// Текст ошибки, с которого начинается сообщение.
#[cfg(windows)]
pub(crate) fn sentence(text: &str) -> String {
    let mut rest = text.chars();
    let first = rest.next().into_iter().flat_map(char::to_uppercase);
    let text: String = first.chain(rest).collect();
    if text.ends_with('.') {
        text
    } else {
        text + "."
    }
}

fn finish(r: io::Result<()>, wait: bool) -> ExitCode {
    if let Err(e) = &r {
        let _ = writeln!(io::stderr(), "ошибка: {e}");
    }
    if wait && cfg!(windows) {
        // Окно закрылось бы раньше, чем его прочтут.
        let _ = prompt("\nНажмите Enter, чтобы закрыть окно.");
    }
    if r.is_ok() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn prompt(text: &str) -> io::Result<String> {
    let mut out = io::stdout();
    write!(out, "{text} ")?;
    out.flush()?;
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    Ok(line.trim().to_owned())
}

struct Console;

impl installer::Ui for Console {
    fn say(&mut self, text: &str) {
        let _ = writeln!(io::stdout(), "{text}");
    }

    fn confirm(&mut self, question: &str) -> bool {
        loop {
            let _ = write!(io::stdout(), "{question} (д/н): ");
            let _ = io::stdout().flush();
            let mut line = String::new();
            // Отвечать некому: конец ввода это «нет».
            if !matches!(io::stdin().read_line(&mut line), Ok(n) if n > 0) {
                return false;
            }
            // Одна «y» не годится: в английской раскладке так выходит «н».
            match line.trim().to_lowercase().as_str() {
                "д" | "да" | "yes" => return true,
                "н" | "нет" | "no" | "n" => return false,
                _ => {}
            }
        }
    }
}

fn ask() -> io::Result<String> {
    if !io::stdin().is_terminal() {
        return Err(io::Error::other(
            "нужна строка подключения: --connect-file или --connect",
        ));
    }
    prompt("Строка подключения из панели (hc1...):")
}

/// Запуск без аргументов: установка или, если уже стоит, состояние.
fn double_click() -> io::Result<()> {
    let o = Options::default();
    match o.find()? {
        Some(p) => setup::status(Some(&p), PathBuf::new()),
        None => setup::install(&o, ask),
    }
}

fn execute(args: Args) -> io::Result<()> {
    let own = || Place::own().ok_or_else(|| io::Error::other("рядом нет install.json"));
    let o = args.options;
    match args.mode {
        Mode::Install => return setup::install(&o, ask),
        Mode::Uninstall => {
            let p = o.find()?;
            return setup::uninstall(&p.ok_or_else(|| io::Error::other("установка не найдена"))?);
        }
        Mode::Service => {
            let place = own()?;
            update::guard(&place);
            return service::run_service(place);
        }
        Mode::Trial => return update::run_trial(),
        #[cfg(windows)]
        Mode::Background => {
            let place = own()?;
            update::guard(&place);
            return service::run_background(place);
        }
        Mode::Status if args.data.is_none() => {
            if let Some(p) = o.find()? {
                return setup::status(Some(&p), PathBuf::new());
            }
        }
        _ => {}
    }
    let dir = match args.data {
        // Абсолютный: модули запускаются из своих каталогов.
        Some(d) => std::path::absolute(d)?,
        None => Data::user_dir(DEFAULT_NAME)?,
    };
    if args.mode == Mode::Status {
        return setup::status(None, dir);
    }
    let data = Data::open(dir)?;
    let Some(_lock) = data.lock()? else {
        return Err(io::Error::other("агент с этим каталогом уже запущен"));
    };
    if let Some(text) = o.connect {
        if data.register(&text)? {
            log!("строка подключения сохранена, создан новый ключ машины");
        } else {
            log!("эта строка подключения уже использована, ничего не изменено");
        }
    }
    if args.mode == Mode::Run {
        #[cfg(unix)]
        let signals = service::Signals::block();
        log!("homectl-agent {VERSION}, данные: {}", data.path().display());
        let mut agent = Agent::new(data)?;
        #[cfg(unix)]
        signals.stop(agent.stopper());
        agent.run();
    }
    Ok(())
}
