//! `homectl`: консольный клиент HTTP API для владельца и Claude.
//!
//! Всё, что приходит с сервера, недоверенное: имена не становятся путями,
//! управляющие символы не попадают в таблицы и сообщения.

mod args;
mod config;
mod connect;
mod files;
mod http;
// Создавать файл, доступный только владельцу, уже умеет homectl-sign.
#[path = "../../manifest/src/bin/homectl-sign/private.rs"]
mod private;
mod screen;
mod show;
mod task;

use args::{Args, Command, USAGE};
use http::Client;
use serde_json::{json, Value};
use std::{
    io::{self, IsTerminal, Write},
    path::Path,
};
use task::TaskOptions;

/// Ошибка клиента, сети или сервера. Коды у верхней границы, как 255 у ssh:
/// меньшие принадлежат удалённой команде.
pub const EXIT_FAILED: i32 = 255;
/// Запрещено режимом токена, отклонено владельцем или осталось без ответа.
pub const EXIT_DENIED: i32 = 254;
/// Задача создана, но не выполнена до конца: ошибка, таймаут, обрыв, отмена, машина не в сети.
pub const EXIT_UNFINISHED: i32 = 253;

#[derive(Debug)]
pub struct Failure {
    pub exit: i32,
    pub code: String,
    pub message: String,
}

impl Failure {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            exit: EXIT_FAILED,
            code: code.into(),
            message: message.into(),
        }
    }

    pub fn usage(message: impl std::fmt::Display) -> Self {
        Self::new("usage", format!("{message}. Подробнее: homectl --help"))
    }
}

pub type Res<T> = Result<T, Failure>;

/// Что напечатать и с каким кодом выйти.
pub struct Output {
    pub json: Value,
    pub text: String,
    /// Уходит в stderr; только без `--json`.
    pub errors: String,
    /// Не очищать для терминала.
    pub raw: bool,
    pub exit: i32,
}

impl Output {
    pub fn new(json: Value, text: String) -> Self {
        Self {
            json,
            text,
            errors: String::new(),
            raw: false,
            exit: 0,
        }
    }
}

fn main() {
    homectl_module_sdk::only_system_dlls();
    let raw: Vec<_> = std::env::args_os().skip(1).collect();
    if raw.is_empty() {
        connect::if_asked();
    }
    // До разбора: ошибка в аргументах тоже должна быть в JSON.
    let as_json = args::wants_json(&raw);
    let exit = match args::parse(raw).and_then(run) {
        Ok(out) => {
            let written = if as_json {
                write(io::stdout(), &format!("{}\n", out.json), out.raw)
            } else {
                write(io::stdout(), &out.text, out.raw)
                    .and_then(|()| write(io::stderr(), &out.errors, out.raw))
            };
            match written {
                Ok(()) => out.exit,
                Err(e) => {
                    note(&format!("вывод не записан: {e}"));
                    EXIT_FAILED
                }
            }
        }
        Err(e) => {
            if as_json {
                let error = json!({"code": e.code, "message": e.message});
                let text = format!("{}\n", json!({"error": error, "exit": e.exit}));
                // Код и так говорит о неудаче.
                let _ = write(io::stdout(), &text, false);
            } else {
                note(&e.message);
            }
            e.exit
        }
    };
    std::process::exit(exit);
}

/// Без `println!`: он паникует, когда вывод не принимают.
pub fn write(mut out: impl Write + IsTerminal, text: &str, raw: bool) -> io::Result<()> {
    let cleaned;
    let mut text = text;
    if !raw && out.is_terminal() {
        cleaned = show::terminal(text);
        text = &cleaned;
    }
    match out.write_all(text.as_bytes()).and_then(|()| out.flush()) {
        // Читатель взял, сколько хотел: `homectl ps pc | head`.
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        r => r,
    }
}

/// Сообщение человеку в stderr.
pub fn note(text: &str) {
    let _ = writeln!(io::stderr(), "{}", show::clean(text));
}

