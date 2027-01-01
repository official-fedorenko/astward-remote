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
            // `.homectl-part` остаётся для докачки.
            Input::Cancel => return Err(cancelled()),
        }
    }
    if offset != size {
        return Err(Fail::bad_args(format!("получено {offset} байт из {size}")));
    }
    if !hex(&hash.finalize()).eq_ignore_ascii_case(sha256) {
        // Докачивать испорченное бессмысленно. Удаляем до снятия блокировки:
        // потом это имя может занять уже другая загрузка.
        let _ = fs::remove_file(&part);
        drop(file);
        return Err(Fail::bad_args("sha256 не совпал, файл не записан"));
    }
    check_free(path, overwrite)?;
    // В общей памяти Android прав у файлов нет, а маска там общая со всем приложением.
    #[cfg(all(unix, not(target_os = "android")))]
    inherit_access(&file, path)?;
    file.sync_all().map_err(at(&part))?;
    // Блокировка держится до конца переименования: второй писатель не вклинится.
    fs::rename(&part, path).map_err(at(path))?;
    drop(file);
    Ok(Done::result(json!({"size": size})))
}

fn part_path(path: &Path) -> PathBuf {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    // Предел имени 255 байт (в Windows 255 знаков): длинное вместе с суффиксом не поместится.
    if name.len() > 255 - ".homectl-part".len() {
        let mut keep = 200;
        while !name.is_char_boundary(keep) {
            keep -= 1;
        }
        let hash = hex(&Sha256::digest(name.as_bytes())[..8]);
        return path.with_file_name(format!("{}.{hash}.homectl-part", &name[..keep]));
    }
    let mut p: OsString = path.into();
    // Свой суффикс: простой `.part` используют браузеры и загрузчики.
    p.push(".homectl-part");
    p.into()
}

/// Владелец и права как у заменяемого файла, у нового обычные. До этого файл закрыт для других.
#[cfg(all(unix, not(target_os = "android")))]
fn inherit_access(file: &File, path: &Path) -> Result<(), Fail> {
    use std::os::unix::fs::{fchown, MetadataExt};
    let mode = match fs::metadata(path) {
        Ok(old) => {
            let now = file.metadata().map_err(at(path))?;
            if (old.uid(), old.gid()) != (now.uid(), now.gid()) {
                // Сначала владелец: иначе прежние права достались бы не тем людям.
                fchown(file, Some(old.uid()), Some(old.gid())).map_err(|e| {
                    let name = path.display();
                    Fail::new("no_privilege", format!("{name}: владелец не сохранён: {e}"))
                })?;
            }
            // Без setuid и setgid: новое содержимое их не заслужило.
            old.mode() & 0o777
        }
        Err(_) => {
            // SAFETY: другие потоки модуля файлов не создают; маска сразу возвращается.
            let mask = unsafe {
                let mask = libc::umask(0o077);
                libc::umask(mask);
                mask
            };
            0o666 & !mask
        }
    };
    set_mode(file, mode).map_err(at(path))
}

/// Своему файлу отказывают в правах только системы без прав вообще, например FAT.
#[cfg(unix)]
fn set_mode(file: &File, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    match file.set_permissions(fs::Permissions::from_mode(mode)) {
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => Ok(()),
        r => r,
    }
}

fn busy(part: &Path) -> Fail {
    Fail::internal(format!("{}: файл уже записывается", part.display()))
}

/// Открывает `.homectl-part` монопольно и не идёт по ссылке, подложенной на его место.
#[cfg(unix)]
fn open_locked(part: &Path) -> Result<File, Fail> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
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
    // Файл, подложенный другим пользователем, тот мог бы менять и после сверки хеша.
    // SAFETY: у geteuid нет предусловий.
    // Владелец каталога и так может заменить в нём любой файл; на FAT он один на всех.
    let mine = m.uid() == unsafe { libc::geteuid() }
        || part
            .parent()
            .and_then(|d| fs::metadata(d).ok())
            .is_some_and(|d| d.uid() == m.uid());
    if !mine || m.nlink() > 1 {
        return Err(Fail::bad_args(format!(
            "{}: занято чужим файлом",
            part.display()
        )));
    }
    set_mode(&file, 0o600).map_err(at(part))?;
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
