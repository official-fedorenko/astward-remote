//! Живое состояние: соединения агентов и задачи, которые сейчас у них.
//! Истина о завершённом лежит в базе.

use crate::{
    flow::{DownTx, Window},
    inputs::Input,
    terminal::{Live, Terminal},
    util::lock,
};
use homectl_proto::{
    frame::{STREAM_RESULT, STREAM_STDERR, STREAM_STDOUT},
    msg::{Credit, Id, TaskMsg},
    Control, INITIAL_WINDOW,
};
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::mpsc;

pub const MAX_OUTPUT: usize = 1024 * 1024;
/// Вывод всех живых задач вместе: сервер работает и на маленьком VPS.
const MAX_HELD: usize = 64 * 1024 * 1024;
const MAX_ACTIVE_PER_CONN: usize = 64;
/// Из них задачи токенов LLM: остальное место всегда есть у владельца.
const MAX_LLM_PER_CONN: usize = 32;
/// С запасом на все `credit` всех задач соединения: терять их нельзя.
const COMMANDS: usize = 1024;
/// `credit` выдаётся четвертями окна: протокол требует не позже половины.
const CREDIT_STEP: u64 = INITIAL_WINDOW / 4;

pub struct Hub {
    inner: Mutex<Inner>,
    /// Сколько ждать `done` после срока задачи или после отмены.
    grace: Duration,
}

#[derive(Default)]
struct Inner {
    closed: bool,
    next_conn: u64,
    /// Соединения, которые ещё не записали свой конец в базу, включая заменённые.
    running: usize,
    /// Запись здесь держит единственный отправитель: удалить её значит закрыть соединение.
    conns: HashMap<i64, Conn>,
    active: HashMap<u64, Active>,
    /// Байты вывода в `active`.
    held: usize,
}

struct Conn {
    id: u64,
    tx: mpsc::Sender<Control>,
    down: DownTx,
    /// `false`: протокол агента не подходит, соединение живёт только ради обновления.
    full: bool,
}

struct Active {
    conn: u64,
    machine: i64,
    llm: bool,
    /// Отмена уже ушла агенту.
    cancelled: bool,
    running: bool,
    /// Итог уже пишется в базу, новые сообщения об этой задаче игнорируются.
    ending: bool,
    /// Идёт передача артефакта: поток 3 сейчас не результат.
    artifact: bool,
    /// `None`: задача без срока, пока её не отменили.
    overdue: Option<Instant>,
    /// Arc, чтобы завершение и просмотр не копировали мегабайты под общей блокировкой.
    output: Arc<Output>,
    windows: HashMap<u8, Receiving>,
    /// Окно входа (поток 0).
    window: Arc<Window>,
    input: Option<Input>,
    terminal: Option<Arc<Terminal>>,
}

#[derive(Default, Clone)]
pub struct Buf {
    pub data: Vec<u8>,
    pub truncated: bool,
}

impl Buf {
    /// Сколько байт сохранено; остальное отброшено с пометкой.
    fn push(&mut self, bytes: &[u8], room: usize) -> usize {
        let n = bytes.len().min(MAX_OUTPUT - self.data.len()).min(room);
        self.truncated |= n < bytes.len();
        self.data.extend_from_slice(&bytes[..n]);
        n
    }
}

#[derive(Default, Clone)]
pub struct Output {
    pub stdout: Buf,
    pub stderr: Buf,
    /// Поток 3 без `artifact`: большой результат.
    pub large: Buf,
}

impl Output {
    fn len(&self) -> usize {
        self.stdout.data.len() + self.stderr.data.len() + self.large.data.len()
    }
}

struct Receiving {
    left: u64,
    /// Принято, но ещё не возвращено агенту.
    owed: u64,
}

impl Receiving {
    fn consumed(&mut self, n: u64) -> Option<u64> {
        self.owed += n;
        (self.owed >= CREDIT_STEP).then(|| {
            self.left += self.owed;
            std::mem::take(&mut self.owed)
        })
    }
}

#[derive(Debug, PartialEq)]
pub enum Data {
    /// Чужая, закрытая или неизвестная задача.
    Ignored,
    Taken(Vec<Credit>),
    /// Отправитель вышел за окно.
    Violation,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Dispatch {
    Sent,
    Offline,
    Busy,
}

/// Концы каналов, которые читает задача соединения.
pub struct Joined {
    pub conn: u64,
    pub commands: mpsc::Receiver<Control>,
}

pub type Unfinished = Vec<(u64, Arc<Output>)>;

impl Hub {
    pub fn new(grace: Duration) -> Self {
        Self {
            inner: Mutex::default(),
            grace,
        }
    }

