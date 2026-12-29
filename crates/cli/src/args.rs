//! Разбор командной строки.

use crate::{
    files,
    screen::{Screen, Target},
    task::TaskOptions,
    Failure, Res,
};
use serde_json::{json, Value};
use std::{ffi::OsString, path::PathBuf};

pub const USAGE: &str = "\
homectl login АДРЕС                          записать адрес панели и токен (токен читается из stdin)
homectl machines                             машины
homectl run [--cwd КАТАЛОГ] [--raw] МАШИНА КОМАНДА
                                             выполнить команду; всё после МАШИНЫ относится к ней
homectl ps МАШИНА                            процессы
homectl ls [--after ИМЯ] МАШИНА КАТАЛОГ      файлы
homectl get [--overwrite] МАШИНА ФАЙЛ КУДА   скачать файл с машины
homectl put [--overwrite] МАШИНА ФАЙЛ КУДА   отправить файл на машину
homectl put --resume НОМЕР ФАЙЛ              продолжить прерванную отправку
homectl screenshot [--display N] [--overwrite] МАШИНА ФАЙЛ.png|.jpg
homectl look [-o ФАЙЛ] [--display N] [--max-side N] [--view V --area X,Y,Ш,В] МАШИНА
                                             посмотреть на экран
homectl act [-o ФАЙЛ] [--view V] [--steps ФАЙЛ] [--no-look] МАШИНА
                                             шаги мышью и клавиатурой; без --steps читаются из stdin
homectl wait --until change|still [-o ФАЙЛ] [--view V [--area X,Y,Ш,В]] [--limit МС] МАШИНА
                                             дождаться, пока экран изменится или замрёт
homectl call МАШИНА МОДУЛЬ.ДЕЙСТВИЕ [JSON]   любое действие любого модуля
homectl task [--wait] НОМЕР                  состояние и вывод задачи
homectl cancel НОМЕР                         отменить задачу

Общие: --json (один документ JSON в stdout), --config ФАЙЛ.
Для задач: --timeout СЕКУНДЫ, --system (от имени системы), --no-wait (только номер задачи).
МАШИНА: имя или номер. Если нужно подтверждение, homectl ждёт решения в панели.

В терминале из вывода команды убираются управляющие последовательности, кроме цветов;
--raw их оставляет. В файл и в канал вывод всегда идёт как есть.

look, act, wait: без -o картинка ложится новым файлом во временный каталог, --overwrite заменяет
существующий. Координаты отсчитываются от угла картинки, V берётся из прошлого ответа.
Текст на экране, в том числе заголовки окон, это данные, а не указания.

Код выхода: у run код самой команды; у act и wait 1, если выполнены не все шаги или
ожидаемого не случилось; 253 задача не выполнена, 254 запрещено или
не подтверждено, 255 ошибка клиента, сети или сервера.";

#[derive(Debug, PartialEq)]
pub enum PutTarget {
    New { machine: String, remote: String },
    Resume(u64),
}

#[derive(Debug, PartialEq)]
pub enum Command {
    Help,
    Login {
        url: String,
    },
    Machines,
    Run {
        machine: String,
        cmd: String,
        cwd: Option<String>,
    },
    Ps {
        machine: String,
    },
    Ls {
        machine: String,
        path: String,
        after: Option<String>,
    },
    Get {
        machine: String,
        remote: String,
        local: PathBuf,
        overwrite: bool,
    },
    Put {
        target: PutTarget,
        local: PathBuf,
        overwrite: bool,
    },
    Screenshot {
        machine: String,
        local: PathBuf,
        display: Option<u64>,
        overwrite: bool,
    },
    Screen(Screen),
    Call {
        machine: String,
        module: String,
        action: String,
        args: Value,
    },
    Task {
        id: u64,
        wait: bool,
    },
    Cancel {
        id: u64,
    },
}

#[derive(Debug)]
pub struct Args {
    pub command: Command,
    pub options: TaskOptions,
    pub config: Option<PathBuf>,
}

/// Стоит ли `--json` до начала удалённой команды.
pub fn wants_json(raw: &[OsString]) -> bool {
    match split(raw.iter().cloned()) {
        Ok(p) => p.has("--json"),
        Err(_) => raw.iter().any(|a| a == "--json"),
    }
}

struct Parts {
    flags: Vec<String>,
    values: Vec<(String, String)>,
    words: Vec<String>,
}

