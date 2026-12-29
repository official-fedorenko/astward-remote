//! Файл, из которого запущен установщик: настройки в конце, копирование и удаление.

use crate::invalid;
use homectl_proto::setup::{decode, Setup, MAX_TAIL};
use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    path::PathBuf,
};

/// Открыт с начала работы. Ожидание кода длится до 15 минут, и за это время файл по тому же
/// пути могли бы подменить: Windows не даёт его тронуть, а в Linux открыт прежний.
pub struct Own {
    file: File,
    /// Без настроек в конце.
    size: u64,
    pub setup: Option<Setup>,
    pub path: PathBuf,
}

impl Own {
    pub fn open() -> io::Result<Self> {
        #[cfg(windows)]
        let (file, path) = {
            use std::os::windows::fs::OpenOptionsExt;
            const FILE_SHARE_READ: u32 = 1;
            let exe = std::env::current_exe()?;
            let mut o = File::options();
            o.read(true).share_mode(FILE_SHARE_READ);
            let f = retry_open(|| o.open(&exe))?;
            // Настоящий путь: ссылку на каталог по дороге могли бы перевести.
            let path = crate::win::final_path(&f).unwrap_or(exe);
            (f, path)
        };
        #[cfg(unix)]
        let (file, path) = (File::open("/proc/self/exe")?, std::env::current_exe()?);
        Self::read(file, path)
    }

    pub fn read(mut file: File, path: PathBuf) -> io::Result<Self> {
        let size = file.metadata()?.len();
        let mut tail = Vec::new();
        file.seek(SeekFrom::Start(size.saturating_sub(MAX_TAIL as u64)))?;
        (&file).take(MAX_TAIL as u64).read_to_end(&mut tail)?;
        let (setup, cut) = match decode(&tail) {
            Ok(Some((setup, cut))) => (Some(setup), cut),
            Ok(None) => (None, 0),
            Err(e) => return Err(invalid(format!("{e}, скачайте файл заново"))),
        };
        Ok(Self {
            file,
            size: size - cut as u64,
            setup,
            path,
        })
    }

    /// Копирует программу без настроек: она должна совпасть с подписанной.
    pub fn copy_to(&self, to: &mut File) -> io::Result<()> {
        let mut from = &self.file;
        from.rewind()?;
        if io::copy(&mut from.take(self.size), to)? != self.size {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        Ok(())
    }

    /// На диске, который остаётся в этом компьютере. Неизвестно какой: `false`.
    pub fn is_on_builtin_disk(&self) -> bool {
        imp::is_builtin(&self.file, &self.path).unwrap_or(false)
    }

    /// Windows удалит файл, когда закончится эта программа.
    pub fn delete(&self) -> io::Result<()> {
        imp::delete(&self.file, &self.path)
    }
}

/// Только что скачанный файл ещё может проверять антивирус.
#[cfg(windows)]
fn retry_open(open: impl Fn() -> io::Result<File>) -> io::Result<File> {
    let mut file = None;
    crate::setup::retry(|| {
        file.replace(open()?);
        Ok(())
    })?;
    file.ok_or_else(|| io::ErrorKind::NotFound.into())
}

#[cfg(windows)]
mod imp {
    use crate::win::{check_bool, wide};
    use std::{
        fs::File,
        io,
        os::windows::{fs::OpenOptionsExt, io::AsRawHandle},
        path::Path,
        ptr::null_mut,
    };
    use windows_sys::Win32::{
        Storage::FileSystem::{
            BusType1394, BusTypeMmc, BusTypeSd, BusTypeUsb, GetDriveTypeW,
            GetVolumeNameForVolumeMountPointW, GetVolumePathNameW,
        },
        System::{
            Ioctl::{
                PropertyStandardQuery, StorageDeviceProperty, IOCTL_STORAGE_QUERY_PROPERTY,
                STORAGE_DEVICE_DESCRIPTOR, STORAGE_PROPERTY_QUERY,
            },
            WindowsProgramming::DRIVE_FIXED,
            IO::DeviceIoControl,
        },
    };