    /// Новое соединение машины; прежнее закрывается. `None`: сервер останавливается.
    pub fn join(&self, machine: i64, down: DownTx, full: bool) -> Option<Joined> {
        let mut h = lock(&self.inner);
        if h.closed {
            return None;
        }
        h.next_conn += 1;
        h.running += 1;
        let id = h.next_conn;
        let (tx, commands) = mpsc::channel(COMMANDS);
        h.conns.insert(machine, Conn { id, tx, down, full });
        Some(Joined { conn: id, commands })
    }

    /// Соединение закончилось: возвращает его незавершённые задачи. После записи их итогов
    /// нужен вызов `left`.
    pub fn leave(&self, machine: i64, conn: u64) -> Unfinished {
        let mut h = lock(&self.inner);
        if h.conns.get(&machine).is_some_and(|c| c.id == conn) {
            h.conns.remove(&machine);
        }
        h.active
            .iter_mut()
            .filter(|(_, t)| t.conn == conn && !t.ending)
            .map(|(id, t)| (*id, t.finish()))
            .collect()
    }

    pub fn left(&self) {
        lock(&self.inner).running -= 1;
    }

    pub fn kick(&self, machine: i64) {
        lock(&self.inner).conns.remove(&machine);
    }

    pub fn close(&self) {
        let mut h = lock(&self.inner);
        h.closed = true;
        h.conns.clear();
    }

    pub fn is_idle(&self) -> bool {
        lock(&self.inner).running == 0
    }

    pub fn online(&self) -> HashSet<i64> {
        let h = lock(&self.inner);
        let full = h.conns.iter().filter(|(_, c)| c.full);
        full.map(|(id, _)| *id).collect()
    }

    /// Задача у агента или её итог ещё пишется.
    pub fn has(&self, id: u64) -> bool {
        lock(&self.inner).active.contains_key(&id)
    }

    /// Сообщение вне задач. `false`: машины нет на связи.
    pub fn offer(&self, machine: i64, message: Control) -> bool {
        let h = lock(&self.inner);
        h.conns
            .get(&machine)
            .is_some_and(|c| c.tx.try_send(message).is_ok())
    }

    /// Примет ли машина ещё задачу, если перед ней уйдут `more`, из них `more_llm` от токенов.
    pub fn room(&self, machine: i64, llm: bool, more: usize, more_llm: usize) -> Dispatch {
        lock(&self.inner).room(machine, llm, more, more_llm)
    }

    /// Отмену этой задачи агенту уже отправляли.
    pub fn cancelled(&self, id: u64) -> bool {
        lock(&self.inner)
            .active
            .get(&id)
            .is_some_and(|t| t.cancelled)
    }

