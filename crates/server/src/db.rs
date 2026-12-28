//! SQLite в потоке-владельце. Остальной код передаёт ему замыкания.

use crate::util::{clip, log};
use rusqlite::{params, Connection, Transaction, TransactionBehavior};
use serde_json::Value;
use std::{fmt, path::Path, time::Duration};
use tokio::sync::{mpsc, oneshot};

/// Номер версии схемы равен числу применённых миграций. Готовые миграции не править, только добавлять.
const MIGRATIONS: &[&str] = &[
    "
CREATE TABLE settings (name TEXT PRIMARY KEY, value TEXT NOT NULL) WITHOUT ROWID;
CREATE TABLE admin (
  id INTEGER PRIMARY KEY CHECK (id = 1),
  password_hash TEXT NOT NULL,
  totp_secret BLOB NOT NULL,
  totp_last_step INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE sessions (
  hash BLOB PRIMARY KEY,
  created_at INTEGER NOT NULL,
  expires_at INTEGER NOT NULL
) WITHOUT ROWID;
CREATE TABLE enroll_tokens (
  hash BLOB PRIMARY KEY,
  name TEXT NOT NULL,
  expires_at INTEGER NOT NULL,
  used_at INTEGER
) WITHOUT ROWID;
CREATE TABLE machines (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  name TEXT NOT NULL,
  groups TEXT NOT NULL DEFAULT '[]',
  public_key BLOB NOT NULL UNIQUE,
  created_at INTEGER NOT NULL,
  revoked_at INTEGER,
  last_seen INTEGER NOT NULL,
  last_ip TEXT NOT NULL,
  needs_update INTEGER NOT NULL DEFAULT 0,
  hello TEXT NOT NULL
);
CREATE TABLE tasks (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  machine_id INTEGER NOT NULL REFERENCES machines(id),
  module TEXT NOT NULL,
  action TEXT NOT NULL,
  args TEXT NOT NULL,
  run_as TEXT NOT NULL,
  timeout_ms INTEGER,
  state TEXT NOT NULL,
  created_by TEXT NOT NULL,
  created_at INTEGER NOT NULL,
  finished_at INTEGER,
  exit_code INTEGER,
  result TEXT,
  error_code TEXT,
  error_message TEXT
);
CREATE INDEX tasks_finished ON tasks(finished_at);
CREATE TABLE task_output (
  task_id INTEGER NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
  stream INTEGER NOT NULL,
  data BLOB NOT NULL,
  truncated INTEGER NOT NULL,
  PRIMARY KEY (task_id, stream)
);
CREATE TABLE audit (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  at INTEGER NOT NULL,
  actor TEXT NOT NULL,
  ip TEXT,
  action TEXT NOT NULL,
  machine_id INTEGER,
  task_id INTEGER,
  detail TEXT NOT NULL
);
CREATE TRIGGER audit_no_update BEFORE UPDATE ON audit BEGIN SELECT RAISE(ABORT, 'append only'); END;
CREATE TRIGGER audit_no_delete BEFORE DELETE ON audit BEGIN SELECT RAISE(ABORT, 'append only'); END;
",
    "
CREATE TABLE modules (
  name TEXT NOT NULL,
  sha256 TEXT NOT NULL,
  machine_id INTEGER NOT NULL,
  version TEXT NOT NULL,
  target TEXT NOT NULL,
  size INTEGER NOT NULL,
  manifest TEXT NOT NULL,
  signature TEXT,
  signed INTEGER NOT NULL,
  uploaded INTEGER NOT NULL,
  PRIMARY KEY (name, sha256, machine_id)
);
CREATE TABLE inputs (
  task_id INTEGER PRIMARY KEY REFERENCES tasks(id) ON DELETE CASCADE,
  size INTEGER NOT NULL,
  sha256 TEXT,
  received INTEGER NOT NULL DEFAULT 0,
  touched_at INTEGER NOT NULL
);
CREATE TABLE artifacts (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  task_id INTEGER NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
  name TEXT NOT NULL,
  size INTEGER NOT NULL,
  complete INTEGER NOT NULL,
  created_at INTEGER NOT NULL,
  UNIQUE (task_id, name)
);
CREATE INDEX tasks_machine ON tasks(machine_id, id);
CREATE INDEX audit_action ON audit(action, id);
",
    "
ALTER TABLE tasks ADD COLUMN token_id INTEGER;
ALTER TABLE tasks ADD COLUMN script_id INTEGER;
ALTER TABLE tasks ADD COLUMN ttl_s INTEGER NOT NULL DEFAULT 0;
ALTER TABLE tasks ADD COLUMN expires_at INTEGER NOT NULL DEFAULT 0;
ALTER TABLE tasks ADD COLUMN approval_until INTEGER;
ALTER TABLE tasks ADD COLUMN approved INTEGER NOT NULL DEFAULT 0;
ALTER TABLE tasks ADD COLUMN wakes INTEGER;
CREATE INDEX tasks_state ON tasks(state);
CREATE INDEX tasks_token ON tasks(token_id, id);
CREATE TABLE tokens (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  name TEXT NOT NULL,
  hash BLOB NOT NULL UNIQUE,
  machines TEXT NOT NULL,
  actions TEXT NOT NULL,
  created_at INTEGER NOT NULL
);
CREATE TABLE modes (
  token_id INTEGER NOT NULL REFERENCES tokens(id) ON DELETE CASCADE,
  machine_id INTEGER NOT NULL,
  mode TEXT NOT NULL,
  expires_at INTEGER,
  PRIMARY KEY (token_id, machine_id)
) WITHOUT ROWID;
CREATE TABLE grants (
  token_id INTEGER NOT NULL REFERENCES tokens(id) ON DELETE CASCADE,
  machine_id INTEGER NOT NULL,
  expires_at INTEGER NOT NULL,
  PRIMARY KEY (token_id, machine_id)
) WITHOUT ROWID;
CREATE TABLE rules (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  token_id INTEGER NOT NULL REFERENCES tokens(id) ON DELETE CASCADE,
  machine_id INTEGER NOT NULL,
  module TEXT NOT NULL,
  action TEXT NOT NULL,
  args TEXT NOT NULL,
  run_as TEXT NOT NULL,
  sha256 TEXT NOT NULL,
  UNIQUE (token_id, machine_id, module, action, args, run_as, sha256)
);
CREATE TABLE scripts (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  name TEXT NOT NULL,
  module TEXT NOT NULL,
  action TEXT NOT NULL,
  args TEXT NOT NULL,
  run_as TEXT NOT NULL,
  machines TEXT NOT NULL
);
CREATE TABLE requests (
  token_id INTEGER NOT NULL,
  request_id TEXT NOT NULL,
  body BLOB NOT NULL,
  tasks TEXT NOT NULL,
  created_at INTEGER NOT NULL,
  PRIMARY KEY (token_id, request_id)
) WITHOUT ROWID;
CREATE TABLE agent_updates (
  sha256 TEXT PRIMARY KEY,
  version TEXT NOT NULL,
  target TEXT NOT NULL,
  size INTEGER NOT NULL,
  manifest TEXT NOT NULL,
  signature TEXT NOT NULL,
  added_at INTEGER NOT NULL
) WITHOUT ROWID;
",
];

#[derive(Debug)]
pub enum DbError {
    Sql(rusqlite::Error),
    TooNew(i64),
    Closed,
}

impl fmt::Display for DbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DbError::Sql(e) => write!(f, "база: {e}"),
            DbError::TooNew(v) => write!(f, "база новее программы (схема {v})"),
            DbError::Closed => f.write_str("база закрыта"),
        }
    }
}

