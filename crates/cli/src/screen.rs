//! Экран: `look`, `act`, `wait`.

use crate::{
    http::{encode, Client, Retry},
    private, show,
    task::{self, TaskOptions},
    Failure, Output, Res, EXIT_FAILED,
};
use serde_json::{json, Value};
use std::{
    fs::{self, OpenOptions},
    io::{self, IsTerminal, Read, Write},
    path::{Path, PathBuf},
};

/// Пределы модуля: ошибку лучше найти до вопроса владельцу.
const MAX_STEPS: usize = 50;
const MAX_STEPS_BYTES: u64 = 12 * 1024;
/// Картинка целиком лежит в памяти.
const MAX_PICTURE: u64 = 64 * 1024 * 1024;

/// Куда сохранить картинку; без имени — новый файл во временном каталоге.
#[derive(Debug, Default, PartialEq)]
pub struct Target {
    pub path: Option<PathBuf>,
    pub overwrite: bool,
}

/// `args` уже разобраны; у `act` шаги добавляются здесь.
#[derive(Debug, PartialEq)]
pub struct Screen {
    pub machine: String,
    pub action: &'static str,
    pub args: Value,
    /// Файл с шагами; `None`: stdin. Смотрит на это только `act`.
    pub steps: Option<PathBuf>,
    pub out: Target,
}

fn failed(path: &Path) -> impl Fn(io::Error) -> Failure + '_ {
    move |e| Failure::new("local_file", format!("{}: {e}", path.display()))
}

/// Текст шагов не попадает ни в одно сообщение: в нём бывают пароли.
/// Имя файла тоже: на его месте могли по ошибке написать сами шаги.
fn read_steps(file: Option<&Path>) -> Res<String> {
    let bad = |text: &str| Failure::new("bad_steps", format!("шаги: {text}"));
    let mut bytes = Vec::new();
    let read = match file {
        Some(path) => fs::File::open(path).and_then(|f| limited(f, &mut bytes)),
        None if io::stdin().is_terminal() => {
            return Err(bad("нужны из --steps ФАЙЛ или stdin"));
        }
        None => limited(io::stdin(), &mut bytes),
    };
    read.map_err(|e| bad(&format!("не прочитаны: {}", e.kind())))?;
    // Windows PowerShell ставит в начало файла невидимый знак.
    let text = std::str::from_utf8(&bytes)
        .map_err(|_| bad("файл не в UTF-8"))?
        .trim_start_matches('\u{feff}')
        .trim();
    if text.len() as u64 > MAX_STEPS_BYTES {
        return Err(bad("больше 12 КиБ"));
    }
    let steps: Value = serde_json::from_str(text).map_err(|e| {
        bad(&format!(
            "не JSON, строка {}, знак {}",
            e.line(),
            e.column()
        ))
    })?;
    match steps.as_array().map(Vec::len) {
        Some(1..=MAX_STEPS) => Ok(text.to_owned()),
        Some(_) => Err(bad("нужно от 1 до 50")),
        None => Err(bad("нужен массив JSON")),
    }
}

fn limited(from: impl Read, to: &mut Vec<u8>) -> io::Result<()> {
    // Запас на пробелы и невидимый знак: слишком длинное узнаём по остатку.
    from.take(MAX_STEPS_BYTES + 1024).read_to_end(to)?;
    Ok(())
}

fn check_target(out: &Target) -> Res<()> {
    let Some(path) = &out.path else {
        return Ok(());
    };
    let text = match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(failed(path)(e)),
        Ok(m) if !m.is_file() => "это не обычный файл",
        Ok(_) if out.overwrite => return Ok(()),
        Ok(_) => "уже существует, нужен --overwrite",
    };
    let text = format!("{}: {text}", path.display());
    Err(Failure::new("local_file", text))
}