    /// Отправка и учёт под одной блокировкой: иначе задача, попавшая в момент обрыва,
    /// осталась бы без хозяина.
    pub fn dispatch(
        &self,
        machine: i64,
        task: TaskMsg,
        input: Option<Input>,
        terminal: Option<Arc<Terminal>>,
        llm: bool,
    ) -> Dispatch {
        let mut h = lock(&self.inner);
        match h.room(machine, llm, 0, 0) {
            Dispatch::Sent => {}
            no => return no,
        }
        let Some((conn, tx)) = h.conns.get(&machine).map(|c| (c.id, c.tx.clone())) else {
            return Dispatch::Offline;
        };
        let id = task.id;
        let limit = task.timeout_ms.map(Duration::from_millis);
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
                llm,
                cancelled: false,
                running: false,
                ending: false,
                artifact: false,
                overdue: limit.map(|l| Instant::now() + l + self.grace),
                output: Arc::default(),
                windows: HashMap::new(),
                window: Arc::default(),
                input,
                terminal,
            },
        );
        Dispatch::Sent
    }

    /// `None`: задачи нет среди живых. `Some(false)`: очередь соединения забита.
    pub fn cancel(&self, id: u64) -> Option<bool> {
        let mut h = lock(&self.inner);
        h.cancel(id, self.grace)
    }

    /// Выход из панели закрывает терминалы этой сессии.
    pub fn logout(&self, session: &[u8]) {
        let mut h = lock(&self.inner);
        let ids: Vec<u64> = h
            .active
            .iter()
            .filter(|(_, t)| t.terminal.as_ref().is_some_and(|x| x.logout(session)))
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            h.cancel(id, self.grace);
        }
    }

    /// Задачи, о которых агент молчит дольше срока. Ему напоминают об отмене,
    /// но место и состояние задачи от него больше не зависят.
    pub fn overdue(&self, now: Instant) -> Unfinished {
        let mut h = lock(&self.inner);
        let h = &mut *h;
        let mut out = Vec::new();
        for (id, t) in &mut h.active {
            if !t.ending && t.overdue.is_some_and(|at| now >= at) {
                if let Some(c) = h.conns.get(&t.machine).filter(|c| c.id == t.conn) {
                    let _ = c.tx.try_send(Control::Cancel(Id { id: *id }));
                }
                out.push((*id, t.finish()));
            }
        }
        out
    }

    pub fn accepted(&self, conn: u64, id: u64) -> bool {
        self.with(conn, id, |t| !std::mem::replace(&mut t.running, true))
            .unwrap_or(false)
    }

    /// `false`: задачи у этого соединения нет.
    pub fn artifact(&self, conn: u64, id: u64, open: bool) -> bool {
        self.with(conn, id, |t| t.artifact = open).is_some()
    }

    pub fn grant(&self, conn: u64, id: u64, bytes: u64) {
        self.with(conn, id, |t| t.window.grant(bytes));
    }

    /// Входной файл отдаётся один раз: второй `resume` ничего не получит.
    pub fn take_input(&self, conn: u64, id: u64) -> Option<(Input, Arc<Window>)> {
        self.with(conn, id, |t| Some((t.input.take()?, t.window.clone())))?
    }

    pub fn terminal(&self, id: u64) -> Option<Live> {
        let h = lock(&self.inner);
        let t = h.active.get(&id).filter(|t| !t.ending)?;
        let conn = h.conns.get(&t.machine).filter(|c| c.id == t.conn)?;
        Some(Live {
            conn: t.conn,
            terminal: t.terminal.clone()?,
            window: t.window.clone(),
            down: conn.down.clone(),
        })
    }

    /// Модуль экрана ответил вкладке.
    pub fn answered(&self, conn: u64, id: u64, viewer: u64) {
        self.with(conn, id, |t| {
            if let Some(terminal) = &t.terminal {
                terminal.answered(viewer);
            }
        });
    }

    pub fn data(&self, conn: u64, id: u64, stream: u8, bytes: &[u8]) -> Data {
        let mut h = lock(&self.inner);
        let room = MAX_HELD.saturating_sub(h.held);
        let mut kept = 0;
        let Some(t) = h.own(conn, id) else {
            return Data::Ignored;
        };
        let n = bytes.len() as u64;
        let w = t.windows.entry(stream).or_insert(Receiving {
            left: INITIAL_WINDOW,
            owed: 0,
        });
        if n > w.left {
            return Data::Violation;
        }
        w.left -= n;
        let seen = match &t.terminal {
            Some(terminal) => terminal.push(stream, bytes),
            None => {
                let keep = match stream {
                    STREAM_STDOUT => Some(&mut Arc::make_mut(&mut t.output).stdout),
                    STREAM_STDERR => Some(&mut Arc::make_mut(&mut t.output).stderr),
                    STREAM_RESULT if !t.artifact => Some(&mut Arc::make_mut(&mut t.output).large),
                    _ => None,
                };
                kept = keep.map_or(0, |buf| buf.push(bytes, room));
                vec![(stream, n)]
            }
        };
        let credits = t.consumed(id, &seen);
        h.held += kept;
        Data::Taken(credits)
    }

    /// Вкладка терминала забрала вывод: можно вернуть окно агенту.
    pub fn seen(&self, conn: u64, id: u64, seen: &[(u8, u64)]) {
        let mut h = lock(&self.inner);
        let Some(t) = h.own(conn, id) else {
            return;
        };
        let machine = t.machine;
        let credits = t.consumed(id, seen);
        if let Some(c) = h.conns.get(&machine).filter(|c| c.id == conn) {
            for credit in credits {
                let _ = c.tx.try_send(Control::Credit(credit));
            }
        }
    }

    /// Начало завершения. Задача остаётся видна, пока итог не в базе (`forget`).
    pub fn finishing(&self, conn: u64, id: u64) -> Option<Arc<Output>> {
        self.with(conn, id, Active::finish)
    }

    pub fn forget(&self, id: u64) -> Option<Arc<Terminal>> {
        let mut h = lock(&self.inner);
        let task = h.active.remove(&id)?;
        h.held -= task.output.len();
        task.terminal
    }

    /// Вывод на текущий момент для `GET /tasks/{id}`.
    pub fn peek(&self, id: u64) -> Option<Arc<Output>> {
        lock(&self.inner).active.get(&id).map(|t| t.output.clone())
    }

    fn with<T>(&self, conn: u64, id: u64, f: impl FnOnce(&mut Active) -> T) -> Option<T> {
        lock(&self.inner).own(conn, id).map(f)
    }
}

