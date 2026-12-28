//! Передача файлов: `get`, `screenshot`, `put`.

use crate::{
    args::PutTarget,
    http::{encode, Client, Request, Retry},
    note, show,
    task::{self, TaskOptions, What},
    Failure, Output, Res,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
};

/// Предел одного `PUT` в протоколе.
const CHUNK: u64 = 4 * 1024 * 1024;

fn failed(path: &Path) -> impl Fn(io::Error) -> Failure + '_ {
    move |e| Failure::new("local_file", format!("{}: {e}", path.display()))
}

pub fn image_format(path: &Path) -> Res<&'static str> {
    let ext = path.extension().unwrap_or_default().to_ascii_lowercase();
    match ext.to_str() {
        Some("png") => Ok("png"),
        Some("jpg" | "jpeg") => Ok("jpeg"),
        _ => Err(Failure::usage("имя снимка кончается на .png или .jpg")),
    }
}

/// Файл рядом с целью; удаляется, если дело не дошло до переименования.
struct Temp {
    path: PathBuf,
    kept: bool,
}

impl Temp {
    fn create(target: &Path) -> Res<(Self, File)> {
        // Без имени цели: вместе с добавкой длинное имя не поместилось бы.
        let mut unique = [0u8; 8];
        getrandom::fill(&mut unique)
            .map_err(|e| Failure::new("random", format!("нет случайных чисел: {e}")))?;
        let path = target.with_file_name(format!(".homectl-{:016x}", u64::from_ne_bytes(unique)));
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(failed(&path))?;
        Ok((Self { path, kept: false }, file))
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        if !self.kept {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn check_target(path: &Path, overwrite: bool) -> Res<()> {
    let text = match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(failed(path)(e)),
        Ok(m) if m.is_dir() => "это каталог, укажите имя файла",
        // Устройство вроде /dev/null заменилось бы обычным файлом.
        Ok(m) if !m.is_file() && !(m.is_symlink() && replaceable_link(path)) => {
            "это не обычный файл"
        }
        Ok(_) if overwrite => return Ok(()),
        Ok(_) => "уже существует, нужен --overwrite",
    };
    let text = format!("{}: {text}", path.display());
    Err(Failure::new("local_file", text))
}

/// Ссылка на файл или в никуда. Ссылки в `/dev` (`stdout`, `fd`) нужны другим программам,
/// на что бы они сейчас ни вели.
fn replaceable_link(path: &Path) -> bool {
    let dir = path.parent().and_then(|d| fs::canonicalize(d).ok());
    if cfg!(unix) && dir.is_some_and(|d| d.starts_with("/dev")) {
        return false;
    }
    match fs::metadata(path) {
        Ok(target) => target.is_file(),
        Err(e) => e.kind() == io::ErrorKind::NotFound,
    }
}

/// Выполняет действие и сохраняет его единственный артефакт в `local`.
/// Имя артефакта придумал удалённый компьютер, поэтому в путь оно не попадает.
pub fn fetch(
    api: &mut Client,
    machine: &str,
    what: What,
    local: &Path,
    overwrite: bool,
    options: &TaskOptions,
) -> Res<Output> {
    // Место проверяется заранее, чтобы не беспокоить владельца подтверждением зря.
    check_target(local, overwrite)?;
    // `file` объявлен позже и закроется раньше: открытый файл Windows не удалит.
    let (mut temp, mut file) = Temp::create(local)?;

    let id = task::start(api, machine, what, None, options)?;
    let t = task::wait(api, id)?;
    task::check(&t)?;
    let bad = || Failure::new("bad_reply", "сервер неверно описал файл");
    let [artifact] = t["artifacts"].as_array().map_or(&[][..], Vec::as_slice) else {
        return Err(bad());
    };
    let name = artifact["name"].as_str().ok_or_else(bad)?;
    let size = artifact["size"].as_u64().ok_or_else(bad)?;
    let path = format!("/tasks/{id}/artifacts/{}", encode(name));

    let mut retry = Retry::new();
    loop {
        file.set_len(0)
            .and_then(|()| file.seek(SeekFrom::Start(0)))
            .map_err(failed(&temp.path))?;
        match api.download(&path, &mut file, size) {
            Ok(r) if r.status == 200 => break,
            Ok(r) if r.temporary() => retry.pause(r.failure())?,
            Ok(r) => return Err(r.failure()),
            Err(e) => retry.pause(e.into())?,
        }
    }
    let got = file.stream_position().map_err(failed(&temp.path))?;
    if got != size {
        let text = format!("получено {got} байт из {size}");
        return Err(Failure::new("bad_reply", text));
    }
    file.sync_all().map_err(failed(&temp.path))?;
    drop(file);
    check_target(local, overwrite)?;
    fs::rename(&temp.path, local).map_err(failed(local))?;
    temp.kept = true;
    let shown = local.display().to_string();
    Ok(Output::new(
        json!({"id": id, "path": shown, "size": size}),
        format!("{shown}: {}\n", show::size(size)),
    ))
}

pub fn put(
    api: &mut Client,
    target: PutTarget,
    local: &Path,
    overwrite: bool,
    options: &TaskOptions,
) -> Res<Output> {
    let mut file = File::open(local).map_err(failed(local))?;
    let meta = file.metadata().map_err(failed(local))?;
    if !meta.is_file() {
        let text = format!("{}: это не файл", local.display());
        return Err(Failure::new("local_file", text));
    }
    let (id, size, from) = match target {
        PutTarget::New { machine, remote } => {
            let (size, sha256) = hash(&mut file).map_err(failed(local))?;
            let args = json!({"path": remote, "overwrite": overwrite});
            let input = json!({"size": size, "sha256": sha256});
            let what = ("files", "write", args);
            let id = task::start(api, &machine, what, Some(input), options)?;
            (id, size, 0)
        }
        PutTarget::Resume(id) => {
            check_resumed(id, &api.get_patiently(&format!("/tasks/{id}"))?)?;
            // Файл уже принят: останется дождаться итога.
            (id, meta.len(), accepted(api, id)?.unwrap_or(meta.len()))
        }
    };
    let before = from == size && size > 0;
    upload(api, id, &mut file, local, size, from).map_err(|mut e| {
        if e.code == "network" {
            let name = local.display();
            e.message += &format!(". Продолжить: homectl put --resume {id} \"{name}\"");
        }
        e
    })?;
    if options.no_wait {
        return Ok(task::started(id));
    }
    let t = task::wait(api, id)?;
    task::check(&t)?;
    let text = if before {
        "файл был принят раньше, задача выполнена\n".to_owned()
    } else {
        format!("отправлено: {}\n", show::size(size))
    };
    Ok(Output::new(t, text))
}

/// Под ошибочным номером может быть любая задача, и её успех ничего не говорит о файле.
fn check_resumed(id: u64, t: &Value) -> Res<()> {
    if (t["module"].as_str(), t["action"].as_str()) != (Some("files"), Some("write")) {
        let text = format!("задача {id} не отправка файла, проверьте номер");
        return Err(Failure::new("bad_task", text));
    }
    let state = show::field(t, "state");
    if task::is_final(&state) {
        let text = format!(
            "задача {id} уже закончена ({state}), файл сейчас не отправлялся. Подробнее: homectl task {id}"
        );
        return Err(Failure::new("already_finished", text));
    }
    Ok(())
}

fn hash(file: &mut File) -> io::Result<(u64, String)> {
    let mut hash = Sha256::new();
    let mut buf = vec![0; 256 * 1024];
    let mut size = 0;
    loop {
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                hash.update(&buf[..n]);
                size += n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    let hex = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
    Ok((size, hex))
}

/// Сколько байт сервер уже принял. `None`: файл ему больше не нужен, запись о нём
/// удаляется вместе с окончанием задачи. Почему, скажет её состояние.
fn accepted(api: &mut Client, id: u64) -> Res<Option<u64>> {
    match api.get_patiently(&format!("/tasks/{id}/input")) {
        Ok(v) => v["offset"]
            .as_u64()
            .map(Some)
            .ok_or_else(|| Failure::new("bad_reply", "сервер не назвал смещение")),
        Err(e) if NOT_NEEDED.contains(&e.code.as_str()) => Ok(None),
        Err(e) => Err(e),
    }
}

const NOT_NEEDED: [&str; 2] = ["not_found", "not_awaiting_input"];

fn upload(
    api: &mut Client,
    id: u64,
    file: &mut File,
    local: &Path,
    size: u64,
    mut offset: u64,
) -> Res<()> {
    let path = format!("/tasks/{id}/input");
    let mut buf = Vec::new();
    let mut retry = Retry::new();
    // Куда нас поправил сервер. Второй раз подряд туда же: дело не движется.
    let mut corrected = None;
    while offset < size {
        let len = CHUNK.min(size - offset);
        buf.resize(len as usize, 0);
        file.seek(SeekFrom::Start(offset))
            .and_then(|_| file.read_exact(&mut buf))
            .map_err(failed(local))?;
        let reply = api.send(&Request {
            kind: Some("application/octet-stream"),
            range: Some(format!("bytes {offset}-{}/{size}", offset + len - 1)),
            body: &buf,
            ..Request::new("PUT", &path)
        });
        let next = match reply {
            Ok(r) if r.ok() => {
                retry = Retry::new();
                corrected = None;
                Some(offset + len)
            }
            Ok(r) => {
                let v = r.json();
                match (r.status, v["offset"].as_u64(), v["error"]["code"].as_str()) {
                    (409, Some(real), _) => {
                        if corrected.replace(real) == Some(real) {
                            let text = "сервер не принимает файл дальше";
                            return Err(Failure::new("bad_reply", text));
                        }
                        Some(real)
                    }
                    (404 | 409, _, Some(code)) if NOT_NEEDED.contains(&code) => None,
                    // Кусок с оборванного соединения сервер ещё дописывает.
                    (409, _, Some("busy")) => {
                        retry.pause(r.failure())?;
                        accepted(api, id)?
                    }
                    _ if r.temporary() => {
                        retry.pause(r.failure())?;
                        accepted(api, id)?
                    }
                    _ => return Err(r.failure()),
                }
            }
            Err(e) => {
                retry.pause(e.into())?;
                accepted(api, id)?
            }
        };
        let Some(next) = next else {
            return Ok(());
        };
        offset = next;
        if size > 4 * CHUNK && offset < size {
            note(&format!("{} из {}", show::size(offset), show::size(size)));
        }
    }
    if offset > size {
        let text = "на сервере больше байт, чем в файле: файл изменился?";
        return Err(Failure::new("bad_reply", text));
    }
    Ok(())
}
