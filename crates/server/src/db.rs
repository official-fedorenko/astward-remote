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
    // `before`: что действует после срока `full` и после «Стоп».
    "
ALTER TABLE modes ADD COLUMN before TEXT NOT NULL DEFAULT 'ask';
ALTER TABLE tasks ADD COLUMN bytes INTEGER NOT NULL DEFAULT 0;
UPDATE tasks SET bytes = 512 + length(CAST(args AS BLOB)) + coalesce(length(CAST(result AS BLOB)), 0)
  + (SELECT coalesce(sum(length(data)), 0) FROM task_output WHERE task_id = id);
DROP INDEX tasks_token;
CREATE INDEX tasks_history ON tasks(token_id, id, bytes);
CREATE TABLE usage (
  token_id INTEGER NOT NULL,
  day INTEGER NOT NULL,
  tasks INTEGER NOT NULL,
  bytes INTEGER NOT NULL,
  PRIMARY KEY (token_id, day)
) WITHOUT ROWID;
",
    // Последнее обновление агента: JSON `updates::Last`.
    "ALTER TABLE machines ADD COLUMN last_update TEXT",
    // История обрезается по времени окончания.
    "
DROP INDEX tasks_history;
CREATE INDEX tasks_history ON tasks(token_id, finished_at, id, bytes);
",
    // `setup`: модули, которые сервер ещё не поставил машине, подключённой установщиком.
    "
CREATE TABLE invites (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  hash BLOB NOT NULL UNIQUE,
  name TEXT NOT NULL,
  target TEXT NOT NULL,
  created_at INTEGER NOT NULL,
  used INTEGER NOT NULL DEFAULT 0,
  revoked_at INTEGER
);
CREATE TABLE setup (
  machine_id INTEGER NOT NULL,
  module TEXT NOT NULL,
  task_id INTEGER,
  tries INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (machine_id, module)
) WITHOUT ROWID;
CREATE INDEX setup_task ON setup(task_id);
",
    // Каким приглашением подключилась машина. У прежних это есть только в журнале.
    "
ALTER TABLE machines ADD COLUMN invite_id INTEGER;
UPDATE machines SET invite_id = (SELECT json_extract(detail, '$.invite') FROM audit
  WHERE action = 'machine.enroll' AND machine_id = machines.id LIMIT 1);
",
    // `secret`: в `args` скрытый вид, настоящие аргументы только в памяти.
    "ALTER TABLE tasks ADD COLUMN secret INTEGER NOT NULL DEFAULT 0",
    // Нейросети, подключённые кнопкой. `host`: где она работает, без него подключает файл.
    // `code`: хеш одноразового кода. Режим начинает действовать, когда код обменян на токен.
    "