impl Inner {
    /// `Sent`: место есть.
    fn room(&self, machine: i64, llm: bool, more: usize, more_llm: usize) -> Dispatch {
        let Some(conn) = self.conns.get(&machine).filter(|c| c.full) else {
            return Dispatch::Offline;
        };
        let (mut all, mut of_llm) = (more, more_llm);
        for t in self.active.values().filter(|t| t.conn == conn.id) {
            all += 1;
            of_llm += usize::from(t.llm);
        }
        if all >= MAX_ACTIVE_PER_CONN || (llm && of_llm >= MAX_LLM_PER_CONN) {
            Dispatch::Busy
        } else {
            Dispatch::Sent
        }
    }

    /// Чужая, закрытая и неизвестная задача неразличимы: `None`.
    fn own(&mut self, conn: u64, id: u64) -> Option<&mut Active> {
        self.active
            .get_mut(&id)
            .filter(|t| t.conn == conn && !t.ending)
    }

    fn cancel(&mut self, id: u64, grace: Duration) -> Option<bool> {
        let task = self.active.get_mut(&id).filter(|t| !t.ending)?;
        let conn = self
            .conns
            .get(&task.machine)
            .filter(|c| c.id == task.conn)?;
        let until = Instant::now() + grace;
        task.overdue = Some(task.overdue.map_or(until, |at| at.min(until)));
        let sent = conn.tx.try_send(Control::Cancel(Id { id })).is_ok();
        task.cancelled |= sent;
        Some(sent)
    }
}

impl Active {
    fn finish(&mut self) -> Arc<Output> {
        self.ending = true;
        self.window.close();
        self.output.clone()
    }