fn run(args: Args) -> Res<Output> {
    if let Command::Help = args.command {
        return Ok(Output::new(json!({ "usage": USAGE }), format!("{USAGE}\n")));
    }
    let path = match args.config {
        Some(p) => p,
        None => config::default_path()?,
    };
    if let Command::Login { url } = &args.command {
        return login(&path, url);
    }
    let mut api = Client::new(config::load(&path)?)?;
    let options = args.options;
    match args.command {
        Command::Help | Command::Login { .. } => unreachable!("разобраны выше"),
        Command::Machines => {
            let v = api.get("/machines")?;
            let text = show::machines(&v);
            Ok(Output::new(v, text))
        }
        Command::Run { machine, cmd, cwd } => {
            let mut a = json!({ "cmd": cmd });
            if let Some(cwd) = cwd {
                a["cwd"] = cwd.into();
            }
            let what = ("exec", "run", a);
            let id = task::start(&mut api, &machine, what, None, &options)?;
            if options.no_wait {
                return Ok(task::started(id));
            }
            Ok(task::finish_run(task::wait(&mut api, id)?, options.raw))
        }
        Command::Ps { machine } => {
            let what = ("processes", "list", json!({}));
            simple(&mut api, &machine, what, &options)
        }
        Command::Ls {
            machine,
            path,
            after,
        } => {
            let mut a = json!({ "path": path });
            if let Some(after) = after {
                a["after"] = after.into();
            }
            simple(&mut api, &machine, ("files", "list", a), &options)
        }
        Command::Call {
            machine,
            module,
            action,
            args,
        } => simple(&mut api, &machine, (&module, &action, args), &options),
        Command::Get {
            machine,
            remote,
            local,
            overwrite,
        } => {
            let what = ("files", "read", json!({ "path": remote }));
            files::fetch(&mut api, &machine, what, &local, overwrite, &options)
        }
        Command::Screenshot {
            machine,
            local,
            display,
            overwrite,
        } => {
            let mut a = json!({ "format": files::image_format(&local)? });
            if let Some(n) = display {
                a["display"] = n.into();
            }
            let what = ("screenshot", "capture", a);
            files::fetch(&mut api, &machine, what, &local, overwrite, &options)
        }
        Command::Screen(what) => screen::run(&mut api, what, &options),
        Command::Put {
            target,
            local,
            overwrite,
        } => files::put(&mut api, target, &local, overwrite, &options),
        Command::Task { id, wait } => {
            let t = if wait {
                task::wait(&mut api, id)?
            } else {
                api.get(&format!("/tasks/{id}"))?
            };
            let mut out = Output::new(Value::Null, show::task(&t));
            // Просмотр удался, что бы ни было с самой задачей; с --wait важен итог.
            if wait {
                out.exit = task::check(&t).map_or_else(|e| e.exit, |()| 0);
            }
            out.json = t;
            Ok(out)
        }
        Command::Cancel { id } => {
            let v = api.delete(&format!("/tasks/{id}"))?;
            let state = show::field(&v, "state");
            Ok(Output::new(v, format!("задача {id}: {state}\n")))
        }
    }
}

/// Задача, у которой важен только `result`.
fn simple(api: &mut Client, machine: &str, what: task::What, options: &TaskOptions) -> Res<Output> {
    let (module, action) = (what.0, what.1);
    let id = task::start(api, machine, what, None, options)?;
    if options.no_wait {
        return Ok(task::started(id));
    }
    let t = task::wait(api, id)?;
    task::check(&t)?;
    let text = show::result(module, action, &t);
    Ok(Output::new(t, text))
}

fn login(path: &Path, url: &str) -> Res<Output> {
    http::Target::parse(url)?;
    let token = config::read_token()?;
    config::save(path, url, &token)?;
    let shown = path.display().to_string();
    Ok(Output::new(
        json!({ "config": shown }),
        format!("Записано в {shown}. Проверка: homectl machines\n"),
    ))
}
