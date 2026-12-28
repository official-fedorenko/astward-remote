//! Живое состояние: соединения агентов и задачи, которые сейчас у них.
//! Очередь, терминал и события панели будут жить рядом; истина о завершённом лежит в базе.

use crate::util::lock;
use homectl_proto::{
    frame::{STREAM_RESULT, STREAM_STDERR, STREAM_STDOUT},
    msg::{Id, TaskMsg},
    Control, INITIAL_WINDOW,
};
use std::{
    collections::{HashMap, HashSet},
    sync::Mutex,
};
use tokio::sync::mpsc;

pub const MAX_OUTPUT: usize = 1024 * 1024;
const MAX_ACTIVE_PER_CONN: usize = 64;
/// `credit` выдаётся четвертями окна: протокол требует не позже половины.
const CREDIT_STEP: u64 = INITIAL_WINDOW / 4;

#[derive(Default)]
pub struct Hub(Mutex<Inner>);

#[derive(Default)]
struct Inner {
    closed: bool,
    next_conn: u64,
    /// Соединения, которые ещё не записали свой конец в базу, включая заменённые.
    running: usize,
    /// Запись здесь держит единственный отправитель: удалить её значит закрыть соединение.
    conns: HashMap<i64, Conn>,
    active: HashMap<u64, Active>,
}

struct Conn {
    id: u64,
    tx: mpsc::Sender<Control>,
}

struct Active {
    conn: u64,
    machine: i64,
    running: bool,
    /// Итог уже пишется в базу, новые сообщения об этой задаче игнорируются.
    ending: bool,
    /// Идёт передача артефакта: поток 3 сейчас не результат.
    artifact: bool,
    output: Output,
    windows: HashMap<u8, Window>,
}

#[derive(Default, Clone)]
pub struct Buf {
    pub data: Vec<u8>,
    pub truncated: bool,
}

impl Buf {
    fn push(&mut self, bytes: &[u8]) {
        let room = MAX_OUTPUT - self.data.len();
        self.truncated |= bytes.len() > room;
        self.data.extend_from_slice(&bytes[..bytes.len().min(room)]);
    }
}

#[derive(Default, Clone)]
pub struct Output {
    pub stdout: Buf,
    pub stderr: Buf,
    /// Поток 3 без `artifact`: большой результат.
    pub large: Buf,
}

struct Window {
    left: u64,
    owed: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Data {
    Nothing,
    Credit(u64),
    /// Отправитель вышел за окно.
    Violation,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Dispatch {
    Sent,
    Offline,
    Busy,
}

impl Hub {
    /// Новое соединение машины; прежнее закрывается. `None`: сервер останавливается.
    pub fn join(&self, machine: i64) -> Option<(u64, mpsc::Receiver<Control>)> {
        let mut h = lock(&self.0);
        if h.closed {
            return None;
        }
        h.next_conn += 1;
        h.running += 1;
        let id = h.next_conn;
        let (tx, rx) = mpsc::channel(256);
        h.conns.insert(machine, Conn { id, tx });
        Some((id, rx))
    }

    /// Соединение закончилось: возвращает его незавершённые задачи. После записи их итогов
    /// нужен вызов `left`.
    pub fn leave(&self, machine: i64, conn: u64) -> Vec<(u64, Output)> {
        let mut h = lock(&self.0);
        if h.conns.get(&machine).is_some_and(|c| c.id == conn) {
            h.conns.remove(&machine);
        }
        h.active
            .iter_mut()
            .filter(|(_, t)| t.conn == conn && !t.ending)
            .map(|(id, t)| {
                t.ending = true;
                (*id, t.output.clone())
            })
            .collect()
    }

    pub fn left(&self) {
        lock(&self.0).running -= 1;
    }

    pub fn kick(&self, machine: i64) {
        lock(&self.0).conns.remove(&machine);
    }

    pub fn close(&self) {
        let mut h = lock(&self.0);
        h.closed = true;
        h.conns.clear();
    }

    pub fn is_idle(&self) -> bool {
        lock(&self.0).running == 0
    }

    pub fn online(&self) -> HashSet<i64> {
        lock(&self.0).conns.keys().copied().collect()
    }

    /// Отправка и учёт под одной блокировкой: иначе задача, попавшая в момент обрыва,
    /// осталась бы без хозяина.
    pub fn dispatch(&self, machine: i64, task: TaskMsg) -> Dispatch {
        let mut h = lock(&self.0);
        let Some((conn, tx)) = h.conns.get(&machine).map(|c| (c.id, c.tx.clone())) else {
            return Dispatch::Offline;
        };
        if h.active.values().filter(|t| t.conn == conn).count() >= MAX_ACTIVE_PER_CONN {
            return Dispatch::Busy;
        }
        let id = task.id;
        match tx.try_send(Control::Task(task)) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(_)) => return Dispatch::Busy,
            Err(mpsc::error::TrySendError::Closed(_)) => return Dispatch::Offline,
        }
        h.active.insert(
            id,
            Active {
                conn,
                machine,
                running: false,
                ending: false,
                artifact: false,
                output: Output::default(),
                windows: HashMap::new(),
            },
        );
        Dispatch::Sent
    }

    /// `None`: задачи нет среди живых. `Some(false)`: очередь соединения забита.
    pub fn cancel(&self, id: u64) -> Option<bool> {
        let h = lock(&self.0);
        let task = h.active.get(&id).filter(|t| !t.ending)?;
        let conn = h.conns.get(&task.machine).filter(|c| c.id == task.conn)?;
        Some(conn.tx.try_send(Control::Cancel(Id { id })).is_ok())
    }

    pub fn accepted(&self, conn: u64, id: u64) -> bool {
        self.with(conn, id, |t| !std::mem::replace(&mut t.running, true))
            .unwrap_or(false)
    }

