//! Командная строка агента. См. docs/design.md.

use homectl_agent::{log, runner::Agent, state::Data, VERSION};
use std::{
    io::{self, Write},
    path::PathBuf,
    process::ExitCode,
};

const USAGE: &str = "\
homectl-agent -run [--connect СТРОКА | --connect-file ПУТЬ] [--data КАТАЛОГ]
homectl-agent -status [--data КАТАЛОГ]

--connect без -run только регистрирует машину. Строка в аргументах видна другим
программам этого пользователя; --connect-file безопаснее.";

#[derive(Default)]
struct Args {
    run: bool,
    status: bool,
    connect: Option<String>,
    data: Option<PathBuf>,
}

fn parse(mut list: impl Iterator<Item = String>) -> Result<Args, String> {
    let mut a = Args::default();
    while let Some(arg) = list.next() {
        let name = arg.strip_prefix("--").or_else(|| arg.strip_prefix('-'));
        let mut value = || list.next().ok_or(format!("{arg}: нужно значение"));
        match name {
            Some("run") => a.run = true,
            Some("status") => a.status = true,
            Some("connect") => a.connect = Some(value()?),
            Some("connect-file") => {
                let path = PathBuf::from(value()?);
                let text = homectl_agent::state::read_small(&path);
                a.connect = Some(text.map_err(|e| format!("{}: {e}", path.display()))?);
            }
            Some("data") => a.data = Some(value()?.into()),
            Some("install" | "uninstall" | "service") => {
                return Err(format!("{arg}: ещё не сделано"))
            }
            // Сам аргумент не печатается: это могла быть строка подключения.
            _ => return Err("неизвестный аргумент".into()),
        }
    }
    if a.run && a.status || !(a.run || a.status || a.connect.is_some()) {
        return Err("нужен один режим".into());
    }
    Ok(a)
}

fn main() -> ExitCode {
    // args() паникует на аргументе не в Unicode.
    let list = std::env::args_os().skip(1);
    let args = match parse(list.map(|a| a.to_string_lossy().into_owned())) {
        Ok(a) => a,
        Err(e) => {
            let _ = writeln!(io::stderr(), "{e}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    match execute(args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            let _ = writeln!(io::stderr(), "ошибка: {e}");
            ExitCode::FAILURE
        }
    }
}

fn execute(args: Args) -> io::Result<()> {
    let dir = match args.data {
        // Абсолютный: модули запускаются из своих каталогов.
        Some(d) => std::path::absolute(d)?,
        None => Data::default_dir()?,
    };
    if args.status {
        return status(dir);
    }
    let data = Data::open(dir)?;
    let Some(_lock) = data.lock()? else {
        return Err(io::Error::other("агент с этим каталогом уже запущен"));
    };
    if let Some(text) = args.connect {
        if data.register(&text)? {
            log!("строка подключения сохранена, создан новый ключ машины");
        } else {
            log!("эта строка подключения уже использована, ничего не изменено");
        }
    }
    if args.run {
        log!("homectl-agent {VERSION}, данные: {}", data.path().display());
        Agent::new(data)?.run();
    }
    Ok(())
}

/// Ничего не создаёт: `-status` не должен заводить каталог.
fn status(dir: PathBuf) -> io::Result<()> {
    let mut out = io::stdout().lock();
    writeln!(out, "homectl-agent {VERSION}\nданные: {}", dir.display())?;
    if !dir.is_dir() {
        writeln!(out, "не настроен")?;
        return Ok(());
    }
    let data = Data::open(dir)?;
    let running = data.lock()?.is_none();
    writeln!(out, "запущен: {}", if running { "да" } else { "нет" })?;
    let config = data.config()?;
    for e in &config.endpoints {
        writeln!(out, "адрес: {} (приоритет {})", e.url, e.priority)?;
    }
    if let Some(s) = data.status() {
        let was = if running {
            "состояние"
        } else {
            "последнее состояние"
        };
        writeln!(out, "{was}: {} {} {}", s.state, s.endpoint, s.detail)?;
    }
    for name in &config.disabled_modules {
        writeln!(out, "отключён модуль: {name}")?;
    }
    Ok(())
}
