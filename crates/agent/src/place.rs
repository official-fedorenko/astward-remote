//! Где установлен агент и под какими именами (docs/design.md, docs/protocol.md, 10а).
//!
//! `install.json` лежит рядом с программой: по нему её находят `-service`, `-status`,
//! `-uninstall` и `core.uninstall`.

use crate::{
    access::{self, Access},
    invalid, service,
    state::{read_small, write_file, Data},
};
use serde::{Deserialize, Serialize};
use std::{
    env, io,
    path::{Path, PathBuf},
};

pub const DEFAULT_NAME: &str = "homectl";
const DEFAULT_BIN: &str = "homectl-agent";
const FILE: &str = "install.json";

#[derive(Debug, Clone, PartialEq)]
pub struct Place {
    /// Системная служба или автозапуск одного пользователя.
    pub service: bool,
    pub name: String,
    pub bin: String,
    /// Программа и `modules`.
    pub program: PathBuf,
    /// Ключ, конфиг и состояние.
    pub data: PathBuf,
}

#[derive(Serialize, Deserialize)]
struct Saved {
    service: bool,
    service_name: String,
    bin_name: String,
    data: PathBuf,
}

/// Имена попадают в пути, unit systemd и реестр.
fn check_name(name: &str) -> io::Result<()> {
    let ok = |b: u8| b.is_ascii_alphanumeric() || b"-_.".contains(&b);
    let first = name
        .bytes()
        .next()
        .is_some_and(|b| b.is_ascii_alphanumeric());
    if !first || name.len() > 64 || !name.bytes().all(ok) || name.ends_with('.') {
        return Err(invalid("имя: латиница, цифры, «-», «_», «.», до 64 знаков"));
    }
    Ok(())
}

impl Place {
    pub fn new(
        service: bool,
        name: Option<&str>,
        bin: Option<&str>,
        dir: Option<&Path>,
    ) -> io::Result<Self> {
        let name = name.unwrap_or(DEFAULT_NAME);
        let bin = bin.unwrap_or(DEFAULT_BIN);
        let bin = bin.strip_suffix(".exe").unwrap_or(bin);
        check_name(name)?;
        check_name(bin)?;
        if bin.eq_ignore_ascii_case("modules") {
            return Err(invalid("такое имя программы занято"));
        }
        let (program, data) = if service {
            service::system_dirs(name)?
        } else {
            let dir = Data::user_dir(name)?;
            (dir.clone(), dir)
        };
        let program = dir.map_or(Ok(program), std::path::absolute)?;
        if program
            .to_str()
            .is_none_or(|p| p.contains(['\n', '\r', '"']))
        {
            return Err(invalid("такой каталог установки не подходит"));
        }
        Ok(Self {
            service,
            name: name.into(),
            bin: bin.into(),
            program,
            data,
        })
    }

    /// Установка, которой принадлежит каталог.
    pub fn read(program: &Path) -> io::Result<Self> {
        let file = program.join(FILE);
        let text = read_small(&file)?;
        if crate::sysinfo::privileged() {
            // По этой записи администратор удаляет службу и файлы.
            access::check_dir(program, Access::Program)?;
            access::check(&file, Access::Program)?;
        }
        let s: Saved = serde_json::from_str(&text)?;
        check_name(&s.service_name)?;
        check_name(&s.bin_name)?;
        // Каталог данных выбирает агент, а не тот, кто написал файл.
        let expected = if s.service {
            service::system_dirs(&s.service_name)?.1
        } else {
            Data::user_dir(&s.service_name)?
        };
        if s.data != expected && (s.service || s.data != program) {
            return Err(invalid(format!("{}: чужой каталог данных", file.display())));
        }
        Ok(Self {
            service: s.service,
            name: s.service_name,
            bin: s.bin_name,
            program: program.into(),
            data: s.data,
        })
    }

    /// Установка, из которой запущена эта программа.
    pub fn own() -> Option<Self> {
        let exe = env::current_exe().ok()?;
        let p = Self::read(exe.parent()?).ok()?;
        same_file(&p.exe(), &exe).then_some(p)
    }