fn save(out: &Target, id: u64, png: bool, picture: &[u8]) -> Res<PathBuf> {
    if let Some(path) = &out.path {
        check_target(out)?;
        let mut options = OpenOptions::new();
        options.write(true);
        if out.overwrite {
            options.create(true).truncate(true);
        } else {
            options.create_new(true);
        }
        options
            .open(path)
            .and_then(|mut f| f.write_all(picture))
            .map_err(failed(path))?;
        return Ok(path.clone());
    }
    // Временный каталог в Linux общий: файл создаём новый и только для владельца.
    let ext = if png { "png" } else { "jpg" };
    for n in 1..100 {
        let more = if n == 1 {
            String::new()
        } else {
            format!("-{n}")
        };
        let path = std::env::temp_dir().join(format!("homectl-{id}{more}.{ext}"));
        match private::create(&path) {
            Ok(mut f) => {
                f.write_all(picture).map_err(failed(&path))?;
                return Ok(path);
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(failed(&path)(e)),
        }
    }
    let text = "во временном каталоге слишком много снимков этой задачи";
    Err(Failure::new("local_file", text))
}

/// `None`: задача обошлась без картинки (`look: false` или экран недоступен).
fn picture(api: &mut Client, id: u64, t: &Value) -> Res<Option<Vec<u8>>> {
    let Some(artifact) = t["artifacts"].as_array().and_then(|a| a.first()) else {
        return Ok(None);
    };
    let bad = |text: &str| Failure::new("bad_reply", text);
    let name = artifact["name"].as_str().unwrap_or_default();
    let size = artifact["size"].as_u64().unwrap_or(u64::MAX);
    if name.is_empty() || size > MAX_PICTURE {
        return Err(bad("сервер неверно описал картинку"));
    }
    let path = format!("/tasks/{id}/artifacts/{}", encode(name));
    let mut retry = Retry::new();
    loop {
        let mut data = Vec::new();
        match api.download(&path, &mut data, size) {
            Ok(r) if r.status == 200 && data.len() as u64 == size => return Ok(Some(data)),
            Ok(r) if r.status == 200 => return Err(bad("картинка пришла не целиком")),
            Ok(r) if r.temporary() => retry.pause(r.failure())?,
            Ok(r) => return Err(r.failure()),
            Err(e) => retry.pause(e.into())?,
        }
    }
}

pub fn run(api: &mut Client, mut what: Screen, options: &TaskOptions) -> Res<Output> {
    // Всё, что можно, проверяется заранее, чтобы не беспокоить владельца зря.
    check_target(&what.out)?;
    if what.action == "act" {
        what.args["steps"] = read_steps(what.steps.as_deref())?.into();
    }
    let png = what.args["format"] == "png";
    let action = ("screen", what.action, what.args);
    let id = task::start(api, &what.machine, action, None, options)?;
    let t = task::wait(api, id)?;
    task::check(&t)?;
    let result = &t["result"];
    let saved = picture(api, id, &t).and_then(|p| match p {
        Some(p) => save(&what.out, id, png, &p).map(Some),
        None => Ok(None),
    });
    // Шаги уже сделаны: о них сказать нужно, даже если картинка не дошла.
    let (path, error) = match saved {
        Ok(path) => (path.map(|p| p.display().to_string()), None),
        Err(e) => (None, Some(e)),
    };
    let mut json = json!({"id": id, "path": path, "result": result});
    let mut text = path.map(|p| format!("{p}\n")).unwrap_or_default();
    text += &show::screen(what.action, result);
    let mut out = Output::new(Value::Null, text);
    if !complete(what.action, result) {
        out.exit = 1;
    }
    if let Some(e) = error {
        json["error"] = json!({"code": e.code, "message": e.message});
        out.errors = format!("картинка не получена: {}\n", e.message);
        out.exit = EXIT_FAILED;
    }
    out.json = json;
    Ok(out)
}

fn complete(action: &str, r: &Value) -> bool {
    match action {
        "act" => r["stopped"].is_null() && r["done"].is_u64() && r["done"] == r["total"],
        "wait" => r["met"] == true,
        _ => true,
    }
}
