//! Установка и удаление модулей (docs/protocol.md, раздел 9; docs/plugins.md, «Каталог»).
//!
//! Новый модуль собирается в `.new-<имя>`, старый на время замены уходит в `.old-<имя>`.

use super::{core::Cancelled, fail, installed, installed::Installed, Shared};
use crate::{log, transfer::Ask};
use homectl_manifest::{host_target, Manifest};
use homectl_proto::{valid_module_name, TaskError};
use serde_json::{json, Value};
use std::{
    collections::HashSet,
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::Path,
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

const NEW: &str = ".new-";
const OLD: &str = ".old-";
/// Только что убитый модуль Windows отпускает не сразу.
const BUSY: Duration = Duration::from_secs(3);
/// Процесс модуля, переживший свою задачу: значок возле часов уходит через 15 секунд.
const LEFTOVER: Duration = Duration::from_secs(20);

/// Две задачи с одним модулем писали бы в один каталог.
static WORKING: Mutex<Option<HashSet<std::path::PathBuf>>> = Mutex::new(None);

struct Claim(std::path::PathBuf);

impl Claim {
    fn take(dir: std::path::PathBuf) -> Result<Self, TaskError> {
        let mut w = WORKING.lock().unwrap_or_else(|e| e.into_inner());
        if w.get_or_insert_default().insert(dir.clone()) {
            Ok(Self(dir))
        } else {
            Err(fail("internal", "этот модуль уже ставится или удаляется"))
        }
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        let mut w = WORKING.lock().unwrap_or_else(|e| e.into_inner());
        w.get_or_insert_default().remove(&self.0);
    }
}

/// После сбоя: незаконченная установка выбрасывается, прерванная замена откатывается.
pub fn recover(dir: &Path) {
    let Ok(list) = fs::read_dir(dir) else {
        return;
    };
    for name in list
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
    {
        let old = name.strip_prefix(OLD).filter(|n| valid_module_name(n));
        let result = match old {
            Some(n) if !dir.join(n).exists() => fs::rename(dir.join(&name), dir.join(n)),
            Some(_) => fs::remove_dir_all(dir.join(&name)),
            None if name.starts_with(NEW) => fs::remove_dir_all(dir.join(&name)),
            None => continue,
        };
        if let Err(e) = result {
            log!("каталог модулей: {}: {e}", log::clean(&name, 64));
        }
    }
}

fn internal(what: &str) -> impl Fn(io::Error) -> TaskError + '_ {
    move |e| fail("internal", format!("{what}: {e}"))
}

pub fn install(s: &Shared, args: &Value, cancelled: &Cancelled) -> Result<Value, TaskError> {
    let bad = |e: String| fail("bad_args", e);
    let text = args["manifest"]
        .as_str()
        .ok_or_else(|| bad("нужен manifest".into()))?;
    let signature = match &args["signature"] {
        Value::Null => None,
        Value::String(t) if t.len() <= 256 => Some(t.trim().to_owned()),
        _ => return Err(bad("неверная signature".into())),
    };
    // Имя берётся из самого манифеста, доверие к нему решает `open` ниже.
    let name = Manifest::parse(text.as_bytes())
        .map_err(|e| bad(e.to_string()))?
        .name;
    let (m, signed) = installed::open_manifest(text, signature.as_deref(), &name)
        .map_err(|e| bad(e.to_string()))?;
    m.check_target(host_target())
        .map_err(|e| bad(e.to_string()))?;
    s.check_policy(&name, signed)?;

    let _claim = Claim::take(s.dir.join(&name))?;
    let present = s.installed().get(&name).cloned();
    let version = m.version.to_string();
    if let Some(p) = &present {
        if m.version < p.manifest.version {
            let have = p.manifest.version.to_string();
            return Err(bad(format!("уже стоит более новая версия {have}")));
        }
        if p.text == text && p.signature == signature && p.check().is_ok() {
            return Ok(json!({"name": name, "version": version, "changed": false}));
        }
    }
    // Иначе старую версию с дырой ставили бы, сначала удалив новую.
    if let Some(top) = s
        .data
        .top_version(&name)
        .map_err(internal("versions.json"))?
    {
        if m.version < top {
            let text = format!("уже ставилась версия {top}; разрешить старую можно только на самой машине, в versions.json");
            return Err(bad(text));
        }
    }

    let new = s.dir.join(format!("{NEW}{name}"));
    let result = fetch(s, &m, text, signature.as_deref(), &new, cancelled).and_then(|()| {
        // Последняя проверка тем же кодом, что и при запуске агента.
        let checked = Installed::open(&new, &name).map_err(internal("проверка"))?;
        if cancelled.is_set() {
            return Err(fail("internal", "отменено"));
        }
        replace(&s.dir, &name, Some(&new), present.as_deref())?;
        Ok(checked.moved(s.dir.join(&name)))
    });
    let installed = result.inspect_err(|_| {
        let _ = fs::remove_dir_all(&new);
    })?;
    s.set(&name, Some(installed));
    s.transfers.ask(Ask::Modules);
    // Не вышло сейчас: удаление модуля запишет версию или откажет.
    if let Err(e) = s.data.raise_version(&name, &m.version) {
        log!("версия модуля {name} не записана: {e}");
    }
    log!("модуль {name} {version} установлен");
    Ok(json!({"name": name, "version": version, "changed": true}))
}

