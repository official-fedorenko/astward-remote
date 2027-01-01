//! Модуль `files`. Содержимое файлов (`read`) опасно: там бывают ключи и пароли;
//! `list` и `stat` открывают только имена и размеры.
//! Библиотека: в приложении для Android модуль встроен.

mod write;

use homectl_module_sdk::{json, CancelFlag, Done, Fail, Inputs, Out, Task, Value, MAX_RESULT};
use std::{
    collections::BTreeSet,
    fs::{self, File, FileType, Metadata, OpenOptions},
    io::{self, ErrorKind, Read},
    path::{Component, Path, PathBuf, Prefix},
    time::SystemTime,
};

/// Номер потока двоичного результата.
const RESULT: u8 = 3;
/// Большой результат в потоке 3 не длиннее 1 МиБ; запас на обрамление списка.
const MAX_LIST: usize = 1024 * 1024 - 1024;

pub fn handle(task: Task, input: Inputs, out: &Out) -> Result<Done, Fail> {
    let args = Args(&task.args);
    // Раньше аргументов: у незнакомого действия они могут быть любыми.
    if !["list", "stat", "read", "write", "mkdir", "rename", "delete"]
        .contains(&task.action.as_str())
    {
        return Err(Fail::unknown_action(&task.action));
    }
    let path = args.path("path")?;
    // Обращение к чужому серверу SMB выдаёт ему ответ NetNTLM, а эти действия
    // выполняются без подтверждения.
    if matches!(task.action.as_str(), "list" | "stat") && is_network(&path) {
        return Err(Fail::bad_args(
            "path: сетевые пути здесь не разрешены, подключите папку как диск",
        ));
    }
    match task.action.as_str() {
        "list" => list(
            &path,
            args.text("after")?,
            MAX_LIST,
            out,
            &input.cancel_flag(),
        ),
        "stat" => stat(&path),
        "read" => read(&path, out, &input),
        "write" => write::write(
            &path,
            args.0["size"]
                .as_u64()
                .ok_or_else(|| Fail::bad_args("size"))?,
            args.text("sha256")?
                .ok_or_else(|| Fail::bad_args("sha256"))?,
            args.flag("overwrite")?,
            &input,
            out,
        ),
        "mkdir" => {
            if args.flag("parents")? {
                fs::create_dir_all(&path)
            } else {
                fs::create_dir(&path)
            }
            .map_err(at(&path))?;
            Ok(Done::code(0))
        }
        "rename" => rename(&path, &args.path("to")?, args.flag("overwrite")?),
        _ => delete(&path, args.flag("recursive")?, &input.cancel_flag()),
    }
}

struct Args<'a>(&'a Value);

impl<'a> Args<'a> {
    fn text(&self, name: &str) -> Result<Option<&'a str>, Fail> {
        match self.0.get(name) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(s)) => Ok(Some(s)),
            Some(_) => Err(Fail::bad_args(name)),
        }
    }

    fn flag(&self, name: &str) -> Result<bool, Fail> {
        match self.0.get(name) {
            None | Some(Value::Null) => Ok(false),
            Some(Value::Bool(b)) => Ok(*b),
            Some(_) => Err(Fail::bad_args(name)),
        }
    }

    /// Только полный путь: рабочий каталог модуля пользователю неизвестен.
    fn path(&self, name: &str) -> Result<PathBuf, Fail> {
        let text = self.text(name)?.ok_or_else(|| Fail::bad_args(name))?;
        // Иначе `//?/GLOBALROOT` разбирается как сервер с именем `?`.
        let text = if cfg!(windows) {
            text.replace('/', "\\")
        } else {
            text.to_owned()
        };
        // Сборка из частей убирает черту в конце: `ссылка/` означала бы каталог за ссылкой,
        // и `delete` стёр бы его содержимое.
        let path: PathBuf = Path::new(&text).components().collect();
        let device = match prefix(&path) {
            Some(Prefix::DeviceNS(_) | Prefix::Verbatim(_)) => true,
            Some(Prefix::UNC(server, _) | Prefix::VerbatimUNC(server, _)) => {
                server == "?" || server == "."
            }
            _ => false,
        };
        if !path.is_absolute() || device || text.contains('\0') {
            return Err(Fail::bad_args(format!("{name}: нужен полный путь")));
        }
        Ok(path)
    }
}