    /// Внешний SSD для Windows такой же `DRIVE_FIXED`, поэтому важен ещё и способ подключения.
    pub fn is_builtin(_: &File, path: &Path) -> io::Result<bool> {
        let mut root = [0u16; 1024];
        let mut volume = [0u16; 64];
        // SAFETY: размеры буферов переданы, строки завершены нулём.
        unsafe {
            check_bool(GetVolumePathNameW(
                wide(path).as_ptr(),
                root.as_mut_ptr(),
                root.len() as u32,
            ))?;
            if GetDriveTypeW(root.as_ptr()) != DRIVE_FIXED {
                return Ok(false);
            }
            check_bool(GetVolumeNameForVolumeMountPointW(
                root.as_ptr(),
                volume.as_mut_ptr(),
                volume.len() as u32,
            ))?;
        }
        let end = volume.iter().position(|&c| c == 0).unwrap_or(0);
        let volume = String::from_utf16_lossy(&volume[..end]);
        // Без прав на чтение: только спросить свойства, это можно и не администратору.
        let mut open = File::options();
        let open = open.access_mode(0).share_mode(3);
        let device = open.open(volume.trim_end_matches('\\'))?;
        let query = STORAGE_PROPERTY_QUERY {
            PropertyId: StorageDeviceProperty,
            QueryType: PropertyStandardQuery,
            AdditionalParameters: [0],
        };
        let mut buf = [0u64; 128];
        let mut got = 0;
        // SAFETY: буфер выровнен, его размер передан; структура читается, если поместилась.
        let d = unsafe {
            check_bool(DeviceIoControl(
                device.as_raw_handle(),
                IOCTL_STORAGE_QUERY_PROPERTY,
                (&raw const query).cast(),
                size_of_val(&query) as u32,
                buf.as_mut_ptr().cast(),
                size_of_val(&buf) as u32,
                &mut got,
                null_mut(),
            ))?;
            if (got as usize) < size_of::<STORAGE_DEVICE_DESCRIPTOR>() {
                return Ok(false);
            }
            &*buf.as_ptr().cast::<STORAGE_DEVICE_DESCRIPTOR>()
        };
        let outside = [BusTypeUsb, BusType1394, BusTypeSd, BusTypeMmc];
        Ok(!d.RemovableMedia && !outside.contains(&d.BusType))
    }

    pub fn delete(_: &File, path: &Path) -> io::Result<()> {
        let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
            return Err(io::ErrorKind::InvalidInput.into());
        };
        // Права здесь могут быть администратора, а каталог чужой. Рабочий каталог скрипта не
        // переименовать, а `?` в конце имени не даёт `del` зайти в каталог или ссылку на него,
        // которыми подменили бы файл. Полчаса: окно могут закрыть не сразу.
        // Переменная цикла `%?`: другую букву нашли бы и в имени файла (`100%installer.exe`).
        if has_twin(dir, &name.to_string_lossy())? {
            return Err(io::Error::other("рядом лежит файл с почти таким же именем"));
        }
        let script = "for /L %? in (1,1,1800) do @(del /F /Q \"%HC_EXE%?\" & \
                      (if exist \"%HC_EXE%\\\" exit 1) & if not exist \"%HC_EXE%\" exit 0) & \
                      \"%HC_PING%\" -n 2 127.0.0.1";
        crate::service::cmd_later(script, dir, &[("HC_EXE", name.into())])
    }

    /// `?` захватил бы и имя, которое длиннее ровно на один знак, а `%` перед ним стал бы
    /// переменной цикла.
    fn has_twin(dir: &Path, name: &str) -> io::Result<bool> {
        let name = name.to_lowercase();
        let mut found = name.ends_with('%');
        for f in std::fs::read_dir(dir)? {
            let other = f?.file_name().to_string_lossy().to_lowercase();
            let rest = other.strip_prefix(&name);
            found |= rest.is_some_and(|r| r.encode_utf16().count() == 1);
        }
        Ok(found)
    }