fn fetch(
    s: &Shared,
    m: &Manifest,
    text: &str,
    signature: Option<&str>,
    dir: &Path,
    cancelled: &Cancelled,
) -> Result<(), TaskError> {
    let io = internal("запись модуля");
    let _ = fs::remove_dir_all(dir);
    fs::create_dir_all(dir).map_err(&io)?;
    let mut open = OpenOptions::new();
    open.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut open, 0o755);
    let mut binary = open
        .open(dir.join(installed::binary_name(&m.name)))
        .map_err(&io)?;
    s.transfers
        .fetch(&m.sha256, m.size, &mut binary, || cancelled.is_set())
        .map_err(internal("загрузка"))?;
    binary.sync_all().map_err(&io)?;
    drop(binary);
    write(&dir.join("manifest.json"), text.as_bytes()).map_err(&io)?;
    if let Some(sig) = signature {
        write(&dir.join("manifest.sig"), sig.as_bytes()).map_err(&io)?;
    }
    sync_dir(dir).map_err(&io)
}

fn write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut f = File::create(path)?;
    f.write_all(bytes)?;
    f.sync_all()
}

#[cfg(unix)]
fn sync_dir(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}
#[cfg(not(unix))]
fn sync_dir(_: &Path) -> io::Result<()> {
    Ok(())
}

pub fn remove(s: &Shared, args: &Value, _: &Cancelled) -> Result<Value, TaskError> {
    let name = args["name"]
        .as_str()
        .filter(|n| valid_module_name(n))
        .ok_or_else(|| fail("bad_args", "неверное name"))?;
    let _claim = Claim::take(s.dir.join(name))?;
    if !s.dir.join(name).is_dir() {
        return Err(fail("unknown_module", name));
    }
    let present = s.installed().get(name).cloned();
    if let Some(m) = &present {
        let saved = s.data.raise_version(name, &m.manifest.version);
        saved.map_err(internal("versions.json"))?;
    }
    replace(&s.dir, name, None, present.as_deref())?;
    s.set(name, None);
    s.transfers.ask(Ask::Modules);
    log!("модуль {name} удалён");
    Ok(Value::Null)
}

/// Ставит `new` на место модуля или, если его нет, просто убирает модуль.
fn replace(
    dir: &Path,
    name: &str,
    new: Option<&Path>,
    present: Option<&Installed>,
) -> Result<(), TaskError> {
    // Удаляемый уходит в `.new-`: такой каталог `recover` не вернёт на место.
    let prefix = if new.is_some() { OLD } else { NEW };
    let (to, old) = (dir.join(name), dir.join(format!("{prefix}{name}")));
    let _ = fs::remove_dir_all(&old);
    let had = to.exists();
    if had {
        rename(&to, &old, present)?;
    }
    if let Some(new) = new {
        if let Err(e) = rename(new, &to, None) {
            if had {
                let _ = fs::rename(&old, &to);
            }
            return Err(e);
        }
    }
    let _ = sync_dir(dir);
    // Не вышло сейчас: уберёт `recover` при следующем запуске.
    let _ = fs::remove_dir_all(&old);
    Ok(())
}

/// ERROR_ACCESS_DENIED и ERROR_SHARING_VIOLATION.
fn is_busy(e: &io::Error) -> bool {
    cfg!(windows) && matches!(e.raw_os_error(), Some(5 | 32))
}

/// Windows не даёт переименовать каталог, пока из него работает программа. Завершать её нельзя,
/// даже если её задача кончилась: значок возле часов может держать запрет «Остановить».
fn rename(from: &Path, to: &Path, module: Option<&Installed>) -> Result<(), TaskError> {
    let since = Instant::now();
    let limit = || match module {
        Some(m) if Arc::strong_count(&m.busy) == 1 => LEFTOVER,
        _ => BUSY,
    };
    loop {
        match fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(e) if is_busy(&e) && since.elapsed() < limit() => {
                thread::sleep(Duration::from_millis(50));
            }
            Err(e) if is_busy(&e) => {
                let text = "модуль ещё работает: завершите его задачу или подождите и повторите";
                return Err(fail("module_busy", text));
            }
            Err(e) => return Err(internal("замена модуля")(e)),
        }
    }
}
