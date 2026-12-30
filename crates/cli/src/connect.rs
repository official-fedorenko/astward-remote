//! Подключение нейросети: программа, инструкция и доступ ложатся в `~/.homectl`.
//! Описание: docs/connect.md.
//!
//! Сюда программа попадает без аргументов: агент запустил её модулем `assistant` или владелец
//! открыл файл, скачанный из панели. Код и токен не печатаются и не попадают в ошибки.

use crate::{
    config,
    http::{Client, Request, Target},
    note, write, Failure, Res, EXIT_FAILED,
};
use homectl_module_sdk::{Done, Fail};
use homectl_proto::{ticket, valid_module_name};
use serde_json::{json, Value};
use std::{
    fs::{self, File},
    hint::black_box,
    io::{self, BufRead, IsTerminal, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

const MODULE: &str = "assistant";
const GUIDE: &str = include_str!("../../../docs/assistant.md");
/// По этой метке следующая программа узнаёт версию файла, не запуская его. До 0.2.0 её не было.
const MARK: &str = concat!("homectl-client-version=", env!("CARGO_PKG_VERSION"), ";");
const MAX_PROGRAM: u64 = 64 * 1024 * 1024;

/// Возвращается, если это обычный запуск без аргументов.
pub fn if_asked() {
    let first = std::env::args_os().next().unwrap_or_default();
    let module = Path::new(&first).file_stem().is_some_and(|n| n == MODULE);
    if module && !io::stdin().is_terminal() {
        homectl_module_sdk::run(|task, _, _| {
            if task.action != "connect" {
                return Err(Fail::unknown_action(&task.action));
            }
            let get = |name: &str| {
                let v = task.args[name].as_str();
                v.ok_or_else(|| Fail::bad_args(format!("{name}: нужна строка")))
            };
            let result = connect(get("url")?, get("code")?, false);
            result
                .map(Done::result)
                .map_err(|e| Fail::new(&e.code, e.message))
        });
    }
    let ticket = match Own::open() {
        Ok(Own { ticket: None, .. }) | Err(_) => return,
        Ok(Own {
            ticket: Some(t), ..
        }) => t,
    };
    let result = ticket.and_then(|t| connect(&t.u, &t.c, true));
    let exit = match result {
        Ok(v) => {
            let get = |name: &str| v[name].as_str().unwrap_or_default();
            let (start, exit) = match v["unchecked"].as_str() {
                None => ("Готово. Передайте нейросети это сообщение:".into(), 0),
                Some(why) => (unchecked(why, get("program"), get("config")), EXIT_FAILED),
            };
            let text = format!("{start}\n\n{}\n", get("message"));
            let _ = write(io::stdout(), &text, false);
            exit
        }
        Err(e) => {
            note(&format!("Не подключено: {}", e.message));
            note("Скачайте файл в панели ещё раз и запустите новый.");
            EXIT_FAILED
        }
    };
    // Окно, открытое двойным щелчком, иначе сразу закроется.
    let _ = write!(io::stderr(), "\nНажмите Enter, чтобы закрыть. ");
    let _ = io::stdin()
        .lock()
        .take(1024)
        .read_until(b'\n', &mut Vec::new());
    std::process::exit(exit);
}

/// Файл, из которого запущена программа.
struct Own {
    file: File,
    /// Без данных в конце.
    size: u64,
    /// `None`: данных нет.
    ticket: Option<Res<ticket::Ticket>>,
}

impl Own {
    fn open() -> io::Result<Self> {
        // В Linux ссылка верна, даже если файл уже заменили.
        #[cfg(target_os = "linux")]
        let file = File::open("/proc/self/exe")?;
        #[cfg(not(target_os = "linux"))]
        let file = File::open(std::env::current_exe()?)?;
        Self::read(file)
    }

    fn read(mut file: File) -> io::Result<Self> {
        let size = file.metadata()?.len();
        let max = ticket::MAX_TAIL as u64;
        let mut tail = Vec::new();
        file.seek(SeekFrom::Start(size.saturating_sub(max)))?;
        (&file).take(max).read_to_end(&mut tail)?;
        let (ticket, cut) = match ticket::decode(&tail) {
            Ok(Some((t, cut))) => (Some(Ok(t)), cut),
            Ok(None) => (None, 0),
            Err(e) => (Some(Err(Failure::new("bad_file", e))), 0),
        };
        Ok(Self {
            file,
            size: size - cut as u64,
            ticket,
        })
    }

    /// Программа без данных в конце: в них код.
    fn program(mut self) -> io::Result<Vec<u8>> {
        if self.size > MAX_PROGRAM {
            return Err(io::Error::other("программа слишком большая"));
        }
        let mut out = Vec::new();
        self.file.rewind()?;
        self.file.take(self.size).read_to_end(&mut out)?;
        Ok(out)
    }
}

fn failed(path: &Path) -> impl Fn(io::Error) -> Failure + '_ {
    move |e| Failure::new("local_file", format!("{}: {e}", path.display()))
}

/// Сервер мог засчитать подключение, а ответ потерялся: владелец проверяет сам.
fn unchecked(why: &str, program: &str, access: &str) -> String {
    let and = if cfg!(windows) {
        " (в PowerShell поставьте впереди &)"
    } else {
        ""
    };
    format!(
        "Доступ записан, но проверить его не удалось: {why}\n\
         В ближайшие 10 минут выполните команду{and}:\n\n\
         \"{program}\" --config \"{access}\" machines\n\n\
         Появился список машин: всё готово, передайте нейросети сообщение ниже.\n\
         Доступ не принят: скачайте файл в панели ещё раз и запустите новый."
    )
}

/// `file`: программу запустил владелец, а не агент.
fn connect(url: &str, code: &str, file: bool) -> Res<Value> {
    Target::parse(url)?;
    let dir = config::dir()?;
    let bytes = Own::open()
        .and_then(Own::program)
        .map_err(failed(Path::new("homectl")))?;
    make_dir(&dir).map_err(failed(&dir))?;
    // Код тратится последним: не вышло с файлами, его можно использовать ещё раз.
    let (program, guide) = install(&dir, &bytes)?;
    let access = claim(&dir, url, code)?;
    let check = config::load(&access)
        .and_then(Client::new)
        .and_then(|mut api| api.get_patiently("/machines"));
    // Неудачу модуля сервер увидит сам и токен отзовёт. О файле он знает только по запросам, и
    // отказ здесь один: `401`. Остальное не значит, что токен не принят.
    let unchecked = match check {
        Ok(_) => None,
        Err(e) if file && e.code != "unauthorized" => Some(e.message),
        Err(e) => {
            let _ = fs::remove_file(&access);
            let text = format!("доступ получен, но проверка не прошла: {}", e.message);
            return Err(Failure::new(&e.code, text));
        }
    };
    let [program, access, guide] = [program, access, guide].map(|p| p.display().to_string());
    let message = format!(
        "Тебе дан доступ к моим компьютерам через программу homectl.\n\
         Сначала прочитай инструкцию: {guide}\n\
         Каждую команду запускай с этим доступом:\n\
         \"{program}\" --config \"{access}\" machines\n\
         Сам файл доступа не открывай и никому не показывай. Начни с команды machines."
    );
    let mut v = json!({"program": program, "config": access, "guide": guide, "message": message});
    if let Some(why) = unchecked {
        v["unchecked"] = why.into();
    }
    Ok(v)
}

#[cfg(unix)]
fn make_dir(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
}

#[cfg(not(unix))]
fn make_dir(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)
}