fn prefix(path: &Path) -> Option<Prefix<'_>> {
    match path.components().next() {
        Some(Component::Prefix(p)) => Some(p.kind()),
        _ => None,
    }
}

fn is_network(path: &Path) -> bool {
    matches!(
        prefix(path),
        Some(Prefix::UNC(..) | Prefix::VerbatimUNC(..))
    )
}

/// Ошибка ОС с путём и кодом протокола.
fn at(path: &Path) -> impl Fn(io::Error) -> Fail + '_ {
    move |e| {
        let code = match e.kind() {
            ErrorKind::PermissionDenied => "no_privilege",
            ErrorKind::NotFound
            | ErrorKind::AlreadyExists
            | ErrorKind::NotADirectory
            | ErrorKind::IsADirectory
            | ErrorKind::DirectoryNotEmpty
            | ErrorKind::InvalidInput
            | ErrorKind::InvalidFilename => "bad_args",
            _ => "internal",
        };
        Fail::new(code, format!("{}: {e}", path.display()))
    }
}

fn cancelled() -> Fail {
    Fail::internal("отменено")
}

fn unix_time(t: io::Result<SystemTime>) -> Option<u64> {
    let d = t.ok()?.duration_since(SystemTime::UNIX_EPOCH).ok()?;
    Some(d.as_secs())
}

fn kind(t: FileType) -> &'static str {
    if t.is_symlink() {
        "symlink"
    } else if t.is_dir() {
        "dir"
    } else if t.is_file() {
        "file"
    } else {
        "other"
    }
}

fn describe(name: &str, m: &Metadata) -> Value {
    json!({
        "name": name,
        "type": kind(m.file_type()),
        "size": m.len(),
        "modified": unix_time(m.modified()),
    })
}

/// Отдаёт имена по алфавиту после `after`: большой каталог читается за несколько задач.
fn list(
    path: &Path,
    after: Option<&str>,
    max: usize,
    out: &Out,
    cancel: &CancelFlag,
) -> Result<Done, Fail> {
    // Храним только наименьшие имена: каталог может быть любого размера, а запись
    // в ответе длиннее 32 байт, и больше всё равно не уместится.
    let keep = max / 32;
    let mut names = BTreeSet::new();
    let mut truncated = false;
    for entry in fs::read_dir(path).map_err(at(path))? {
        if cancel.is_set() {
            return Err(cancelled());
        }
        let name = entry.map_err(at(path))?.file_name();
        let text = name.to_string_lossy().into_owned();
        if after.is_some_and(|a| text.as_str() <= a) {
            continue;
        }
        names.insert((text, name));
        if names.len() > keep {
            names.pop_last();
            truncated = true;
        }
    }
    let mut entries = Vec::new();
    let mut size = 0;
    for (text, name) in &names {
        if cancel.is_set() {
            return Err(cancelled());
        }
        // Файл могли удалить, пока читали каталог.
        let Ok(m) = fs::symlink_metadata(path.join(name)) else {
            continue;
        };
        let entry = describe(text, &m);
        size += entry.to_string().len() + 1;
        if size > max {
            truncated = true;
            break;
        }
        entries.push(entry);
    }
    let count = entries.len();
    let result = json!({"entries": entries, "count": count, "truncated": truncated});
    let text = result.to_string();
    if text.len() <= MAX_RESULT {
        return Ok(Done::result(result));
    }
    // Без `artifact` сервер сам положит содержимое потока в `result`.
    out.data(RESULT, text.as_bytes())?;
    out.eof(RESULT)?;
    Ok(Done::code(0))
}

fn stat(path: &Path) -> Result<Done, Fail> {
    let m = fs::symlink_metadata(path).map_err(at(path))?;
    let name = path.file_name().unwrap_or(path.as_os_str());
    let mut v = describe(&name.to_string_lossy(), &m);
    v["created"] = json!(unix_time(m.created()));
    v["readonly"] = json!(m.permissions().readonly());
    if m.is_symlink() {
        v["target"] = json!(fs::read_link(path).ok().map(|t| t.display().to_string()));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        v["mode"] = json!(m.mode() & 0o7777);
        v["uid"] = json!(m.uid());
        v["gid"] = json!(m.gid());
    }
    Ok(Done::result(v))
}

