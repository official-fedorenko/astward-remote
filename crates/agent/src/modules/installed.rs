//! Установленный модуль: манифест, подпись и бинарник на диске.

use crate::{invalid, log, state::read_small};
use homectl_manifest::{host_target, Component, Error, Manifest};
use homectl_proto::valid_module_name;
use std::{
    fs::{self, File, OpenOptions},
    io,
    path::{Path, PathBuf},
    sync::Arc,
};

pub struct Installed {
    pub manifest: Manifest,
    pub signed: bool,
    /// Байт в байт как на диске: по этим байтам считается подпись.
    pub text: String,
    pub signature: Option<String>,
    dir: PathBuf,
    binary: PathBuf,
    /// Копию держит каждая идущая задача.
    pub busy: Arc<()>,
}

/// Имена каталогов модулей. Каталоги с точкой не проходят `valid_module_name`.
pub fn names(dir: &Path) -> Vec<String> {
    let Ok(list) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = list
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| valid_module_name(n))
        .collect();
    names.sort();
    names.truncate(64);
    names
}

fn manifest_error(e: Error) -> io::Error {
    invalid(e.to_string())
}

pub fn binary_name(module: &str) -> String {
    format!("{module}{}", std::env::consts::EXE_SUFFIX)
}

/// Манифест и верна ли его подпись. Можно ли запускать неподписанный, решает вызывающий.
pub fn open_manifest(
    text: &str,
    signature: Option<&str>,
    name: &str,
) -> io::Result<(Manifest, bool)> {
    if let Some(s) = signature {
        match Manifest::open(text.as_bytes(), s, Component::Module, name) {
            Ok(m) => return Ok((m, true)),
            // Равносильно отсутствию подписи: `.sig` мог бы удалить и сам автор подмены.
            Err(e @ (Error::NoKey | Error::BadSignature)) => {
                log!("модуль {name} считается неподписанным: {e}");
            }
            Err(e) => return Err(manifest_error(e)),
        }
    }
    Ok((unsigned(text, name)?, false))
}

impl Installed {
    pub fn open(dir: &Path, name: &str) -> io::Result<Self> {
        let text = read_small(&dir.join("manifest.json"))?;
        let signature = match read_small(&dir.join("manifest.sig")) {
            Ok(s) => Some(s.trim().to_owned()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };
        let (manifest, signed) = open_manifest(&text, signature.as_deref(), name)?;
        manifest
            .check_target(host_target())
            .map_err(manifest_error)?;
        let installed = Self {
            manifest,
            signed,
            text,
            signature,
            binary: dir.join(binary_name(name)),
            dir: dir.to_owned(),
            busy: Arc::default(),
        };
        installed.check()?;
        Ok(installed)
    }

    /// Каталог переименован после проверки.
    pub fn moved(mut self, dir: PathBuf) -> Self {
        self.binary = dir.join(binary_name(&self.manifest.name));
        self.dir = dir;
        self
    }

    pub fn check(&self) -> io::Result<()> {
        self.verified().map(drop)
    }

    /// Сверяет бинарник и отдаёт открытый файл. На Windows, пока он открыт, файл нельзя
    /// ни изменить, ни удалить, ни переименовать.
    pub fn verified(&self) -> io::Result<File> {
        let mut open = OpenOptions::new();
        open.read(true);
        #[cfg(windows)]
        {
            const FILE_SHARE_READ: u32 = 1;
            std::os::windows::fs::OpenOptionsExt::share_mode(&mut open, FILE_SHARE_READ);
        }
        let file = open.open(&self.binary)?;
        self.manifest.check_binary(&file).map_err(manifest_error)?;
        Ok(file)
    }

    #[cfg(windows)]
    pub fn binary(&self) -> &Path {
        &self.binary
    }

    #[cfg(windows)]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Запуск через дескриптор: подменённый по тому же пути файл не запустится.
    /// `file` держать открытым до `spawn`.
    #[cfg(unix)]
    pub fn command(&self, file: &File) -> std::process::Command {
        use std::os::{fd::AsRawFd, unix::process::CommandExt};
        let path = format!("/proc/self/fd/{}", file.as_raw_fd());
        let mut c = std::process::Command::new(path);
        c.arg0(&self.binary).current_dir(&self.dir);
        c
    }
}

/// Неподписанному манифесту нельзя верить ни в имени, ни в `dangerous`.
fn unsigned(text: &str, name: &str) -> io::Result<Manifest> {
    let mut m = Manifest::parse(text.as_bytes()).map_err(manifest_error)?;
    m.check_identity(Component::Module, name)
        .map_err(manifest_error)?;
    m.mark_unsigned();
    Ok(m)
}

#[cfg(test)]
mod tests {
    use super::*;
    use homectl_manifest::sha256_hex;
    use std::process::Stdio;