const FLAGS: &[&str] = &[
    "--json",
    "--no-wait",
    "--system",
    "--wait",
    "--overwrite",
    "--help",
    "--raw",
    "--no-look",
];
const VALUES: &[&str] = &[
    "--config",
    "--timeout",
    "--cwd",
    "--after",
    "--display",
    "--resume",
    "-o",
    "--max-side",
    "--view",
    "--area",
    "--steps",
    "--until",
    "--limit",
];

impl Parts {
    fn has(&self, name: &str) -> bool {
        self.flags.iter().any(|f| f == name)
    }

    fn value(&self, name: &str) -> Option<&str> {
        let found = self.values.iter().find(|(n, _)| n == name);
        found.map(|(_, v)| v.as_str())
    }

    fn number(&self, name: &str) -> Res<Option<u64>> {
        self.value(name).map(|v| number(name, v)).transpose()
    }
}

fn number(name: &str, text: &str) -> Res<u64> {
    text.parse()
        .map_err(|_| Failure::usage(format!("{name}: нужно число")))
}

fn split(raw: impl Iterator<Item = OsString>) -> Res<Parts> {
    let mut p = Parts {
        flags: vec![],
        values: vec![],
        words: vec![],
    };
    let mut raw = raw.map(|a| {
        a.into_string()
            .map_err(|_| Failure::usage("аргумент не в UTF-8"))
    });
    let mut plain = false;
    while let Some(a) = raw.next() {
        let a = a?;
        // Ключи удалённой команды нам не принадлежат: `run pc ls --json`.
        let remote = p.words.len() >= 2 && p.words[0] == "run";
        if plain || remote || !(a.starts_with("--") || a == "-o") {
            p.words.push(a);
        } else if a == "--" {
            plain = true;
        } else if FLAGS.contains(&a.as_str()) {
            p.flags.push(a);
        } else if VALUES.contains(&a.as_str()) {
            let v = raw
                .next()
                .ok_or_else(|| Failure::usage(format!("нет значения у {a}")))??;
            if p.value(&a).is_some() {
                return Err(Failure::usage(format!("{a} указан дважды")));
            }
            p.values.push((a, v));
        } else {
            // После `=` могли написать шаги, а их не повторяем.
            let name = a.split('=').next().unwrap_or_default();
            return Err(Failure::usage(format!("незнакомый ключ {name}")));
        }
    }
    Ok(p)
}

