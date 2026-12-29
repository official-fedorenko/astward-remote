//! Файлы на диске сервера: только под внутренними именами, с квотой и сроком хранения.

use crate::{
    util::{hex, log},
    App, Res,
};
use rusqlite::Connection;
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    fs, io,
    io::Read,
    path::{Path, PathBuf},
};

/// Пределы места на диске.
#[derive(Clone, Copy)]
pub struct Limits {
    /// Один входной файл или артефакт.
    pub file: u64,
    /// Все входные файлы вместе; столько же отдельно на артефакты.
    pub total: u64,
    pub keep_s: i64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            file: 2 << 30,
            total: 8 << 30,
            keep_s: 24 * 3600,
        }
    }
}

pub struct Storage {
    root: PathBuf,
}

const INPUTS: &str = "inputs";
const ARTIFACTS: &str = "artifacts";
const PACKAGES: &str = "packages";
const TMP: &str = ".tmp-";

impl Storage {
    pub fn open(data: &Path) -> Res<Self> {
        for dir in [INPUTS, ARTIFACTS, PACKAGES] {
            fs::create_dir_all(data.join(dir))?;
        }
        // Недописанные загрузки прошлого запуска.
        for entry in fs::read_dir(data.join(PACKAGES))? {
            let entry = entry?;
            if entry.file_name().to_string_lossy().starts_with(TMP) {
                fs::remove_file(entry.path())?;
            }
        }
        Ok(Self {
            root: data.to_owned(),
        })
    }

    pub fn input(&self, task: i64) -> PathBuf {
        self.root.join(INPUTS).join(task.to_string())
    }

    pub fn artifact(&self, id: i64) -> PathBuf {
        self.root.join(ARTIFACTS).join(id.to_string())
    }

    /// `sha256` уже проверен: 64 шестнадцатеричных знака.
    pub fn package(&self, sha256: &str) -> PathBuf {
        self.root.join(PACKAGES).join(sha256)
    }

    pub fn temp_package(&self, random: &str) -> PathBuf {
        self.root.join(PACKAGES).join(format!("{TMP}{random}"))
    }
}

/// Удаляет просроченное из базы, затем файлы, о которых база не знает.
pub async fn sweep(app: &App, at: i64) {
    let border = at - app.limits.keep_s;
    if app.db.call(move |c| expire(c, border)).await.is_err() {
        return;
    }
    for (dir, query) in [
        (INPUTS, "SELECT task_id FROM inputs"),
        (ARTIFACTS, "SELECT id FROM artifacts"),
    ] {
        // Порядок важен: строка появляется раньше файла, поэтому файл без строки точно лишний.
        let files = ids_in(&app.storage.root.join(dir));
        let known = app
            .db
            .call(move |c| {
                c.prepare(query)?
                    .query_map([], |r| r.get(0))?
                    .collect::<rusqlite::Result<HashSet<i64>>>()
            })
            .await;
        let Ok(known) = known else { return };
        for id in files.into_iter().filter(|id| !known.contains(id)) {
            remove(&app.storage.root.join(dir).join(id.to_string()));
        }
    }
}

/// Бинарники, которых нет в базе: отклонённые загрузки и заменённые версии.
pub async fn sweep_packages(app: &App) {
    let _alone = app.packages.write().await;
    let known = app
        .db
        .call(|c| {
            c.prepare(
                "SELECT sha256 FROM modules WHERE uploaded = 1
                 UNION SELECT sha256 FROM agent_updates",
            )?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<HashSet<String>>>()
        })
        .await;
    let Ok(known) = known else { return };
    let Ok(entries) = fs::read_dir(app.storage.root.join(PACKAGES)) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        // Временные файлы принадлежат загрузкам, которые ещё идут.
        if name
            .to_str()
            .is_some_and(|n| valid_sha256(n) && !known.contains(n))
        {
            remove(&entry.path());
        }
    }
}

/// Входной файл живой задачи не трогаем, сколько бы она ни шла.
fn expire(c: &Connection, border: i64) -> rusqlite::Result<()> {
    c.execute(
        "DELETE FROM inputs WHERE touched_at < ? AND task_id NOT IN
         (SELECT id FROM tasks WHERE state IN
           ('awaiting_input','pending_approval','queued','sent','running'))",
        [border],
    )?;
    c.execute("DELETE FROM artifacts WHERE created_at < ?", [border])?;
    Ok(())
}

fn ids_in(dir: &Path) -> Vec<i64> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .filter_map(|e| e.ok()?.file_name().to_str()?.parse().ok())
        .collect()
}

pub fn remove(path: &Path) {
    match fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => {
            log!("не удалён {}: {e}", path.display());
        }
        _ => {}
    }
}

/// SHA-256 первых `len` байт. Если файл короче, это ошибка.
pub fn hash_prefix(path: &Path, len: u64) -> io::Result<String> {
    let mut file = fs::File::open(path)?.take(len);
    let mut hash = Sha256::new();
    if io::copy(&mut file, &mut hash)? != len {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(hex(&hash.finalize()))
}

pub fn valid_sha256(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Сколько ещё можно занять под `inputs` или `artifacts`: считаются объявленные размеры.
/// `llm`: для задачи токена. Всем токенам вместе достаётся не больше половины: место занимает
/// уже объявленный размер, и без этого они закрыли бы владельцу загрузку и скачивание.
pub fn quota_left(c: &Connection, table: &str, limits: Limits, llm: bool) -> rusqlite::Result<u64> {
    let (used, of_llm): (i64, i64) = c.query_row(
        &format!(
            "SELECT coalesce(sum(size), 0), coalesce(sum(iif(token_id IS NULL, 0, size)), 0)
             FROM {table} JOIN tasks ON tasks.id = task_id"
        ),
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let left = limits.total.saturating_sub(used as u64);
    Ok(if llm {
        left.min((limits.total / 2).saturating_sub(of_llm as u64))
    } else {
        left
    })
}
