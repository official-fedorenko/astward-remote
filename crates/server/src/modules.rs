//! Модули: загрузка, каталог действий, установка на машины, манифесты от агентов.

use crate::{
    api::{detached, parse_id, stored_json, ApiError, IdPath, Json, Parsed},
    auth::Actor,
    db::{self, Audit},
    llm, storage,
    tasks::{self, Spec},
    terminal::View,
    util::{now, random_token},
    App, Shared,
};
use axum::{
    extract::{multipart::Field, Multipart, Path, State},
    http::StatusCode,
    Extension,
};
use homectl_manifest::{
    target_matches, verify_signature_with, Action, Component, Input, Manifest, MAX_BINARY,
    MAX_MANIFEST,
};
use homectl_proto::{
    msg::{ModuleInfo, ModuleManifest, RunAsWire},
    valid_module_name,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Deserialize;
use serde_json::{json, Value};
use std::path::PathBuf;
use tokio::io::AsyncWriteExt;

/// Файл и немного места на манифест, подпись и разметку multipart.
pub const MAX_UPLOAD: usize = MAX_BINARY as usize + 256 * 1024;
const INSTALL_TIMEOUT_MS: u64 = 3600 * 1000;

/// Манифест без машины (`machine_id = 0`) общий: его загрузил владелец или заверила подпись.
/// Неподписанный манифест от агента действует только для самой этой машины.
const COMMON: i64 = 0;

/// Недописанный файл удаляется, даже если загрузку бросили посередине.
pub struct Temp(PathBuf);

impl Drop for Temp {
    fn drop(&mut self) {
        storage::remove(&self.0);
    }
}

async fn text(mut field: Field<'_>, max: usize) -> Result<String, ApiError> {
    let mut out = Vec::new();
    while let Some(chunk) = field.chunk().await.map_err(broken)? {
        if out.len() + chunk.len() > max {
            return Err(ApiError::bad_request(
                "манифест или подпись слишком длинные",
            ));
        }
        out.extend_from_slice(&chunk);
    }
    String::from_utf8(out).map_err(|_| ApiError::bad_request("манифест и подпись: UTF-8"))
}

fn broken<E>(_: E) -> ApiError {
    ApiError::bad_request("тело multipart не прочитано или слишком большое")
}

/// Манифест, подпись и бинарник во временном файле.
pub async fn read_form(
    app: &App,
    form: Result<Multipart, axum::extract::multipart::MultipartRejection>,
) -> Result<(String, Option<String>, Temp), ApiError> {
    let mut form = form.map_err(broken)?;
    let (mut manifest, mut signature, mut binary) = (None, None, None);
    while let Some(mut field) = form.next_field().await.map_err(broken)? {
        match field.name() {
            Some("manifest") if manifest.is_none() => {
                manifest = Some(text(field, MAX_MANIFEST).await?);
            }
            Some("signature") if signature.is_none() => {
                signature = Some(text(field, 256).await?.trim().to_owned());
            }
            Some("binary") if binary.is_none() => {
                let random = random_token().map_err(|_| ApiError::internal())?;
                let temp = Temp(app.storage.temp_package(&random));
                let mut file = tokio::fs::File::create(&temp.0)
                    .await
                    .map_err(|_| ApiError::internal())?;
                while let Some(chunk) = field.chunk().await.map_err(broken)? {
                    file.write_all(&chunk)
                        .await
                        .map_err(|_| ApiError::internal())?;
                }
                file.sync_all().await.map_err(|_| ApiError::internal())?;
                drop(file.into_std().await);
                binary = Some(temp);
            }
            _ => return Err(ApiError::bad_request("части: manifest, signature, binary")),
        }
    }
    let (Some(manifest), Some(binary)) = (manifest, binary) else {
        return Err(ApiError::bad_request("нужны manifest и binary"));
    };
    Ok((manifest, signature.filter(|s| !s.is_empty()), binary))
}

pub async fn upload(
    State(app): State<Shared>,
    Extension(actor): Extension<Actor>,
    form: Result<Multipart, axum::extract::multipart::MultipartRejection>,
) -> Result<Json, ApiError> {
    let (manifest, signature, binary) = read_form(&app, form).await?;
    detached(async move { store(app, actor, manifest, signature, binary).await }).await
}

pub fn refuse(e: homectl_manifest::Error) -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, "bad_module", e.to_string())
}