    struct Temp(PathBuf);
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// Каталог модуля, где вместо бинарника лежит копия этого теста.
    fn module(tag: &str) -> Temp {
        let name = format!("homectl-inst-{tag}-{}", std::process::id());
        let dir = Temp(std::env::temp_dir().join(name));
        fs::create_dir_all(&dir.0).unwrap();
        let binary = dir.0.join(format!("m{}", std::env::consts::EXE_SUFFIX));
        fs::copy(std::env::current_exe().unwrap(), &binary).unwrap();
        let bytes = fs::read(&binary).unwrap();
        let text = format!(
            r#"{{"component":"module","name":"m","version":"0.1.0","api":1,"target":"{}",
            "size":{},"sha256":"{}","actions":[{{"name":"a","dangerous":false}}]}}"#,
            host_target(),
            bytes.len(),
            sha256_hex(&bytes)
        );
        fs::write(dir.0.join("manifest.json"), text).unwrap();
        dir
    }

    #[test]
    fn unsigned_module_is_not_trusted() {
        let dir = module("trust");
        fs::write(dir.0.join("manifest.sig"), "AAAA").unwrap();
        let m = Installed::open(&dir.0, "m").unwrap();
        assert!(!m.signed && m.manifest.actions[0].dangerous);
        assert!(Installed::open(&dir.0, "other").is_err());
        let path = dir.0.join("manifest.json");
        let text = fs::read_to_string(&path).unwrap();
        fs::write(&path, text.replace(std::env::consts::ARCH, "riscv64")).unwrap();
        assert!(Installed::open(&dir.0, "m").is_err());
    }

    /// Между проверкой и запуском путь ведёт уже на другой файл.
    #[test]
    fn swapped_binary_does_not_run() {
        let dir = module("swap");
        let m = Installed::open(&dir.0, "m").unwrap();
        let file = m.verified().unwrap();
        #[cfg(unix)]
        let mut cmd = m.command(&file);
        #[cfg(windows)]
        let mut cmd = std::process::Command::new(m.binary());
        let other = dir.0.join("other");
        fs::write(&other, "не программа").unwrap();
        let swapped = fs::rename(&other, &m.binary);
        assert_eq!(swapped.is_ok(), cfg!(unix));
        #[cfg(windows)]
        assert!(OpenOptions::new().write(true).open(&m.binary).is_err());
        // Запускается исходный файл: тестовая программа знает `--list`.
        let status = cmd.arg("--list").stdout(Stdio::null()).status().unwrap();
        assert!(status.success());
        drop(file);
    }

    /// Модуль здесь сам тест: протокола не знает, но печатает справку и выходит.
    #[test]
    fn launched_process_talks_through_pipes() {
        use crate::modules::{launch::launch, user::User};
        use std::io::Read;
        let dir = module("launch");
        let m = Installed::open(&dir.0, "m").unwrap();
        #[cfg(windows)]
        let users = [None, Some(User::myself())];
        #[cfg(unix)]
        let users: [Option<User>; 1] = [None];
        for user in users {
            let mut s = launch(&m, user.as_ref()).unwrap();
            // Без аргументов это весь набор тестов, до конца его ждать незачем.
            let mut buf = [0; 1];
            s.stdout.read_exact(&mut buf).unwrap();
            s.tree.kill();
            s.tree.wait(&mut s.child);
        }
    }
}
