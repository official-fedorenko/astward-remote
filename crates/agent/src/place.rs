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
        let s: Saved = serde_json::from_str(&read_small(&program.join(FILE))?)?;
        check_name(&s.service_name)?;
        check_name(&s.bin_name)?;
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

    pub fn save(&self) -> io::Result<()> {
        let s = Saved {
            service: self.service,
            service_name: self.name.clone(),
            bin_name: self.bin.clone(),
            data: self.data.clone(),
        };
        write_file(&self.program, FILE, &serde_json::to_vec_pretty(&s)?, true)
    }

    pub fn file(&self) -> PathBuf {
        self.program.join(FILE)
    }

    pub fn exe(&self) -> PathBuf {
        let name = format!("{}{}", self.bin, env::consts::EXE_SUFFIX);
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

pub fn same_file(a: &Path, b: &Path) -> bool {
    matches!((a.canonicalize(), b.canonicalize()), (Ok(a), Ok(b)) if a == b)
}

#[cfg(test)]
mod tests {
    use super::*;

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