fn read(path: &Path, out: &Out, input: &Inputs) -> Result<Done, Fail> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // Иначе открытие именованного канала ждало бы второй стороны.
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file: File = options.open(path).map_err(at(path))?;
    let meta = file.metadata().map_err(at(path))?;
    if !meta.is_file() {
        return Err(Fail::bad_args(format!("{}: не файл", path.display())));
    }
    let size = meta.len();
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    out.event(
        "artifact",
        json!({"stream": RESULT, "name": artifact_name(&name), "size": size}),
    )?;
    // Файл мог вырасти: отдаём ровно объявленный размер.
    let mut file = file.take(size);
    let mut buf = vec![0; homectl_module_sdk::MAX_DATA];
    let mut sent = 0;
    while sent < size {
        if input.cancelled() {
            return Err(cancelled());
        }
        match file.read(&mut buf) {
            Ok(0) => return Err(Fail::internal("файл стал короче во время чтения")),
            Ok(n) => {
                out.data(RESULT, &buf[..n])?;
                sent += n as u64;
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(at(path)(e)),
        }
    }
    out.eof(RESULT)?;
    Ok(Done::result(json!({"size": size})))
}

/// Сервер отклоняет имена с разделителями, `..`, управляющими символами и длиннее 255 байт.
fn artifact_name(name: &str) -> String {
    let mut clean = String::new();
    for c in name.chars() {
        let bad = c.is_control() || c == '/' || c == '\\' || (c == '.' && clean.ends_with('.'));
        let c = if bad { '_' } else { c };
        if clean.len() + c.len_utf8() > 255 {
            break;
        }
        clean.push(c);
    }
    clean
}

/// Без `overwrite` ничего не затирает. Проверка не атомарна с самим переименованием:
/// рассчитана на ошибку человека, а не на гонку.
fn check_free(to: &Path, overwrite: bool) -> Result<(), Fail> {
    match fs::symlink_metadata(to) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(at(to)(e)),
        Ok(m) if m.is_dir() => Err(Fail::bad_args(format!("{}: это каталог", to.display()))),
        Ok(_) if overwrite => Ok(()),
        Ok(_) => Err(Fail::bad_args(format!("{}: уже существует", to.display()))),
    }
}

fn rename(from: &Path, to: &Path, overwrite: bool) -> Result<Done, Fail> {
    need_name(from)?;
    need_name(to)?;
    fs::symlink_metadata(from).map_err(at(from))?;
    if !only_case_changes(from, to) {
        check_free(to, overwrite)?;
    }
    fs::rename(from, to).map_err(at(from))?;
    Ok(Done::code(0))
}

/// В Windows при смене регистра имени файл сам себе кажется уже существующим.
/// `canonicalize` для сравнения не годится: он идёт по ссылкам, и ссылка совпала бы с целью.
fn only_case_changes(from: &Path, to: &Path) -> bool {
    let (Some(a), Some(b), Some(dir)) = (from.file_name(), to.file_name(), to.parent()) else {
        return false;
    };
    let lower = |s: &std::ffi::OsStr| s.to_string_lossy().to_lowercase();
    if !cfg!(windows) || from.parent() != Some(dir) || a == b || lower(a) != lower(b) {
        return false;
    }
    // Каталог может различать регистр, и тогда `to` это другой файл.
    fs::read_dir(dir).is_ok_and(|mut all| !all.any(|e| e.is_ok_and(|e| e.file_name() == b)))
}

/// Корень диска и пути на `..` не имеют имени: их нельзя удалить или переименовать.
fn need_name(path: &Path) -> Result<(), Fail> {
    if path.file_name().is_none() {
        return Err(Fail::bad_args(format!("{}: нет имени", path.display())));
    }
    Ok(())
}

/// Как `remove_dir_all`, но отмену замечает перед каждым файлом. Нужно там, где модуль живёт
/// внутри агента и убить его нельзя; от подмены каталога ссылкой на ходу, в отличие от
/// `remove_dir_all`, не защищает.
fn delete_tree(dir: &Path, cancel: &CancelFlag) -> Result<(), Fail> {
    for entry in fs::read_dir(dir).map_err(at(dir))? {
        if cancel.is_set() {
            return Err(cancelled());
        }
        let entry = entry.map_err(at(dir))?;
        let path = entry.path();
        // Тип самой ссылки, а не того, на что она указывает.
        if entry.file_type().map_err(at(&path))?.is_dir() {
            delete_tree(&path, cancel)?;
        } else {
            fs::remove_file(&path).map_err(at(&path))?;
        }
    }
    fs::remove_dir(dir).map_err(at(dir))
}