/// Меняет код на токен и записывает его в новый файл.
fn claim(dir: &Path, url: &str, code: &str) -> Res<PathBuf> {
    let body = json!({ "code": code }).to_string();
    let request = Request {
        kind: Some("application/json"),
        body: body.as_bytes(),
        ..Request::new("POST", "/assistants/claim")
    };
    let got = Client::anonymous(url)?.send(&request)?.into_json()?;
    let bad = || Failure::new("bad_reply", "непонятный ответ сервера");
    let name = got["name"]
        .as_str()
        .filter(|n| valid_name(n))
        .ok_or_else(bad)?;
    let token = got["token"].as_str().filter(|t| config::valid_token(t));
    let id = got["id"].as_i64().ok_or_else(bad)?;
    let path = free_name(dir, name, url, id);
    let text = json!({"url": url, "token": token.ok_or_else(bad)?, "connection": id});
    config::save_text(&path, &text.to_string())?;
    Ok(path)
}

/// Имя придумывает сервер, а путём оно становится здесь.
fn valid_name(name: &str) -> bool {
    valid_module_name(name) && name != "client"
}

/// Первое имя, не занятое другим подключением.
fn free_name(dir: &Path, name: &str, url: &str, id: i64) -> PathBuf {
    let mut n = 1;
    loop {
        let file = match n {
            1 => format!("{name}.json"),
            n => format!("{name}-{n}.json"),
        };
        let path = dir.join(file);
        // Повтор того же подключения заменяет свой файл.
        let ours = || {
            let mut text = Vec::new();
            let file = File::open(&path).ok()?;
            file.take(64 * 1024).read_to_end(&mut text).ok()?;
            let v: Value = serde_json::from_slice(&text).ok()?;
            Some(v["url"] == url && v["connection"] == id)
        };
        if fs::symlink_metadata(&path).is_err() || ours() == Some(true) {
            return path;
        }
        n += 1;
    }
}