/// Сверяет бинарник с манифестом и кладёт на место. Вызывать, держа `app.packages` на чтение,
/// пока о файле не узнает база: иначе уборка сочтёт его лишним.
pub async fn keep_binary(app: &App, m: &Manifest, binary: Temp) -> Result<(), ApiError> {
    let to = app.storage.package(&m.sha256);
    let checked = m.clone();
    let saved = tokio::task::spawn_blocking(move || {
        let io = |e: std::io::Error| homectl_manifest::Error::Io(e.to_string());
        checked.check_binary(std::fs::File::open(&binary.0).map_err(io)?)?;
        // Тот же файл уже на месте: содержимое определяется именем.
        if !to.exists() {
            std::fs::rename(&binary.0, &to).map_err(io)?;
        }
        Ok(())
    });
    saved
        .await
        .map_err(|_| ApiError::internal())?
        .map_err(refuse)
}

async fn store(
    app: Shared,
    actor: Actor,
    text: String,
    signature: Option<String>,
    binary: Temp,
) -> Result<Json, ApiError> {
    let signed = signature.is_some();
    if let Some(s) = &signature {
        let key = app
            .sign_key
            .ok_or_else(|| refuse(homectl_manifest::Error::NoKey))?;
        verify_signature_with(&key, text.as_bytes(), s).map_err(refuse)?;
    }
    let m = Manifest::parse(text.as_bytes()).map_err(refuse)?;
    if m.component != Component::Module {
        return Err(refuse(homectl_manifest::Error::WrongIdentity));
    }
    let keeping = app.packages.read().await;
    keep_binary(&app, &m, binary).await?;

    let reply = json!({"name": m.name, "version": m.version, "target": m.target,
                       "sha256": m.sha256, "signed": signed});
    let (detail, name) = (reply.clone(), m.name.clone());
    let clash = app
        .db
        .call(move |c| {
            let version = m.version.to_string();
            let clash = c
                .prepare(
                    "SELECT target FROM modules
                     WHERE name = ? AND version = ? AND uploaded = 1 AND sha256 <> ?",
                )?
                .query_map(params![m.name, version, m.sha256], |r| {
                    r.get::<_, String>(0)
                })?
                .collect::<Result<Vec<_>, _>>()?
                .iter()
                .any(|t| target_matches(t, &m.target));
            if clash {
                return Ok(true);
            }
            put(c, &m, &text, signature.as_deref(), signed, COMMON, true)?;
            let audit = Audit {
                detail,
                ..actor.audit("module.upload")
            };
            db::audit(c, now(), audit)?;
            Ok(false)
        })
        .await?;
    drop(keeping);
    if clash {
        storage::sweep_packages(&app).await;
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "version_exists",
            "эта версия уже загружена с другим содержимым, поднимите версию",
        ));
    }
    app.events.module(&name);
    Ok(Json(StatusCode::CREATED, reply))
}

fn put(
    c: &Connection,
    m: &Manifest,
    text: &str,
    signature: Option<&str>,
    signed: bool,
    machine: i64,
    uploaded: bool,
) -> rusqlite::Result<()> {
    // Подписанный манифест неподписанной копией не затираем.
    c.execute(
        "INSERT INTO modules (name, sha256, machine_id, version, target, size, manifest,
                              signature, signed, uploaded)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
         ON CONFLICT (name, sha256, machine_id) DO UPDATE SET
           uploaded = max(uploaded, ?10),
           version = iif(signed > ?9, version, ?4),
           target = iif(signed > ?9, target, ?5),
           size = iif(signed > ?9, size, ?6),
           manifest = iif(signed > ?9, manifest, ?7),
           signature = iif(signed > ?9, signature, ?8),
           signed = max(signed, ?9)",
        params![
            m.name,
            m.sha256,
            machine,
            m.version.to_string(),
            m.target,
            m.size as i64,
            text,
            signature,
            signed,
            uploaded
        ],
    )?;
    Ok(())
}

