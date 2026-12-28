//! Приём файла с докачкой (protocol.md, раздел 11).

use super::{at, cancelled, check_free, need_name};
use homectl_module_sdk::{json, Done, Fail, Input, Inputs, Out};
use sha2::{Digest, Sha256};
use std::{
    ffi::OsString,
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

pub fn write(
    path: &Path,
    size: u64,
    sha256: &str,
    overwrite: bool,
    input: &Inputs,
    out: &Out,
) -> Result<Done, Fail> {
    if sha256.len() != 64 || !sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(Fail::bad_args("sha256"));
    }
    need_name(path)?;
    check_free(path, overwrite)?;
    let part = part_path(path);
    let mut file = open_locked(&part)?;

    let mut offset = file.metadata().map_err(at(&part))?.len();
    let mut hash = Sha256::new();
    if offset > size {
        restart(&mut file).map_err(at(&part))?;
        offset = 0;
    }
    hash_prefix(&mut file, offset, &mut hash, input, &part)?;
    out.event(
        "resume",
        json!({"offset": offset, "sha256_prefix": hex(&hash.clone().finalize())}),
    )?;

    let mut started = false;
    loop {
        match input.recv() {
            Input::Data(bytes) => {
                started = true;
                offset += bytes.len() as u64;
                if offset > size {
                    return Err(Fail::bad_args("данных больше, чем size"));
                }
                file.write_all(&bytes).map_err(at(&part))?;
                hash.update(&bytes);
            }
            Input::Event { name, .. } if name == "resume_reset" => {
                // Посреди данных уже не понять, к чему относится сброс.
                if started {
                    return Err(Fail::bad_args("resume_reset после данных"));
                }
                restart(&mut file).map_err(at(&part))?;
                hash = Sha256::new();
                offset = 0;
            }
            Input::Event { .. } => {}
            Input::Eof => break,
            // `.part` остаётся для докачки.
            Input::Cancel => return Err(cancelled()),
        }
    }
    if offset != size {
        return Err(Fail::bad_args(format!("получено {offset} байт из {size}")));
    }
    if !hex(&hash.finalize()).eq_ignore_ascii_case(sha256) {
        // Докачивать испорченное бессмысленно.
        drop(file);
        let _ = fs::remove_file(&part);
        return Err(Fail::bad_args("sha256 не совпал, файл не записан"));
    }
    check_free(path, overwrite)?;
    #[cfg(unix)]
    if let Ok(old) = fs::metadata(path) {
        file.set_permissions(old.permissions()).map_err(at(&part))?;
    }
    file.sync_all().map_err(at(&part))?;
    // Блокировка держится до конца переименования: второй писатель не вклинится.
    fs::rename(&part, path).map_err(at(path))?;
    drop(file);
    Ok(Done::result(json!({"size": size})))
}

fn part_path(path: &Path) -> PathBuf {
    let mut p: OsString = path.into();
    p.push(".part");
    p.into()
}

fn busy(part: &Path) -> Fail {
    Fail::internal(format!("{}: файл уже записывается", part.display()))
}

/// Открывает `.part` монопольно и не идёт по ссылке, подложенной на его место.
#[cfg(unix)]
fn open_locked(part: &Path) -> Result<File, Fail> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(part)
        .map_err(at(part))?;
    match file.try_lock() {
        Ok(()) => {}
        Err(fs::TryLockError::WouldBlock) => return Err(busy(part)),
        Err(fs::TryLockError::Error(e)) => return Err(at(part)(e)),
    }
    let m = file.metadata().map_err(at(part))?;
    if !m.is_file() {
        return Err(Fail::bad_args(format!("{}: не файл", part.display())));
    }
    // Пока открывали, прежний владелец мог дописать и переименовать этот самый файл.
    match fs::symlink_metadata(part) {
        Ok(now) if (now.dev(), now.ino()) == (m.dev(), m.ino()) => Ok(file),
        _ => Err(busy(part)),
    }
}

#[cfg(windows)]
fn open_locked(part: &Path) -> Result<File, Fail> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_SHARE_READ_DELETE: u32 = 1 | 4;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const ERROR_SHARING_VIOLATION: i32 = 32;
    // Без разрешения на чужую запись открытие само служит блокировкой;
    // DELETE нужен, чтобы переименовать, не закрывая.
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .share_mode(FILE_SHARE_READ_DELETE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(part)
        .map_err(|e| match e.raw_os_error() {
            Some(ERROR_SHARING_VIOLATION) => busy(part),
            _ => at(part)(e),
        })?;
    if !file.metadata().map_err(at(part))?.is_file() {
        return Err(Fail::bad_args(format!("{}: не файл", part.display())));
    }
    Ok(file)
}

fn restart(file: &mut File) -> io::Result<()> {
    file.set_len(0)?;
    file.seek(SeekFrom::Start(0)).map(drop)
}

/// После возврата позиция файла равна `len`.
fn hash_prefix(
    file: &mut File,
    len: u64,
    hash: &mut Sha256,
    input: &Inputs,
    part: &Path,
) -> Result<(), Fail> {
    let mut buf = vec![0; 256 * 1024];
    let mut left = len;
    while left > 0 {
        if input.cancelled() {
            return Err(cancelled());
        }
        let want = left.min(buf.len() as u64) as usize;
        file.read_exact(&mut buf[..want]).map_err(at(part))?;
        hash.update(&buf[..want]);
        left -= want as u64;
    }
    Ok(())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