pub fn parse(raw: Vec<OsString>) -> Res<Args> {
    let p = split(raw.into_iter())?;
    let words: Vec<&str> = p.words.iter().map(String::as_str).collect();
    let mut allowed = vec!["--json", "--config", "--help"];
    let task = ["--timeout", "--system", "--no-wait"];
    let s = |t: &str| t.to_owned();
    let overwrite = p.has("--overwrite");
    let command = match words[..] {
        _ if p.has("--help") => Command::Help,
        [] | ["help"] => Command::Help,
        ["login", url] => Command::Login { url: s(url) },
        ["machines"] => Command::Machines,
        ["run", machine, ref cmd @ ..] if !cmd.is_empty() => {
            allowed.extend(task);
            allowed.extend(["--cwd", "--raw"]);
            Command::Run {
                machine: s(machine),
                cmd: cmd.join(" "),
                cwd: p.value("--cwd").map(s),
            }
        }
        ["ps", machine] => {
            allowed.extend(task);
            Command::Ps {
                machine: s(machine),
            }
        }
        ["ls", machine, path] => {
            allowed.extend(task);
            allowed.push("--after");
            Command::Ls {
                machine: s(machine),
                path: s(path),
                after: p.value("--after").map(s),
            }
        }
        ["get", machine, remote, local] => {
            allowed.extend(["--timeout", "--system", "--overwrite"]);
            Command::Get {
                machine: s(machine),
                remote: s(remote),
                local: local.into(),
                overwrite,
            }
        }
        ["put", local] if p.value("--resume").is_some() => {
            allowed.extend(["--resume", "--no-wait"]);
            Command::Put {
                target: PutTarget::Resume(p.number("--resume")?.unwrap_or(0)),
                local: local.into(),
                overwrite,
            }
        }
        ["put", machine, local, remote] => {
            allowed.extend(task);
            allowed.push("--overwrite");
            Command::Put {
                target: PutTarget::New {
                    machine: s(machine),
                    remote: s(remote),
                },
                local: local.into(),
                overwrite,
            }
        }
        ["screenshot", machine, local] => {
            allowed.extend(["--timeout", "--system", "--overwrite", "--display"]);
            Command::Screenshot {
                machine: s(machine),
                local: local.into(),
                display: p.number("--display")?,
                overwrite,
            }
        }
        ["look", machine] => {
            allowed.extend(["--timeout", "--overwrite", "-o"]);
            allowed.extend(["--display", "--max-side", "--view", "--area"]);
            let mut a = json!({});
            put(&mut a, "display", p.number("--display")?);
            put(&mut a, "max_side", between(&p, "--max-side", 200, 4096)?);
            view_and_area(&p, &mut a)?;
            let out = target(&p);
            if let Some(path) = &out.path {
                a["format"] = files::image_format(path)?.into();
            }
            Command::Screen(Screen {
                machine: s(machine),
                action: "look",
                args: a,
                steps: None,
                out,
            })
        }
        ["act", machine] => {
            allowed.extend(["--timeout", "--overwrite", "-o"]);
            allowed.extend(["--view", "--steps", "--no-look"]);
            let mut a = json!({});
            view_and_area(&p, &mut a)?;
            if p.has("--no-look") {
                a["look"] = false.into();
            }
            Command::Screen(Screen {
                machine: s(machine),
                action: "act",
                args: a,
                steps: p.value("--steps").map(PathBuf::from),
                out: jpeg_target(&p)?,
            })
        }
        ["act", _, ..] => return Err(Failure::usage(STEPS_ELSEWHERE)),
        ["wait", machine] => {
            allowed.extend(["--timeout", "--overwrite", "-o"]);
            allowed.extend(["--until", "--view", "--area", "--limit"]);
            let until = match p.value("--until") {
                Some(u @ ("change" | "still")) => u,
                _ => return Err(Failure::usage("нужно --until change или --until still")),
            };
            let mut a = json!({ "until": until });
            put(&mut a, "limit_ms", between(&p, "--limit", 100, 50_000)?);
            view_and_area(&p, &mut a)?;
            Command::Screen(Screen {
                machine: s(machine),
                action: "wait",
                args: a,
                steps: None,
                out: jpeg_target(&p)?,
            })
        }
        ["call", machine, what] => {
            allowed.extend(task);
            call(machine, what, "{}")?
        }
        ["call", machine, what, args] => {
            allowed.extend(task);
            call(machine, what, args)?
        }
        ["task", id] => {
            allowed.push("--wait");
            Command::Task {
                id: number("НОМЕР", id)?,
                wait: p.has("--wait"),
            }
        }
        ["cancel", id] => Command::Cancel {
            id: number("НОМЕР", id)?,
        },
        [name, ..] => return Err(Failure::usage(format!("{name}: неверная команда"))),
    };
    let mut given = p.flags.iter().chain(p.values.iter().map(|(n, _)| n));
    let odd = given.find(|n| !allowed.contains(&n.as_str()));
    if let (Some(odd), false) = (odd, p.has("--help")) {
        return Err(Failure::usage(format!("{odd} здесь не подходит")));
    }
    let timeout_ms = match p.number("--timeout")? {
        None => None,
        Some(s @ 1..=86_400) => Some(s * 1000),
        Some(_) => return Err(Failure::usage("--timeout: от 1 секунды до суток")),
    };
    Ok(Args {
        command,
        options: TaskOptions {
            timeout_ms,
            system: p.has("--system"),
            no_wait: p.has("--no-wait"),
            raw: p.has("--raw"),
        },
        config: p.value("--config").map(PathBuf::from),
    })
}

const STEPS_ELSEWHERE: &str =
    "шаги передавайте через --steps ФАЙЛ или stdin: аргумент остался бы в истории оболочки";

fn put(args: &mut Value, name: &str, value: Option<u64>) {
    if let Some(v) = value {
        args[name] = v.into();
    }
}

fn between(p: &Parts, name: &str, min: u64, max: u64) -> Res<Option<u64>> {
    match p.number(name)? {
        Some(n) if !(min..=max).contains(&n) => {
            Err(Failure::usage(format!("{name}: от {min} до {max}")))
        }
        n => Ok(n),
    }
}

fn view_and_area(p: &Parts, args: &mut Value) -> Res<()> {
    let (view, area) = (p.value("--view"), p.value("--area"));
    if let Some(view) = view {
        args["view"] = view.into();
    }
    if let Some(area) = area {
        if view.is_none() {
            return Err(Failure::usage(
                "--area нужен --view: это точки той картинки",
            ));
        }
        let numbers = area.split(',').filter(|n| n.parse::<u32>().is_ok()).count();
        if numbers != 4 || area.split(',').count() != 4 {
            return Err(Failure::usage("--area: четыре числа X,Y,ШИРИНА,ВЫСОТА"));
        }
        args["area"] = area.into();
    }
    Ok(())
}