    pub fn artifact(&self, conn: u64, id: u64, open: bool) {
        self.with(conn, id, |t| t.artifact = open);
    }

    pub fn data(&self, conn: u64, id: u64, stream: u8, bytes: &[u8]) -> Data {
        self.with(conn, id, |t| {
            let n = bytes.len() as u64;
            let w = t.windows.entry(stream).or_insert(Window {
                left: INITIAL_WINDOW,
                owed: 0,
            });
            if n > w.left {
                return Data::Violation;
            }
            w.left -= n;
            w.owed += n;
            let credit = if w.owed >= CREDIT_STEP {
                w.left += w.owed;
                Data::Credit(std::mem::take(&mut w.owed))
            } else {
                Data::Nothing
            };
            match stream {
                STREAM_STDOUT => t.output.stdout.push(bytes),
                STREAM_STDERR => t.output.stderr.push(bytes),
                STREAM_RESULT if !t.artifact => t.output.large.push(bytes),
                _ => {}
            }
            credit
        })
        .unwrap_or(Data::Nothing)
    }

    /// Начало завершения: забирает вывод. Задача остаётся видна, пока итог не в базе (`forget`).
    pub fn finishing(&self, conn: u64, id: u64) -> Option<Output> {
        self.with(conn, id, |t| {
            t.ending = true;
            t.output.clone()
        })
    }

    pub fn forget(&self, id: u64) {
        lock(&self.0).active.remove(&id);
    }

    /// Вывод на текущий момент для `GET /tasks/{id}`.
    pub fn peek(&self, id: u64) -> Option<Output> {
        lock(&self.0).active.get(&id).map(|t| Output {
            large: Buf::default(),
            ..t.output.clone()
        })
    }

    /// Чужая, закрытая и неизвестная задача неразличимы: `None`.
    fn with<T>(&self, conn: u64, id: u64, f: impl FnOnce(&mut Active) -> T) -> Option<T> {
        lock(&self.0)
            .active
            .get_mut(&id)
            .filter(|t| t.conn == conn && !t.ending)
            .map(f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use homectl_proto::msg::RunAsWire;

    fn task(id: u64) -> TaskMsg {
        TaskMsg {
            id,
            module: "exec".into(),
            action: "run".into(),
            args: serde_json::json!({}),
            timeout_ms: Some(1),
            run_as: RunAsWire::User,
        }
    }

    #[test]
    fn window_credit_and_output_limit() {
        let hub = Hub::default();
        let (conn, _rx) = hub.join(1).unwrap();
        assert_eq!(hub.dispatch(1, task(5)), Dispatch::Sent);
        let chunk = vec![b'x'; 32 * 1024];
        let mut left = INITIAL_WINDOW;
        for _ in 0..64 {
            left -= chunk.len() as u64;
            match hub.data(conn, 5, 1, &chunk) {
                Data::Credit(n) => left += n,
                Data::Nothing => {}
                Data::Violation => panic!("в пределах окна"),
            }
            assert!(left > INITIAL_WINDOW / 2, "credit опоздал");
        }
        let out = hub.finishing(conn, 5).unwrap();
        assert!(out.stdout.data.len() == MAX_OUTPUT && out.stdout.truncated);
        assert_eq!(hub.data(conn, 5, 1, b"x"), Data::Nothing, "уже закрыта");
    }

    #[test]
    fn overrun_and_foreign_connection() {
        let hub = Hub::default();
        let (a, _ra) = hub.join(1).unwrap();
        let (b, _rb) = hub.join(2).unwrap();
        hub.dispatch(1, task(5));
        assert_eq!(hub.data(b, 5, 1, b"x"), Data::Nothing);
        assert!(!hub.accepted(b, 5) && hub.finishing(b, 5).is_none());
        assert!(hub.peek(5).unwrap().stdout.data.is_empty());
        let huge = vec![0; INITIAL_WINDOW as usize + 1];
        assert_eq!(hub.data(a, 5, 1, &huge), Data::Violation);
    }

    #[test]
    fn artifact_bytes_are_not_a_result() {
        let hub = Hub::default();
        let (c, _rx) = hub.join(1).unwrap();
        hub.dispatch(1, task(5));
        hub.artifact(c, 5, true);
        hub.data(c, 5, 3, b"file");
        hub.artifact(c, 5, false);
        hub.data(c, 5, 3, b"{}");
        assert_eq!(hub.finishing(c, 5).unwrap().large.data, b"{}");
    }

    #[test]
    fn replacement_keeps_tasks_with_their_connection() {
        let hub = Hub::default();
        let (old, mut old_rx) = hub.join(1).unwrap();
        hub.dispatch(1, task(5));
        let (new, _rx) = hub.join(1).unwrap();
        assert!(matches!(old_rx.try_recv(), Ok(Control::Task(_))));
        assert!(old_rx.try_recv().is_err() && old_rx.is_closed());
        assert_eq!(hub.cancel(5), None);
        hub.dispatch(1, task(6));
        let lost: Vec<u64> = hub.leave(1, old).into_iter().map(|t| t.0).collect();
        assert_eq!(lost, [5]);
        assert!(hub.online().contains(&1), "уход старого не трогает нового");
        assert_eq!(hub.leave(1, new).len(), 1);
        assert_eq!(hub.dispatch(1, task(7)), Dispatch::Offline);
    }

    #[test]
    fn active_limit() {
        let hub = Hub::default();
        let _rx = hub.join(1).unwrap();
        for id in 1..=64 {
            assert_eq!(hub.dispatch(1, task(id)), Dispatch::Sent);
        }
        assert_eq!(hub.dispatch(1, task(65)), Dispatch::Busy);
    }
}