impl std::error::Error for DbError {}

impl From<rusqlite::Error> for DbError {
    fn from(e: rusqlite::Error) -> Self {
        DbError::Sql(e)
    }
}

type Job = Box<dyn FnOnce(&mut Connection) + Send>;

#[derive(Clone)]
pub struct Db(mpsc::Sender<Job>);

impl Db {
    pub fn spawn(mut conn: Connection) -> std::io::Result<Db> {
        let (tx, mut rx) = mpsc::channel::<Job>(256);
        std::thread::Builder::new()
            .name("db".into())
            .spawn(move || {
                while let Some(job) = rx.blocking_recv() {
                    job(&mut conn);
                }
            })?;
        Ok(Db(tx))
    }

    /// Выполняет `f` одной транзакцией. Начатая работа доводится до конца, даже если вызвавший ушёл.
    pub async fn call<T, F>(&self, f: F) -> Result<T, DbError>
    where
        T: Send + 'static,
        F: FnOnce(&Transaction) -> rusqlite::Result<T> + Send + 'static,
    {
        let (tx, rx) = oneshot::channel();
        let job: Job = Box::new(move |conn| {
            let result = with_tx(conn, f);
            if let Err(e) = &result {
                log!("ошибка базы: {e}");
            }
            let _ = tx.send(result);
        });
        self.0.send(job).await.map_err(|_| DbError::Closed)?;
        Ok(rx.await.map_err(|_| DbError::Closed)??)
    }
}