fn delete(path: &Path, recursive: bool, cancel: &CancelFlag) -> Result<Done, Fail> {
    need_name(path)?;
    let t = fs::symlink_metadata(path).map_err(at(path))?.file_type();
    #[cfg(windows)]
    let dir_link = std::os::windows::fs::FileTypeExt::is_symlink_dir(&t);
    #[cfg(not(windows))]
    let dir_link = false;
    if dir_link {
        // Удаляется сама ссылка, каталог за ней остаётся.
        fs::remove_dir(path)
    } else if !t.is_dir() {
        fs::remove_file(path)
    } else if recursive && cfg!(target_os = "android") {
        return delete_tree(path, cancel).map(|()| Done::code(0));
    } else if recursive {
        fs::remove_dir_all(path)
    } else {
        fs::remove_dir(path)
    }
    .map_err(at(path))?;
    Ok(Done::code(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn tree_is_deleted_without_following_links() {
        let root = std::env::temp_dir().join(format!("homectl-tree-{}", std::process::id()));
        let (dir, other) = (root.join("dir"), root.join("other"));
        fs::create_dir_all(dir.join("a/b")).unwrap();
        fs::create_dir_all(&other).unwrap();
        for f in [dir.join("1"), dir.join("a/b/2"), other.join("keep")] {
            fs::write(f, "x").unwrap();
        }
        std::os::unix::fs::symlink(&other, dir.join("a/link")).unwrap();
        delete_tree(&dir, &CancelFlag::default()).unwrap();
        assert!(!dir.exists() && other.join("keep").exists());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn artifact_names_are_safe() {
        assert_eq!(artifact_name("отчёт.zip"), "отчёт.zip");
        assert_eq!(artifact_name("a/b\\c\nd"), "a_b_c_d");
        assert!(!artifact_name("a....b").contains(".."));
        assert!(artifact_name(&"я".repeat(200)).len() <= 255);
    }

    #[test]
    fn only_full_paths() {
        let get = |p: &str| Args(&json!({ "path": p })).path("path").is_ok();
        for bad in ["", "a", "./a", "../a", "/a\0b"] {
            assert!(!get(bad), "{bad:?}");
        }
        #[cfg(unix)]
        assert!(get("/tmp/a"));
        #[cfg(windows)]
        {
            assert!(get("C:\\a") && get("C:/a") && get("\\\\?\\C:\\a"));
            for bad in [
                "C:a",
                "\\a",
                "\\\\.\\PhysicalDrive0",
                "\\\\?\\GLOBALROOT\\x",
                "//?/GLOBALROOT/Device/Null",
                "\\/?\\GLOBALROOT/Device/Null",
                "//./PhysicalDrive0",
            ] {
                assert!(!get(bad), "{bad}");
            }
        }
        assert!(Args(&json!({"path": 1})).path("path").is_err());
        assert!(Args(&json!({"f": "yes"})).flag("f").is_err());
    }

    /// Обрезка идёт по границе записи, продолжение через `after` ничего не теряет.
    #[test]
    fn list_is_cut_between_entries() {
        let dir = std::env::temp_dir().join(format!("homectl-list-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        for i in 0..50 {
            fs::write(dir.join(format!("f{i:02}")), "").unwrap();
        }
        let out = Out::new(io::sink());
        let mut seen = Vec::new();
        let mut after: Option<String> = None;
        loop {
            let done = list(&dir, after.as_deref(), 1000, &out, &CancelFlag::default());
            let v = done.unwrap().result;
            assert!(v["entries"].to_string().len() <= 1001);
            let names = v["entries"].as_array().unwrap().iter();
            seen.extend(names.map(|e| e["name"].as_str().unwrap().to_owned()));
            after = seen.last().cloned();
            if v["truncated"] == false {
                break;
            }
        }
        fs::remove_dir_all(&dir).unwrap();
        let all: Vec<String> = (0..50).map(|i| format!("f{i:02}")).collect();
        assert_eq!(seen, all);
    }

    #[test]
    fn root_has_no_name() {
        let root = std::env::temp_dir().ancestors().last().unwrap().to_owned();
        assert!(need_name(&root).is_err());
        assert!(need_name(&root.join("x").join("..")).is_err());
        assert!(need_name(&root.join("x")).is_ok());
    }
}