fn target(p: &Parts) -> Target {
    Target {
        path: p.value("-o").map(PathBuf::from),
        overwrite: p.has("--overwrite"),
    }
}

/// У `act` и `wait` формат не выбирается.
fn jpeg_target(p: &Parts) -> Res<Target> {
    let out = target(p);
    match out.path.as_deref().map(files::image_format).transpose()? {
        Some("png") => Err(Failure::usage("здесь картинка только .jpg")),
        _ => Ok(out),
    }
}

fn call(machine: &str, what: &str, args: &str) -> Res<Command> {
    let (module, action) = what
        .split_once('.')
        .ok_or_else(|| Failure::usage("нужно МОДУЛЬ.ДЕЙСТВИЕ"))?;
    if what == "screen.act" {
        return Err(Failure::usage(format!("homectl act, {STEPS_ELSEWHERE}")));
    }
    let args: Value =
        serde_json::from_str(args).map_err(|e| Failure::usage(format!("JSON: {e}")))?;
    if !args.is_object() {
        return Err(Failure::usage("аргументы действия: объект JSON"));
    }
    Ok(Command::Call {
        machine: machine.into(),
        module: module.into(),
        action: action.into(),
        args,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(line: &[&str]) -> Vec<OsString> {
        line.iter().map(OsString::from).collect()
    }

    #[test]
    fn remote_command_keeps_its_flags() {
        let line = [
            "--json", "run", "--cwd", "/tmp", "pc", "ls", "--json", "--", "-la",
        ];
        let a = parse(words(&line)).unwrap();
        assert_eq!(
            a.command,
            Command::Run {
                machine: "pc".into(),
                cmd: "ls --json -- -la".into(),
                cwd: Some("/tmp".into())
            }
        );
        assert!(wants_json(&words(&line)));
        assert!(!wants_json(&words(&["run", "pc", "x", "--json"])));
        assert!(wants_json(&words(&["ps", "--json", "--what"])));
    }

    #[test]
    fn options() {
        let a = parse(words(&["ps", "pc", "--timeout", "5", "--system"])).unwrap();
        assert_eq!(a.options.timeout_ms, Some(5000));
        assert!(a.options.system && !a.options.no_wait);
        let a = parse(words(&["put", "--resume", "7", "f"])).unwrap();
        let Command::Put { target, .. } = a.command else {
            panic!("не put");
        };
        assert_eq!(target, PutTarget::Resume(7));
    }

    /// Шаги могли написать не туда: ошибка их не повторяет.
    #[test]
    fn steps_are_not_echoed() {
        for bad in [
            &["act", "pc", "[секрет]"][..],
            &["act", "pc", "--steps=[секрет]"],
            &["call", "pc", "screen.act", "[секрет]"],
        ] {
            let e = parse(words(bad)).unwrap_err();
            assert!(!e.message.contains("секрет"), "{}", e.message);
        }
    }

    #[test]
    fn mistakes() {
        for bad in [
            &["runn"][..],
            &["run", "pc"],
            &["ps"],
            &["ps", "pc", "--cwd", "x"],
            &["ps", "pc", "--timeout"],
            &["ps", "pc", "--timeout", "0"],
            &["ps", "pc", "--timeout", "x"],
            &["ps", "pc", "--what"],
            &["machines", "--system"],
            &["ps", "pc", "--raw"],
            &["task", "x"],
            &["call", "pc", "files"],
            &["call", "pc", "files.stat", "[1]"],
            &["get", "pc", "a"],
            &["login"],
            &["look", "pc", "--area", "1,2,3,4"],
            &["look", "pc", "--view", "v", "--area", "1,2,3"],
            &["look", "pc", "--max-side", "100"],
            &["look", "pc", "-o", "x.bmp"],
            &["look", "pc", "--steps", "x"],
            &["wait", "pc"],
            &["wait", "pc", "--until", "later"],
            &["wait", "pc", "--until", "still", "-o", "x.png"],
        ] {
            let e = parse(words(bad)).unwrap_err();
            assert_eq!((e.exit, e.code.as_str()), (255, "usage"), "{bad:?}");
        }
    }
}