/// Immediate: параллельно в базу пишет `homectl-server enroll`, а повышение читающей транзакции
/// до пишущей при этом упало бы сразу, без ожидания.
pub fn with_tx<T>(
    conn: &mut Connection,
    f: impl FnOnce(&Transaction) -> rusqlite::Result<T>,
) -> rusqlite::Result<T> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let value = f(&tx)?;
    tx.commit()?;
    Ok(value)
}

pub fn open(path: &Path) -> Result<Connection, DbError> {
    let conn = Connection::open(path)?;
    conn.busy_timeout(Duration::from_secs(5))?;
    conn.query_row("PRAGMA journal_mode = WAL", [], |_| Ok(()))?;
    conn.pragma_update(None, "foreign_keys", true)?;
    migrate(conn)
}

fn migrate(mut conn: Connection) -> Result<Connection, DbError> {
    let have: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    let done = usize::try_from(have)
        .ok()
        .filter(|n| *n <= MIGRATIONS.len())
        .ok_or(DbError::TooNew(have))?;
    for (i, sql) in MIGRATIONS.iter().enumerate().skip(done) {
        with_tx(&mut conn, |tx| {
            tx.execute_batch(sql)?;
            tx.pragma_update(None, "user_version", (i + 1) as i64)
        })?;
    }
    Ok(conn)
}

#[derive(Default)]
pub struct Audit<'a> {
    pub actor: &'a str,
    pub ip: Option<&'a str>,
    pub action: &'a str,
    pub machine: Option<i64>,
    pub task: Option<i64>,
    pub detail: Value,
}

pub fn audit(conn: &Connection, at: i64, a: Audit) -> rusqlite::Result<()> {
    conn.prepare_cached(
        "INSERT INTO audit (at, actor, ip, action, machine_id, task_id, detail) VALUES (?,?,?,?,?,?,?)",
    )?
    .execute(params![
        at,
        a.actor,
        a.ip,
        a.action,
        a.machine,
        a.task,
        a.detail.to_string()
    ])?;
    Ok(())
}

/// Аргументы для журнала: он хранится бессрочно, поэтому обрезаем.
pub fn audit_args(args: &str) -> Value {
    let mut args = args.to_owned();
    clip(&mut args, 4096);
    Value::String(args)
}

#[cfg(test)]
pub fn memory() -> Connection {
    migrate(Connection::open_in_memory().unwrap()).unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migrations_are_idempotent_and_refuse_newer() {
        let conn = migrate(memory()).unwrap();
        conn.pragma_update(None, "user_version", 999).unwrap();
        assert!(matches!(migrate(conn), Err(DbError::TooNew(999))));
    }

    #[test]
    fn audit_is_append_only() {
        let conn = memory();
        audit(&conn, 1, Audit::default()).unwrap();
        assert!(conn.execute("DELETE FROM audit", []).is_err());
        assert!(conn.execute("UPDATE audit SET at = 2", []).is_err());
    }
}