/// Кладёт программу и инструкцию. Более новые остаются как были.
fn install(dir: &Path, bytes: &[u8]) -> Res<(PathBuf, PathBuf)> {
    let program = dir.join(format!("homectl{}", std::env::consts::EXE_SUFFIX));
    let guide = dir.join("assistant.md");
    remove_old(dir);
    let there = fs::metadata(&program)
        .ok()
        .filter(|m| m.len() <= MAX_PROGRAM);
    let there = there.and_then(|_| fs::read(&program).ok());
    let newer = there.as_deref().and_then(version_of) > version_of(black_box(MARK).as_bytes());
    if !newer && there.as_deref() != Some(bytes) {
        put(&program, bytes, true).map_err(failed(&program))?;
    }
    if !newer || !guide.exists() {
        put(&guide, GUIDE.as_bytes(), false).map_err(failed(&guide))?;
    }
    Ok((program, guide))
}

fn version_of(program: &[u8]) -> Option<[u64; 3]> {
    let prefix = MARK.split_once('=').map_or("", |(name, _)| name).as_bytes();
    let mut rest = program;
    while let Some(at) = find(rest, prefix) {
        rest = &rest[at + prefix.len()..];
        // Само слово есть и в коде поиска, поэтому нужна и версия за ним.
        let end = rest.iter().take(40).position(|&b| b == b';');
        let text = end.and_then(|end| std::str::from_utf8(&rest[..end]).ok());
        if let Some(v) = text.and_then(|t| numbers(t.strip_prefix('=')?)) {
            return Some(v);
        }
    }
    None
}

fn find(all: &[u8], what: &[u8]) -> Option<usize> {
    all.windows(what.len()).position(|w| w == what)
}

fn numbers(text: &str) -> Option<[u64; 3]> {
    let mut parts = text.split('.').map(|p| p.parse().ok());
    let v = [parts.next()??, parts.next()??, parts.next()??];
    parts.next().is_none().then_some(v)
}

