//! Каталог данных: ключ сервера, база, администратор.

use crate::{
    db, totp,
    util::{now, random},
    Res,
};
use argon2::{password_hash::SaltString, Argon2, PasswordHasher};
use base64::{engine::general_purpose::STANDARD, Engine};
use homectl_noise::{generate_keypair, Keypair};
use rusqlite::{params, Connection, TransactionBehavior};
use snow::{
    params::DHChoice,
    resolvers::{CryptoResolver, DefaultResolver},
};
use std::{
    fs, io,
    io::Write,
    path::{Path, PathBuf},
};

pub use argon2::Params as KdfParams;

pub const MIN_PASSWORD: usize = 12;
pub(crate) const MAX_PASSWORD: usize = 1024;

pub struct Admin {
    /// Секрет TOTP: показать один раз, нигде не сохранять.
    pub totp_secret: Vec<u8>,
}

impl Admin {
    pub fn secret_base32(&self) -> String {
        totp::base32(&self.totp_secret)
    }

    pub fn otpauth(&self) -> String {
        format!(
            "otpauth://totp/Astward%20Remote:admin?secret={}&issuer=Astward%20Remote&algorithm=SHA1&digits=6&period=30",
            self.secret_base32()
        )
    }
}

/// Создаёт ключ (если его ещё нет), базу и администратора. Если администратор уже есть: ошибка.
/// Параметры argon2id задаются снаружи, чтобы тесты не тратили на пароль секунды.
pub fn init(data: &Path, password: &str, kdf: KdfParams) -> Res<Admin> {
    check_password(password)?;
    private_dir(data)?;
    if !key_path(data).try_exists()? {
        save_key(&key_path(data), &generate_keypair()?.private)?;
    }
    load_key(data)?;

    // SQLite создал бы файл с общими правами; журналы WAL наследуют права базы.
    let path = db_path(data);
    if !path.try_exists()? {
        private_file(&path)?;
    }
    let conn = db::open(&path)?;
    if conn.query_row("SELECT EXISTS (SELECT 1 FROM admin)", [], |r| r.get(0))? {
        return Err("администратор уже создан".into());
    }
    let (hash, secret) = credentials(password, kdf)?;
    conn.execute(
        "INSERT INTO admin (id, password_hash, totp_secret) VALUES (1, ?, ?)",
        params![hash, secret],
    )?;
    db::audit(
        &conn,
        now(),
        db::Audit {
            actor: "local",
            action: "init",
            ..Default::default()
        },
    )?;
    Ok(Admin {
        totp_secret: secret,
    })
}

/// Новый пароль и новый TOTP вместо забытых, можно рядом с работающим сервером. Все сессии
/// закрываются; машины, токены LLM и ключ сервера не меняются.
pub fn reset_admin(data: &Path, password: &str, kdf: KdfParams) -> Res<Admin> {
    check_password(password)?;
    let mut conn = open_db(data)?;
    let (hash, secret) = credentials(password, kdf)?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let changed = tx.execute(
        "UPDATE admin SET password_hash = ?, totp_secret = ?, totp_last_step = 0",
        params![hash, secret],
    )?;
    if changed == 0 {
        return Err("администратора ещё нет: сначала нужен init".into());
    }
    tx.execute("DELETE FROM sessions", [])?;
    db::audit(
        &tx,
        now(),
        db::Audit {
            actor: "local",
            action: "admin.reset",
            ..Default::default()
        },
    )?;
    tx.commit()?;
    Ok(Admin {
        totp_secret: secret,
    })
}

fn check_password(password: &str) -> Res<()> {
    if password.chars().count() < MIN_PASSWORD || password.len() > MAX_PASSWORD {
        return Err(format!("пароль: от {MIN_PASSWORD} символов до {MAX_PASSWORD} байт").into());
    }
    Ok(())
}

/// Хеш пароля и новый секрет TOTP.
fn credentials(password: &str, kdf: KdfParams) -> Res<(String, Vec<u8>)> {
    let salt = SaltString::encode_b64(&random::<16>()?).map_err(|e| e.to_string())?;
    let hash = Argon2::new(argon2::Algorithm::Argon2id, argon2::Version::V0x13, kdf)
        .hash_password(password.as_bytes(), &salt)
        .map_err(|e| e.to_string())?
        .to_string();
    Ok((hash, random::<20>()?.to_vec()))
}

fn key_path(data: &Path) -> PathBuf {
    data.join("server.key")
}

fn db_path(data: &Path) -> PathBuf {
    data.join("homectl.db")
}

/// База, уже созданная `init`: опечатка в `--data` не должна заводить новую.
pub(crate) fn open_db(data: &Path) -> Res<Connection> {
    let path = db_path(data);
    if !path.try_exists()? {
        return Err(format!("нет {}: сначала нужен init", path.display()).into());
    }
    Ok(db::open(&path)?)
}

pub(crate) fn load_key(data: &Path) -> Res<Keypair> {
    let text = fs::read_to_string(key_path(data))
        .map_err(|e| format!("server.key: {e}; сначала нужен init"))?;
    let private: [u8; 32] = STANDARD
        .decode(text.trim_end())
        .ok()
        .and_then(|v| v.try_into().ok())
        .ok_or("server.key: ожидается base64 от 32 байт")?;
    let mut dh = DefaultResolver
        .resolve_dh(&DHChoice::Curve25519)
        .ok_or("нет Curve25519")?;
    dh.set(&private);
    let public = dh.pubkey().try_into()?;
    Ok(Keypair { private, public })
}

fn save_key(path: &Path, private: &[u8; 32]) -> io::Result<()> {
    let tmp = path.with_extension("tmp");
    let _ = fs::remove_file(&tmp);
    let mut file = private_file(&tmp)?;
    writeln!(file, "{}", STANDARD.encode(private))?;
    file.sync_all()?;
    drop(file);
    fs::rename(&tmp, path)
}

fn private_dir(path: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(path)
}

fn private_file(path: &Path) -> io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_in_authenticator() {
        let uri = Admin {
            totp_secret: vec![0; 20],
        }
        .otpauth();
        assert!(uri.starts_with("otpauth://totp/Astward%20Remote:admin?secret=AAAA"));
        assert!(uri.contains("&issuer=Astward%20Remote&"));
    }
}