    pub fn kind(&self) -> &'static str {
        if self.service {
            "служба"
        } else {
            "автозапуск пользователя"
        }
    }

    pub fn save(&self) -> io::Result<()> {
        let s = Saved {
            service: self.service,
            service_name: self.name.clone(),
            bin_name: self.bin.clone(),
            data: self.data.clone(),
        };
        write_file(&self.program, FILE, &serde_json::to_vec_pretty(&s)?, true)?;
        // Секретов здесь нет, а без этого файла `-status` обычного пользователя не найдёт службу.
        #[cfg(unix)]
        if self.service {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(self.file(), std::fs::Permissions::from_mode(0o644))?;
        }
        Ok(())
    }

    pub fn file(&self) -> PathBuf {
        self.program.join(FILE)
    }

    pub fn exe(&self) -> PathBuf {
        self.named("")
    }

    /// Ещё не принятая программа: новая установка или обновление на испытании.
    pub fn new_exe(&self) -> PathBuf {
        self.named(".new")
    }

    /// Прежняя программа Windows, пока её процесс не вышел.
    pub fn old_exe(&self) -> PathBuf {
        self.named(".old")
    }

    fn named(&self, tag: &str) -> PathBuf {
        let name = format!("{}{tag}{}", self.bin, env::consts::EXE_SUFFIX);
        self.program.join(name)
    }

    fn accesses(&self) -> (Access, Access) {
        if self.service {
            (Access::Program, Access::Service)
        } else {
            (Access::Private, Access::Private)
        }
    }

    pub fn create(&self) -> io::Result<()> {
        let (program, data) = self.accesses();
        access::create_dir(&self.program, program)?;
        access::create_dir(&self.data, data)
    }

    pub fn open(&self) -> io::Result<Data> {
        let (program, data) = self.accesses();
        access::check_dir(&self.program, program)?;
        Data::open_at(&self.data, data, &self.program, program)
    }
}

/// Программа чужой установки. Каталог недоверенный: только узнать, есть ли она.
pub fn program_in(program: &Path) -> Option<PathBuf> {
    let file = program.join(FILE);
    if !file.is_file() {
        return None;
    }
    let s: Saved = serde_json::from_str(&read_small(&file).ok()?).ok()?;
    check_name(&s.bin_name).ok()?;
    Some(program.join(format!("{}{}", s.bin_name, env::consts::EXE_SUFFIX)))
}

pub fn same_file(a: &Path, b: &Path) -> bool {
    matches!((a.canonicalize(), b.canonicalize()), (Ok(a), Ok(b)) if a == b)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// По подложенной записи нельзя удалять файлы из чужого каталога.
    #[test]
    fn foreign_data_dir_is_refused() {
        let dir = env::temp_dir().join(format!("homectl-place-{}", std::process::id()));
        access::create_dir(&dir, Access::Private).unwrap();
        let read = |service, data: &Path| {
            let p = Place {
                service,
                name: "x".into(),
                bin: "x".into(),
                program: dir.clone(),
                data: data.into(),
            };
            p.save().unwrap();
            Place::read(&dir)
        };
        let good = [
            read(false, &dir),
            read(false, &Data::user_dir("x").unwrap()),
            read(true, &service::system_dirs("x").unwrap().1),
        ];
        let bad = [read(false, Path::new("/srv/other")), read(true, &dir)];
        let _ = std::fs::remove_dir_all(&dir);
        assert!(good.iter().all(|r| r.is_ok()), "{good:?}");
        assert!(bad.iter().all(|r| r.is_err()), "{bad:?}");
    }

    #[test]
    fn names_are_checked() {
        for bad in ["", "../x", "a b", "-a", "a/b", "a\"", "имя", "a."] {
            assert!(Place::new(false, Some(bad), None, None).is_err(), "{bad}");
            assert!(Place::new(false, None, Some(bad), None).is_err(), "{bad}");
        }
        let p = Place::new(false, Some("my-node"), Some("node.exe"), None).unwrap();
        assert!(p.program.ends_with("my-node") && p.data == p.program);
        assert_eq!(p.bin, "node");
        let p = Place::new(true, Some("my-node"), None, None).unwrap();
        assert!(p.program.ends_with("my-node") && p.data != p.program);
    }
}