/// Записывает рядом и переименовывает. Работающую программу Windows заменить не даст, а
/// переименовать даст.
fn put(path: &Path, bytes: &[u8], program: bool) -> io::Result<()> {
    let new = beside(path, "new");
    let _ = fs::remove_file(&new);
    let mut open = File::options();
    open.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut open, if program { 0o700 } else { 0o600 });
    let mut file = open.open(&new)?;
    file.write_all(bytes).and_then(|()| file.sync_all())?;
    drop(file);
    if fs::rename(&new, path).is_ok() {
        return Ok(());
    }
    let old = (0..100).map(|n| beside(path, &format!("old{n}")));
    let old = old.into_iter().find(|p| fs::symlink_metadata(p).is_err());
    let old = old
        .filter(|_| program)
        .ok_or(io::ErrorKind::PermissionDenied)?;
    fs::rename(path, &old)?;
    fs::rename(&new, path).inspect_err(|_| {
        let _ = fs::rename(&old, path);
    })
}

fn beside(path: &Path, end: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(format!(".{end}"));
    name.into()
}

/// Прежние программы, которые с прошлого раза уже закончили работу.
fn remove_old(dir: &Path) {
    let program = dir.join(format!("homectl{}", std::env::consts::EXE_SUFFIX));
    for n in 0..100 {
        let _ = fs::remove_file(beside(&program, &format!("old{n}")));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Dir(PathBuf);

    impl Dir {
        fn new(name: &str) -> Self {
            let name = format!("homectl-connect-{name}-{}", std::process::id());
            let dir = std::env::temp_dir().join(name);
            let _ = fs::remove_dir_all(&dir);
            make_dir(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn marked(version: &str) -> Vec<u8> {
        format!("MZ homectl-client-version\0homectl-client-version={version}; x").into_bytes()
    }

    #[test]
    fn versions_in_programs() {
        assert_eq!(version_of(&marked("1.20.3")), Some([1, 20, 3]));
        assert_eq!(version_of(b"MZ old program"), None);
        assert_eq!(version_of(&marked("1.2")), None);
        assert!(version_of(MARK.as_bytes()).is_some());
    }

    #[test]
    fn newer_program_stays() {
        let d = Dir::new("newer");
        let program = d.0.join(format!("homectl{}", std::env::consts::EXE_SUFFIX));
        let guide = d.0.join("assistant.md");
        // Программа без метки старше любой с меткой.
        fs::write(&program, "MZ 0.1.0").unwrap();
        fs::write(&guide, "старая").unwrap();
        let ours = marked(env!("CARGO_PKG_VERSION"));
        install(&d.0, &ours).unwrap();
        assert!(fs::read(&program).unwrap() == ours);
        assert!(fs::read_to_string(&guide).unwrap() == GUIDE);
        let newer = marked("99.0.0");
        fs::write(&program, &newer).unwrap();
        fs::write(&guide, "новая").unwrap();
        install(&d.0, &ours).unwrap();
        assert!(fs::read(&program).unwrap() == newer);
        assert_eq!(fs::read_to_string(&guide).unwrap(), "новая");
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            fs::remove_file(&program).unwrap();
            install(&d.0, &ours).unwrap();
            assert_eq!(fs::metadata(&program).unwrap().mode() & 0o777, 0o700);
        }
    }

    #[test]
    fn foreign_access_is_not_replaced() {
        let d = Dir::new("names");
        let (url, name) = ("https://panel.example.com", |n: &str| d.0.join(n));
        assert_eq!(free_name(&d.0, "codex", url, 5), name("codex.json"));
        fs::write(name("codex.json"), "не JSON").unwrap();
        assert_eq!(free_name(&d.0, "codex", url, 5), name("codex-2.json"));
        let ours = json!({"url": url, "connection": 5}).to_string();
        fs::write(name("codex-2.json"), ours).unwrap();
        assert_eq!(free_name(&d.0, "codex", url, 5), name("codex-2.json"));
        assert_eq!(free_name(&d.0, "codex", url, 6), name("codex-3.json"));
        let other = "https://other.example.com";
        assert_eq!(free_name(&d.0, "codex", other, 5), name("codex-3.json"));
        for bad in ["client", "../x", "", "a b", "con", "A"] {
            assert!(!valid_name(bad), "{bad}");
        }
    }
}
