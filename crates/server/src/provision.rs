//! Модули для машины, которую подключили установщиком: сервер ставит их сам обычными задачами.
//!
//! Что осталось поставить, лежит в таблице `setup`. Строка исчезает вместе с итогом задачи
//! (`done`), а потерянная из-за обрыва или перезапуска задача создаётся заново.

use crate::{
    assistants,
    modules::{self, host, install_spec},
    queue::{self, Ready},
    tasks,
    util::log,
    App,
};
use homectl_manifest::{target_matches, Version};
use rusqlite::{params, Connection};
use std::collections::BTreeMap;

/// Агенту одновременно раздаётся не больше четырёх файлов, один оставляем владельцу.
const AT_ONCE: usize = 3;
const MAX_TRIES: i64 = 3;
const TTL_S: i64 = 3600;

pub struct Build {
    pub version: Version,
    pub sha256: String,
    pub size: u64,
    pub windows: bool,
    pub manifest: String,
    pub signature: String,
}

/// Последние подписанные модули для этой системы по именам.
pub fn builds(c: &Connection, host: &str) -> rusqlite::Result<BTreeMap<String, Build>> {
    let mut out: BTreeMap<String, Build> = BTreeMap::new();
    let mut rows = c.prepare(
        "SELECT name, target, version, sha256, manifest, signature, size FROM modules
         WHERE uploaded = 1 AND signed = 1 AND machine_id = 0 AND signature IS NOT NULL",
    )?;
    let mut rows = rows.query([])?;
    while let Some(r) = rows.next()? {
        let (name, target): (String, String) = (r.get(0)?, r.get(1)?);
        let Ok(version) = r.get::<_, String>(2)?.parse::<Version>() else {
            continue;
        };
        if !target_matches(&target, host) || out.get(&name).is_some_and(|b| b.version >= version) {
            continue;
        }
        let build = Build {
            version,
            sha256: r.get(3)?,
            size: r.get::<_, i64>(6)? as u64,
            windows: target.contains("windows"),
            manifest: r.get(4)?,
            signature: r.get(5)?,
        };
        out.insert(name, build);
    }
    Ok(out)
}

/// Записывает, что поставить новой машине. Модуль, который раздаёт доступ, ставится только
/// кнопкой «Подключить нейросеть».
pub fn plan(c: &Connection, machine: i64, os: &str, arch: &str) -> rusqlite::Result<()> {
    let names = builds(c, &host(os, arch))?.into_keys();
    for name in names.filter(|n| n != assistants::MODULE) {
        c.execute(
            "INSERT INTO setup (machine_id, module) VALUES (?, ?)",
            params![machine, name],
        )?;
    }
    Ok(())
}

/// Задача закончилась. Потерянная и просроченная остаются в плане.
pub fn done(c: &Connection, task: i64, state: &str) -> rusqlite::Result<()> {
    if !matches!(state, "lost" | "expired") {
        c.execute("DELETE FROM setup WHERE task_id = ?", [task])?;
    }
    Ok(())
}

/// Создаёт и отправляет очередные задачи машинам на связи.
pub fn pump(app: &App, c: &Connection, at: i64, out: &mut Vec<Ready>) -> rusqlite::Result<()> {
    // Строка с живой задачей есть, а с законченной остаётся только у `lost` и `expired`.
    let rows: Vec<(i64, String, i64, bool)> = c
        .prepare(&format!(
            "SELECT s.machine_id, s.module, s.tries, t.id IS NOT NULL
             FROM setup s LEFT JOIN tasks t ON t.id = s.task_id AND t.state NOT IN {}
             ORDER BY s.machine_id, s.tries, s.module",
            tasks::FINAL
        ))?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
        .collect::<Result<_, _>>()?;
    if rows.is_empty() {
        return Ok(());
    }
    let online = app.hub.online();
    for group in rows.chunk_by(|a, b| a.0 == b.0) {
        let machine = group[0].0;
        if !online.contains(&machine) {
            continue;
        }
        let busy = group.iter().filter(|r| r.3).count();
        let mut room = AT_ONCE.saturating_sub(busy);
        if room == 0 || busy == group.len() {
            continue;
        }
        let (os, arch) = modules::platform(c, machine)?;
        let installed = modules::installed(c, machine)?;
        let builds = builds(c, &host(&os, &arch))?;
        for (_, name, tries, _) in group.iter().filter(|r| !r.3) {
            if room == 0 {
                break;
            }
            let drop = || {
                c.execute(
                    "DELETE FROM setup WHERE machine_id = ? AND module = ?",
                    params![machine, name],
                )
            };
            let have = installed.iter().find(|m| m.name == *name);
            // Итог мог потеряться, хотя модуль встал.
            let fits = |b: &&Build| {
                !have.is_some_and(|m| {
                    m.sha256 == b.sha256 || m.version.parse().is_ok_and(|v: Version| v > b.version)
                })
            };
            let Some(build) = builds.get(name).filter(fits) else {
                drop()?;
                continue;
            };
            if *tries >= MAX_TRIES {
                log!("машина {machine}: модуль {name} не поставлен с {tries} попыток");
                drop()?;
                continue;
            }
            let spec = install_spec(&build.manifest, Some(&build.signature));
            let Some(task) = tasks::own_task(app, c, spec, machine, TTL_S)? else {
                drop()?;
                continue;
            };
            c.execute(
                "UPDATE setup SET task_id = ?, tries = tries + 1 WHERE machine_id = ? AND module = ?",
                params![task, machine, name],
            )?;
            app.events.task(task, "queued");
            queue::send(app, c, task, None, at, out)?;
            room -= 1;
        }
    }
    Ok(())
}