/// Ключ подписи вшит в программу и мог смениться вместе с ней.
pub fn recheck_signatures(c: &Connection, key: Option<[u8; 32]>) -> rusqlite::Result<()> {
    let rows: Vec<(String, String, i64, String, String)> = c
        .prepare(
            "SELECT name, sha256, machine_id, manifest, signature FROM modules
             WHERE signature IS NOT NULL",
        )?
        .query_map([], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })?
        .collect::<Result<_, _>>()?;
    for (name, sha256, machine, manifest, signature) in rows {
        let signed =
            key.is_some_and(|k| verify_signature_with(&k, manifest.as_bytes(), &signature).is_ok());
        c.execute(
            "UPDATE modules SET signed = ? WHERE name = ? AND sha256 = ? AND machine_id = ?",
            params![signed, name, sha256, machine],
        )?;
    }
    Ok(())
}

fn parse_stored(text: &str, signed: bool) -> Option<Manifest> {
    let mut m = Manifest::parse(text.as_bytes()).ok()?;
    if !signed {
        m.mark_unsigned();
    }
    Some(m)
}

/// Токену: только разрешённые ему действия на его машинах.
pub async fn list(
    State(app): State<Shared>,
    Extension(actor): Extension<Actor>,
) -> Result<Json, ApiError> {
    let rows = app
        .db
        .call(move |c| {
            let scope = actor.token.map(|t| llm::scope(c, t)).transpose()?;
            c.prepare(
                "SELECT manifest, signed, uploaded, machine_id FROM modules
                 ORDER BY name, machine_id, version, target",
            )?
            .query_map([], |r| {
                let signed: bool = r.get(1)?;
                let machine: i64 = r.get(3)?;
                let manifest = parse_stored(&r.get::<_, String>(0)?, signed);
                Ok(manifest.and_then(|mut m| {
                    if let Some((machines, actions)) = &scope {
                        let name = m.name.clone();
                        m.actions.retain(|a| llm::listed(actions, &name, &a.name));
                        let foreign = machine != COMMON && !machines.contains(&machine);
                        if foreign || m.actions.is_empty() {
                            return None;
                        }
                    }
                    Some(json!({
                        "name": m.name, "title": m.title, "version": m.version,
                        "target": m.target, "sha256": m.sha256, "size": m.size,
                        "actions": m.actions, "signed": signed,
                        "uploaded": r.get::<_, bool>(2).unwrap_or(false),
                        "machine": (machine != COMMON).then_some(machine),
                    }))
                }))
            })?
            .filter_map(Result::transpose)
            .collect::<rusqlite::Result<Vec<_>>>()
        })
        .await?;
    Ok(Json(StatusCode::OK, json!({"modules": rows})))
}

pub fn installed(c: &Connection, machine: i64) -> rusqlite::Result<Vec<ModuleInfo>> {
    let hello: Option<String> = c
        .query_row("SELECT hello FROM machines WHERE id = ?", [machine], |r| {
            r.get(0)
        })
        .optional()?;
    let hello = stored_json(&hello.unwrap_or_default());
    Ok(serde_json::from_value(hello["modules"].clone()).unwrap_or_default())
}

/// ОС и архитектура машины по её словам.
pub fn platform(c: &Connection, machine: i64) -> rusqlite::Result<(String, String)> {
    let hello: String = c.query_row("SELECT hello FROM machines WHERE id = ?", [machine], |r| {
        r.get(0)
    })?;
    let hello = stored_json(&hello);
    let text = |name: &str| hello[name].as_str().unwrap_or("").to_owned();
    Ok((text("os"), text("arch")))
}

pub struct Kind {
    pub file_input: bool,
    pub interactive: bool,
    pub live: Option<String>,
    pub dangerous: bool,
}

/// Живые действия, известные и без манифеста: иначе они пошли бы обычной задачей.
pub fn always_live(module: &str, action: &str) -> Option<View> {
    match (module, action) {
        ("exec", "shell") => Some(View::Terminal),
        ("screen", "view" | "control") => Some(View::Screen),
        _ => None,
    }
}