    #[cfg(test)]
    #[test]
    fn neighbours_survive() {
        use std::{fs, thread, time::Duration};
        let dir = std::env::temp_dir().join(format!("homectl-twin-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let (file, twin) = (dir.join("100%installer.exe"), dir.join("setup.exe"));
        let others = ["1001nstaller.exe", "100%installer.exe.txt", "setup.exe1"];
        for f in others {
            fs::write(dir.join(f), "").unwrap();
        }
        fs::write(&file, "").unwrap();
        fs::write(&twin, "").unwrap();
        let f = File::open(std::env::current_exe().unwrap()).unwrap();
        // Соседа `setup.exe1` скрипт не пощадил бы, поэтому не запускается.
        let refused = delete(&f, &twin).is_err();
        delete(&f, &file).unwrap();
        let gone = (0..100).any(|_| {
            thread::sleep(Duration::from_millis(100));
            !file.exists()
        });
        let safe = twin.exists() && others.iter().all(|f| dir.join(f).exists());
        let _ = crate::setup::retry(|| fs::remove_dir_all(&dir));
        assert!(refused && gone && safe, "{refused} {gone} {safe}");
    }

    #[cfg(test)]
    #[test]
    fn only_the_file_itself_is_deleted() {
        use std::{fs, thread, time::Duration};
        let dir = std::env::temp_dir().join(format!("homectl-own & %i {}", std::process::id()));
        fs::create_dir_all(dir.join("dir.exe")).unwrap();
        let (file, inner) = (dir.join("a & б.exe"), dir.join("dir.exe").join("precious"));
        fs::write(&file, "").unwrap();
        fs::write(&inner, "").unwrap();
        // Пока файл держит программа, скрипт ждёт.
        let held = File::options()
            .read(true)
            .share_mode(1)
            .open(&file)
            .unwrap();
        delete(&held, &file).unwrap();
        delete(&held, &dir.join("dir.exe")).unwrap();
        thread::sleep(Duration::from_secs(2));
        assert!(file.exists());
        drop(held);
        let gone = (0..100).any(|_| {
            thread::sleep(Duration::from_millis(100));
            !file.exists()
        });
        let safe = inner.exists();
        // Скрипт ещё мгновение держит каталог.
        let _ = crate::setup::retry(|| fs::remove_dir_all(&dir));
        assert!(gone && safe, "{gone} {safe}");
    }

    #[cfg(test)]
    #[test]
    fn network_and_missing_disks_are_not_builtin() {
        let f = File::open(std::env::current_exe().unwrap()).unwrap();
        for path in [r"\\localhost\no-such-share\x.exe", r"?:\x.exe"] {
            assert!(!is_builtin(&f, Path::new(path)).unwrap_or(false), "{path}");
        }
    }
}

#[cfg(unix)]
mod imp {
    use std::{
        fs::{self, File},
        io,
        os::unix::fs::MetadataExt,
        path::Path,
    };

    /// Диск в `/sys`; у зашифрованных и составных смотрятся те, на которых они лежат.
    pub fn is_builtin(file: &File, _: &Path) -> io::Result<bool> {
        let dev = file.metadata()?.dev();
        let id = format!("{}:{}", libc::major(dev), libc::minor(dev));
        block(&fs::canonicalize(format!("/sys/dev/block/{id}"))?, 0)
    }

    fn block(dir: &Path, depth: u32) -> io::Result<bool> {
        if depth > 8 || dir.to_string_lossy().contains("/usb") {
            return Ok(false);
        }
        if dir.starts_with("/sys/devices/virtual") {
            let mut any = false;
            for d in fs::read_dir(dir.join("slaves"))? {
                any = true;
                if !block(&d?.path().canonicalize()?, depth + 1)? {
                    return Ok(false);
                }
            }
            return Ok(any);
        }
        // У раздела этого файла нет, он у самого диска.
        let removable = |d: &Path| fs::read_to_string(d.join("removable"));
        let flag = removable(dir).or_else(|_| removable(&dir.join("..")))?;
        // Карта памяти съёмной себя не называет.
        Ok(flag.trim() == "0" && !dir.to_string_lossy().contains("/mmc_host/"))
    }

    pub fn delete(file: &File, path: &Path) -> io::Result<()> {
        let (ours, there) = (file.metadata()?, fs::metadata(path)?);
        if (ours.dev(), ours.ino()) != (there.dev(), there.ino()) {
            return Err(io::Error::other("на его месте уже другой файл"));
        }
        fs::remove_file(path)
    }
}