    fn consumed(&mut self, id: u64, seen: &[(u8, u64)]) -> Vec<Credit> {
        seen.iter()
            .filter_map(|&(stream, n)| {
                let bytes = self.windows.get_mut(&stream)?.consumed(n)?;
                Some(Credit { id, stream, bytes })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use homectl_proto::msg::RunAsWire;

    const GRACE: Duration = Duration::from_secs(60);

    fn hub() -> Hub {
        Hub::new(GRACE)
    }

    fn join(hub: &Hub, machine: i64) -> (u64, mpsc::Receiver<Control>) {
        let j = hub.join(machine, mpsc::channel(1).0, true).unwrap();
        (j.conn, j.commands)
    }

    fn send(hub: &Hub, machine: i64, id: u64) -> Dispatch {
        let task = TaskMsg {
            id,
            module: "exec".into(),
            action: "run".into(),
            args: serde_json::json!({}),
            timeout_ms: Some(1000),
            run_as: RunAsWire::User,
        };
        hub.dispatch(machine, task, None, None, false)
    }

    #[test]
    fn window_credit_and_output_limit() {
        let hub = hub();
        let (conn, _rx) = join(&hub, 1);
        assert_eq!(send(&hub, 1, 5), Dispatch::Sent);
        let chunk = vec![b'x'; 32 * 1024];
        let mut left = INITIAL_WINDOW;
        for _ in 0..64 {
            left -= chunk.len() as u64;
            let Data::Taken(credits) = hub.data(conn, 5, 1, &chunk) else {
                panic!("в пределах окна");
            };
            left += credits.iter().map(|c| c.bytes).sum::<u64>();
            assert!(left > INITIAL_WINDOW / 2, "credit опоздал");
        }
        let out = hub.finishing(conn, 5).unwrap();
        assert!(out.stdout.data.len() == MAX_OUTPUT && out.stdout.truncated);
        assert_eq!(hub.data(conn, 5, 1, b"x"), Data::Ignored, "уже закрыта");
        hub.forget(5);
        assert_eq!(lock(&hub.inner).held, 0);
    }

    #[test]
    fn live_output_is_bounded_together() {
        let hub = hub();
        let conns: Vec<_> = (1..=2).map(|m| (m, join(&hub, m))).collect();
        let chunk = vec![b'x'; 32 * 1024];
        for (machine, (conn, _rx)) in &conns {
            for i in 0..40 {
                let id = *machine as u64 * 100 + i;
                send(&hub, *machine, id);
                for _ in 0..32 {
                    assert!(matches!(hub.data(*conn, id, 1, &chunk), Data::Taken(_)));
                }
            }
        }
        assert_eq!(lock(&hub.inner).held, MAX_HELD);
        assert!(hub.peek(239).unwrap().stdout.truncated);
        for (machine, (conn, _rx)) in &conns {
            for (id, out) in hub.leave(*machine, *conn) {
                // Вместе с этой ссылкой их две: вывод не скопирован.
                assert_eq!(Arc::strong_count(&out), 2);
                hub.forget(id);
            }
        }
        assert_eq!(lock(&hub.inner).held, 0);
    }

    #[test]
    fn overrun_and_foreign_connection() {
        let hub = hub();
        let (a, _ra) = join(&hub, 1);
        let (b, _rb) = join(&hub, 2);
        send(&hub, 1, 5);
        assert_eq!(hub.data(b, 5, 1, b"x"), Data::Ignored);
        assert!(!hub.accepted(b, 5) && hub.finishing(b, 5).is_none());
        assert!(!hub.artifact(b, 5, true) && hub.take_input(b, 5).is_none());
        assert!(hub.peek(5).unwrap().stdout.data.is_empty());
        let huge = vec![0; INITIAL_WINDOW as usize + 1];
        assert_eq!(hub.data(a, 5, 1, &huge), Data::Violation);
    }

    #[test]
    fn artifact_bytes_are_not_a_result() {
        let hub = hub();
        let (c, _rx) = join(&hub, 1);
        send(&hub, 1, 5);
        hub.artifact(c, 5, true);
        hub.data(c, 5, 3, b"file");
        hub.artifact(c, 5, false);
        hub.data(c, 5, 3, b"{}");
        assert_eq!(hub.finishing(c, 5).unwrap().large.data, b"{}");
    }

    #[test]
    fn replacement_keeps_tasks_with_their_connection() {
        let hub = hub();
        let (old, mut old_rx) = join(&hub, 1);
        send(&hub, 1, 5);
        let (new, _rx) = join(&hub, 1);
        assert!(matches!(old_rx.try_recv(), Ok(Control::Task(_))));
        assert!(old_rx.try_recv().is_err() && old_rx.is_closed());
        assert_eq!(hub.cancel(5), None);
        send(&hub, 1, 6);
        let lost: Vec<u64> = hub.leave(1, old).into_iter().map(|t| t.0).collect();
        assert_eq!(lost, [5]);
        assert!(hub.online().contains(&1), "уход старого не трогает нового");
        assert_eq!(hub.leave(1, new).len(), 1);
        assert_eq!(send(&hub, 1, 7), Dispatch::Offline);
    }

    #[test]
    fn active_limit() {
        let hub = hub();
        let _rx = join(&hub, 1);
        for id in 1..=64 {
            assert_eq!(send(&hub, 1, id), Dispatch::Sent);
        }
        assert_eq!(send(&hub, 1, 65), Dispatch::Busy);
    }

    #[test]
    fn silent_agent_does_not_hold_tasks() {
        let hub = hub();
        let _rx = join(&hub, 1);
        send(&hub, 1, 5);
        let start = Instant::now();
        assert!(hub.overdue(start + GRACE).is_empty());
        assert_eq!(hub.overdue(start + GRACE + GRACE).len(), 1);
        assert!(hub.overdue(start + GRACE * 9).is_empty(), "один раз");
        send(&hub, 1, 6);
        hub.cancel(6);
        assert!(hub.overdue(Instant::now() + GRACE / 2).is_empty());
        assert_eq!(hub.overdue(Instant::now() + GRACE).len(), 1);
    }
}