/// Что известно о действии модуля, установленного на машине. `None`: манифеста нет.
pub fn action(
    c: &Connection,
    machine: i64,
    module: &str,
    action: &str,
) -> rusqlite::Result<Option<Kind>> {
    Ok(described(c, machine, module, action)?.map(|(a, _)| Kind {
        file_input: a.input == Some(Input::File),
        interactive: a.interactive,
        live: a.live,
        dangerous: a.dangerous,
    }))
}

/// Описание действия из манифеста модуля, который стоит на машине, и подписан ли манифест.
pub fn described(
    c: &Connection,
    machine: i64,
    module: &str,
    action: &str,
) -> rusqlite::Result<Option<(Action, bool)>> {
    let Some(info) = installed(c, machine)?
        .into_iter()
        .find(|m| m.name == module)
    else {
        return Ok(None);
    };
    let row: Option<(String, bool)> = c
        .query_row(
            "SELECT manifest, signed FROM modules
             WHERE name = ? AND sha256 = ? AND machine_id IN (0, ?) ORDER BY machine_id LIMIT 1",
            params![module, info.sha256, machine],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    Ok(row.and_then(|(text, signed)| {
        Some((parse_stored(&text, signed)?.action(action)?.clone(), signed))
    }))
}

/// Описания действия в известных манифестах модуля и есть ли в них хоть один скрытый аргумент.
/// Манифесты без подписи с других машин описывают действие, лишь когда общих нет и это
/// разрешено (`foreign`): иначе чужая машина объявила бы своё действие открытым.
pub fn described_anywhere(
    c: &Connection,
    module: &str,
    action: &str,
    foreign: bool,
) -> rusqlite::Result<(Vec<Action>, bool)> {
    let rows: Vec<(String, bool, i64)> = c
        .prepare("SELECT manifest, signed, machine_id FROM modules WHERE name = ?")?
        .query_map([module], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<Result<_, _>>()?;
    let known: Vec<(bool, Manifest)> = rows
        .into_iter()
        .filter_map(|(text, signed, id)| Some((id == COMMON, parse_stored(&text, signed)?)))
        .collect();
    let secret = known
        .iter()
        .flat_map(|(_, m)| &m.actions)
        .any(|a| a.args.iter().any(|arg| arg.secret));
    let foreign = foreign && !known.iter().any(|(common, _)| *common);
    let actions = known
        .iter()
        .filter(|(common, _)| *common || foreign)
        .filter_map(|(_, m)| m.action(action).cloned())
        .collect();
    Ok((actions, secret))
}

/// Модули машины без известного манифеста: о них надо спросить агента.
pub fn missing(c: &Connection, machine: i64) -> rusqlite::Result<Vec<String>> {
    let installed = installed(c, machine)?;
    let own: Vec<(String, String)> = c
        .prepare("SELECT name, sha256 FROM modules WHERE machine_id = ?")?
        .query_map([machine], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    for (name, sha256) in own {
        if !installed
            .iter()
            .any(|m| m.name == name && m.sha256 == sha256)
        {
            c.execute(
                "DELETE FROM modules WHERE machine_id = ? AND name = ? AND sha256 = ?",
                params![machine, name, sha256],
            )?;
        }
    }
    let mut out = Vec::new();
    for m in installed {
        let known: bool = c.query_row(
            "SELECT EXISTS (SELECT 1 FROM modules
                            WHERE name = ? AND sha256 = ? AND machine_id IN (0, ?))",
            params![m.name, m.sha256, machine],
            |r| r.get(0),
        )?;
        if !known && storage::valid_sha256(&m.sha256) {
            out.push(m.name);
        }
    }
    Ok(out)
}

/// Манифест, присланный агентом. `false`: он не о том, что машина объявила.
pub fn learn(
    c: &Connection,
    machine: i64,
    msg: &ModuleManifest,
    key: Option<[u8; 32]>,
) -> rusqlite::Result<bool> {
    let Ok(m) = Manifest::parse(msg.manifest.as_bytes()) else {
        return Ok(false);
    };
    let declared = installed(c, machine)?
        .iter()
        .any(|i| i.name == msg.name && i.sha256 == m.sha256);
    if !declared || m.check_identity(Component::Module, &msg.name).is_err() {
        return Ok(false);
    }
    let signature = msg.signature.as_deref().filter(|s| {
        key.is_some_and(|k| verify_signature_with(&k, msg.manifest.as_bytes(), s).is_ok())
    });
    let scope = if signature.is_some() { COMMON } else { machine };
    let signed = signature.is_some();
    put(c, &m, &msg.manifest, signature, signed, scope, false)?;
    Ok(true)
}

/// Размер загруженного бинарника.
pub fn package_size(c: &Connection, sha256: &str) -> rusqlite::Result<Option<u64>> {
    c.query_row(
        "SELECT size FROM modules WHERE sha256 = ?1 AND uploaded = 1
         UNION SELECT size FROM agent_updates WHERE sha256 = ?1 LIMIT 1",
        [sha256],
        |r| r.get::<_, i64>(0),
    )
    .optional()
    .map(|s| s.map(|s| s as u64))
}

/// Тройка цели по тому, что агент сообщил о себе.
pub fn host(os: &str, arch: &str) -> String {
    match os {
        "windows" => format!("{arch}-pc-windows-msvc"),
        _ => format!("{arch}-unknown-{os}-gnu"),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Install {
    name: String,
    version: String,
}

pub async fn install(
    State(app): State<Shared>,
    Extension(actor): Extension<Actor>,
    Path(id): IdPath,
    Parsed(body): Parsed<Install>,
) -> Result<Json, ApiError> {
    let id = parse_id(&id)?;
    let found = app
        .db
        .call(move |c| {
            let hello: Option<String> = c
                .query_row(
                    "SELECT hello FROM machines WHERE id = ? AND revoked_at IS NULL",
                    [id],
                    |r| r.get(0),
                )
                .optional()?;
            let Some(hello) = hello.map(|h| stored_json(&h)) else {
                return Ok(None);
            };
            let host = host(
                hello["os"].as_str().unwrap_or(""),
                hello["arch"].as_str().unwrap_or(""),
            );
            let builds: Vec<(String, String, Option<String>)> = c
                .prepare(
                    "SELECT target, manifest, signature FROM modules
                     WHERE name = ? AND version = ? AND uploaded = 1",
                )?
                .query_map([body.name, body.version], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })?
                .collect::<Result<_, _>>()?;
            Ok(Some(
                builds.into_iter().find(|b| target_matches(&b.0, &host)),
            ))
        })
        .await?;
    let build = found.ok_or_else(ApiError::not_found)?;
    let Some((_, manifest, signature)) = build else {
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "no_build",
            "такой версии для этой платформы на сервере нет",
        ));
    };
    let spec = install_spec(&manifest, signature.as_deref());
    tasks::launch_one(app, actor, spec, id).await
}

pub async fn uninstall(
    State(app): State<Shared>,
    Extension(actor): Extension<Actor>,
    Path((id, name)): Path<(String, String)>,
) -> Result<Json, ApiError> {
    let id = parse_id(&id)?;
    if !valid_module_name(&name) {
        return Err(ApiError::not_found());
    }
    let spec = core_spec("module_remove", json!({"name": name}));
    tasks::launch_one(app, actor, spec, id).await
}

pub fn install_spec(manifest: &str, signature: Option<&str>) -> Spec {
    let args = json!({"manifest": manifest, "signature": signature});
    core_spec("module_install", args)
}

fn core_spec(action: &str, args: Value) -> Spec {
    Spec {
        module: "core".into(),
        action: action.into(),
        args,
        run_as: RunAsWire::User,
        timeout_ms: Some(Some(INSTALL_TIMEOUT_MS)),
        input: None,
    }
}

/// Объявленное агентом изменилось: что ещё спросить у него о модулях.
pub async fn unknown(app: &App, machine: i64) -> Vec<String> {
    app.db
        .call(move |c| missing(c, machine))
        .await
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use homectl_manifest::{public_key, sign};

    const SECRET: [u8; 32] = [7; 32];

    fn manifest(name: &str, sha: char, dangerous: bool) -> String {
        json!({"component": "module", "name": name, "version": "1.0.0", "api": 1,
               "target": "x86_64-unknown-linux-gnu", "size": 1, "sha256": sha.to_string().repeat(64),
               "actions": [{"name": "run", "dangerous": dangerous, "input": "file"}]})
        .to_string()
    }

    fn machine(c: &Connection, id: i64, modules: &[(&str, char)]) {
        let modules: Vec<Value> = modules
            .iter()
            .map(|(n, s)| json!({"name": n, "version": "1", "sha256": s.to_string().repeat(64)}))
            .collect();
        c.execute(
            "INSERT INTO machines (id, name, public_key, created_at, last_seen, last_ip, hello)
             VALUES (?1, 'pc', ?1, 0, 0, '', ?2)
             ON CONFLICT (id) DO UPDATE SET hello = ?2",
            params![id, json!({"modules": modules}).to_string()],
        )
        .unwrap();
    }

    fn msg(name: &str, manifest: &str, signature: Option<String>) -> ModuleManifest {
        ModuleManifest {
            name: name.into(),
            manifest: manifest.into(),
            signature,
        }
    }

    #[test]
    fn manifests_from_agents() {
        let c = db::memory();
        let key = Some(public_key(&SECRET));
        machine(&c, 1, &[("files", 'a'), ("exec", 'b')]);
        machine(&c, 2, &[("files", 'a')]);
        assert_eq!(missing(&c, 1).unwrap(), ["files", "exec"]);

        // Неподписанный манифест верен только для своей машины, и действия в нём опасны.
        let files = manifest("files", 'a', false);
        assert!(learn(&c, 1, &msg("files", &files, None), key).unwrap());
        assert!(action(&c, 1, "files", "run").unwrap().unwrap().file_input);
        assert!(action(&c, 2, "files", "run").unwrap().is_none());
        let dangerous = |machine: i64| -> Vec<bool> {
            c.prepare("SELECT manifest, signed FROM modules WHERE machine_id = ?")
                .unwrap()
                .query_map([machine], |r| {
                    Ok(parse_stored(&r.get::<_, String>(0)?, r.get(1)?)
                        .unwrap()
                        .actions[0]
                        .dangerous)
                })
                .unwrap()
                .map(Result::unwrap)
                .collect()
        };
        assert_eq!(dangerous(1), [true]);

        // Подпись делает его общим и возвращает настоящую пометку.
        let good = sign(&SECRET, files.as_bytes());
        assert!(learn(&c, 2, &msg("files", &files, Some(good)), key).unwrap());
        assert_eq!(dangerous(COMMON), [false]);
        assert_eq!(missing(&c, 1).unwrap(), ["exec"]);

        // Чужое имя, чужой хеш и чужая подпись.
        let exec = manifest("exec", 'b', false);
        assert!(!learn(&c, 1, &msg("exec", &files, None), key).unwrap());
        assert!(!learn(
            &c,
            1,
            &msg("exec", &manifest("exec", 'c', false), None),
            key
        )
        .unwrap());
        let forged = sign(&[8; 32], exec.as_bytes());
        assert!(learn(&c, 1, &msg("exec", &exec, Some(forged)), key).unwrap());
        assert_eq!(dangerous(1), [true, true]);

        // Модуль сняли с машины: её личный манифест больше не нужен.
        machine(&c, 1, &[]);
        assert!(missing(&c, 1).unwrap().is_empty() && dangerous(1).is_empty());

        // Программа собрана с другим ключом подписи.
        recheck_signatures(&c, Some(public_key(&[9; 32]))).unwrap();
        assert_eq!(dangerous(COMMON), [true]);
    }

    #[test]
    fn hosts() {
        assert!(target_matches(
            "x86_64-pc-windows-gnu",
            &host("windows", "x86_64")
        ));
        assert!(target_matches(
            "aarch64-unknown-linux-musl",
            &host("linux", "aarch64")
        ));
        assert!(!target_matches("x86_64-unknown-linux-gnu", &host("", "")));
    }
}