CREATE TABLE assistants (
  token_id INTEGER PRIMARY KEY REFERENCES tokens(id) ON DELETE CASCADE,
  slug TEXT NOT NULL UNIQUE,
  host INTEGER,
  mode TEXT NOT NULL,
  full_s INTEGER,
  code BLOB UNIQUE,
  code_until INTEGER,
  task_id INTEGER,
  ready_at INTEGER,
  error_code TEXT,
  error_message TEXT
);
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
        self.run(move |conn| with_tx(conn, f)).await
    }

    /// То же для работы, которая сама делится на транзакции.
    pub async fn run<T, F>(&self, f: F) -> Result<T, DbError>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> rusqlite::Result<T> + Send + 'static,
    {
        let (tx, rx) = oneshot::channel();
        let job: Job = Box::new(move |conn| {
            let result = f(conn);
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

/// Аргументы для журнала: он хранится бессрочно, поэтому обрезаем. У токена LLM короче:
/// размер его журнала не должен зависеть от того, что он шлёт.
pub fn audit_args(args: &str, llm: bool) -> Value {
    let mut args = args.to_owned();
    clip(&mut args, if llm { 512 } else { 4096 });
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
    fn sizes_and_modes_of_old_base() {
        let old = Connection::open_in_memory().unwrap();
        for sql in &MIGRATIONS[..3] {
            old.execute_batch(sql).unwrap();
        }
        old.execute_batch(
            "INSERT INTO machines (id, name, public_key, created_at, last_seen, last_ip, hello)
             VALUES (1, 'pc', x'01', 0, 0, '', '{}');
             INSERT INTO tasks (id, machine_id, module, action, args, run_as, state, created_by,
                                created_at, result)
             VALUES (1, 1, 'exec', 'run', '{}', 'user', 'ok', 'panel', 0, '\"я\"');
             INSERT INTO task_output VALUES (1, 1, x'0102', 0), (1, 2, x'03', 0);
             INSERT INTO tokens VALUES (1, 'x', x'01', '[1]', '[]', 0);
             INSERT INTO modes VALUES (1, 1, 'full', NULL);
             PRAGMA user_version = 3",
        )
        .unwrap();
        let conn = migrate(old).unwrap();
        let found: (i64, String) = conn
            .query_row("SELECT bytes, before FROM tasks, modes", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!(found, (512 + 2 + 4 + 3, "ask".into()));
    }

    #[test]
    fn schema_6_gets_installer_tables() {
        let old = Connection::open_in_memory().unwrap();
        for sql in &MIGRATIONS[..6] {
            old.execute_batch(sql).unwrap();
        }
        old.execute_batch(
            "INSERT INTO machines (id, name, public_key, created_at, last_seen, last_ip, hello)
             VALUES (1, 'pc', x'01', 5, 6, '::1', '{}'), (2, 'ноут', x'02', 7, 8, '::1', '{}');
             INSERT INTO enroll_tokens VALUES (x'03', 'x', 9, NULL);
             PRAGMA user_version = 6",
        )
        .unwrap();
        let conn = migrate(old).unwrap();
        let names: String = conn
            .query_row(
                "SELECT group_concat(name || created_at) FROM machines",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(names, "pc5,ноут7");
        assert!(crate::installer::pairing(&conn).unwrap());
        // Прежним машинам сервер сам ничего не ставит, и приглашений у них нет.
        let left: i64 = conn
            .query_row(
                "SELECT (SELECT count(*) FROM setup) + (SELECT count(*) FROM invites)
                      + (SELECT count(invite_id) FROM machines)",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(left, 0);
    }

    #[test]
    fn schema_7_learns_invites_from_journal() {
        let old = Connection::open_in_memory().unwrap();
        for sql in &MIGRATIONS[..7] {
            old.execute_batch(sql).unwrap();
        }
        old.execute_batch(
            "INSERT INTO machines (id, name, public_key, created_at, last_seen, last_ip, hello)
             VALUES (1, 'a', x'01', 0, 0, '', '{}'), (2, 'b', x'02', 0, 0, '', '{}'),
                    (3, 'c', x'03', 0, 0, '', '{}');
             INSERT INTO audit (at, actor, action, machine_id, detail) VALUES
               (0, 'agent', 'machine.enroll', 1, '{\"name\":\"a\",\"invite\":5}'),
               (0, 'agent', 'machine.enroll', 2, '{\"name\":\"b\"}');
             PRAGMA user_version = 7",
        )
        .unwrap();
        let conn = migrate(old).unwrap();
        let found: Vec<Option<i64>> = conn
            .prepare("SELECT invite_id FROM machines ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(found, [Some(5), None, None]);
    }

    #[test]
    fn schema_8_keeps_tasks() {
        let old = Connection::open_in_memory().unwrap();
        for sql in &MIGRATIONS[..8] {
            old.execute_batch(sql).unwrap();
        }
        old.execute_batch(
            "INSERT INTO machines (id, name, public_key, created_at, last_seen, last_ip, hello,
                                   invite_id)
             VALUES (1, 'pc', x'01', 0, 0, '', '{}', 4);
             INSERT INTO tasks (id, machine_id, module, action, args, run_as, state, created_by,
                                created_at, ttl_s)
             VALUES (3, 1, 'exec', 'run', '{\"cmd\":\"x\"}', 'user', 'ok', 'panel', 0, 0),
                    (4, 1, 'exec', 'run', '{}', 'user', 'queued', 'panel', 0, 60);
             INSERT INTO task_output VALUES (3, 1, x'0102', 0);
             INSERT INTO tokens VALUES (1, 'x', x'01', '[1]', '[]', 0);
             INSERT INTO requests VALUES (1, 'r', x'0a', '[3]', 0);
             PRAGMA user_version = 8",
        )
        .unwrap();
        let conn = migrate(old).unwrap();
        crate::tasks::lose_all_unfinished(&conn, 1).unwrap();
        let found: String = conn
            .query_row(
                "SELECT group_concat(id || state || args || secret) FROM tasks",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(found, r#"3ok{"cmd":"x"}0,4queued{}0"#);
        let rest: i64 = conn
            .query_row(
                "SELECT invite_id + (SELECT count(*) FROM task_output)
                      + (SELECT count(*) FROM requests) FROM machines",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(rest, 6);
    }

    #[test]
    fn schema_9_keeps_tokens() {
        let old = Connection::open_in_memory().unwrap();
        for sql in &MIGRATIONS[..9] {
            old.execute_batch(sql).unwrap();
        }
        old.execute_batch(
            "INSERT INTO tokens VALUES (4, 'x', x'01', '[1]', '[\"*\"]', 0);
             INSERT INTO modes (token_id, machine_id, mode, before) VALUES (4, 1, 'full', 'off');
             PRAGMA user_version = 9",
        )
        .unwrap();
        let conn = migrate(old).unwrap();
        let found: String = conn
            .query_row(
                "SELECT name || hex(hash) || machines || actions || mode || before
                 FROM tokens, modes",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(found, r#"x01[1]["*"]fulloff"#);
        // Обычный токен подключением не считается.
        assert!(crate::assistants::state(&conn, 4, 0).unwrap().is_none());
    }

    #[test]
    fn audit_is_append_only() {
        let conn = memory();
        audit(&conn, 1, Audit::default()).unwrap();
        assert!(conn.execute("DELETE FROM audit", []).is_err());
        assert!(conn.execute("UPDATE audit SET at = 2", []).is_err());
    }
}
