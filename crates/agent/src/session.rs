//! Работа по установленному соединению: задачи, окна, heartbeat.

use crate::{
    invalid,
    link::{Link, Message},
    log,
    modules::Registry,
};
use homectl_proto::{
    frame::{AGENT_ID_BASE, STREAM_STDIN},
    msg::{
        Credit, Done, Eof, ErrorBody, Event, Id, ModuleManifest, RunAsWire, Seq, Status, TaskMsg,
    },
    Control, ModuleEvent, RunAs, Task, TaskError, TaskHandle, DEAD_AFTER_S, HEARTBEAT_MAX_S,
    HEARTBEAT_MIN_S, INITIAL_WINDOW,
};
use serde_json::Value;
use std::{
    collections::HashMap,
    io,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{sync_channel, Receiver, SyncSender},
    },
    time::{Duration, Instant},
};

const MAX_TASKS: usize = 64;
/// Событие не больше 64 КиБ, значит в очереди не больше 1 МиБ.
const QUEUE: usize = 16;
/// Вход кредитуется кусками: `credit` на каждое нажатие клавиши не нужен.
const CREDIT_STEP: u64 = INITIAL_WINDOW / 4;
const KILL_AFTER: Duration = Duration::from_secs(2);
const IDLE_LIMIT: Duration = Duration::from_secs(30 * 60);
const MAX_TIMEOUT: Duration = Duration::from_secs(7 * 24 * 3600);

struct Active {
    /// Сброс убивает дерево процессов.
    handle: Box<dyn TaskHandle>,
    deadline: Option<Instant>,
    /// Есть только у интерактивной задачи (`timeout_ms: null`).
    idle_since: Option<Instant>,
    stopping: Option<(Status, Instant)>,
    /// Получено и ещё не возвращено серверу через `credit`.
    unacked: u64,
    /// Из них уже записано модулю.
    consumed: u64,
    input_closed: bool,
}

impl Active {
    fn next_deadline(&self) -> Option<Instant> {
        match self.stopping {
            Some((_, at)) => Some(at),
            None => self.deadline.or(self.idle_since.map(|t| t + IDLE_LIMIT)),
        }
    }

    fn stop(&mut self, status: Status) {
        if self.stopping.is_none() {
            self.stopping = Some((status, Instant::now() + KILL_AFTER));
            self.handle.cancel();
        }
    }

    fn touch(&mut self) {
        if let Some(t) = &mut self.idle_since {
            *t = Instant::now();
        }
    }
}

struct Run<'a> {
    link: Link,
    registry: &'a Registry,
    tasks: HashMap<u64, Active>,
    tx: SyncSender<ModuleEvent>,
}

/// Работает до обрыва связи или `stop`. На выходе все задачи остановлены.
pub fn run(link: Link, registry: &Registry, stop: &AtomicBool) -> io::Result<()> {
    let (tx, rx) = sync_channel(QUEUE);
    let mut run = Run {
        link,
        registry,
        tasks: HashMap::new(),
        tx,
    };
    let result = run.main_loop(&rx, stop);
    run.link.close();
    result
}

impl Run<'_> {
    fn main_loop(&mut self, rx: &Receiver<ModuleEvent>, stop: &AtomicBool) -> io::Result<()> {
        let mut last_rx = Instant::now();
        let mut ping_at = Instant::now() + heartbeat();
        let mut seq = 0;
        while !stop.load(Ordering::Relaxed) {
            let mut busy = false;
            // По одному событию между чтениями сокета: отмена не ждёт конца вывода.
            if let Ok(ev) = rx.try_recv() {
                self.module_event(ev)?;
                busy = true;
            }
            self.timers()?;
            let now = Instant::now();
            if now >= ping_at {
                seq += 1;
                self.link.control(&Control::Ping(Seq { seq }))?;
                ping_at = now + heartbeat();
            }
            let dead_at = last_rx + Duration::from_secs(DEAD_AFTER_S);
            if now >= dead_at {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "сервер молчит 70 с",
                ));
            }
            let mut wake_at = ping_at.min(dead_at);
            for t in self.tasks.values() {
                wake_at = t.next_deadline().map_or(wake_at, |d| wake_at.min(d));
            }
            let mut wait = wake_at.saturating_duration_since(now);
            if busy {
                wait = Duration::ZERO;
            } else if !self.tasks.is_empty() {
                // Страховка на случай потерянного сигнала Notifier.
                wait = wait.min(Duration::from_millis(250));
            }
            if let Some(plain) = self.link.recv(wait)? {
                last_rx = Instant::now();
                match self.link.parse(&plain)? {
                    Some(Message::Control(c)) => self.control(c)?,
                    Some(Message::Data { id, stream, bytes }) => self.input(id, stream, bytes)?,
                    None => {}
                }
            }
        }
        Ok(())
    }

    fn timers(&mut self) -> io::Result<()> {
        let now = Instant::now();
        let mut kill = Vec::new();
        for (&id, t) in &mut self.tasks {
            if t.next_deadline().is_some_and(|d| now >= d) {
                match t.stopping {
                    Some((status, _)) => kill.push((id, status)),
                    None => t.stop(Status::Timeout),
                }
            }
        }
        for (id, status) in kill {
            // Невышедший вывод выбрасывается: сервер мог перестать давать окно.
            self.tasks.remove(&id);
            self.done(id, status, None, Value::Null, None)?;
        }
        Ok(())
    }

    fn control(&mut self, msg: Control) -> io::Result<()> {
        match msg {
            Control::Task(t) => return self.start(t),
            Control::Cancel(Id { id }) => {
                if let Some(t) = self.tasks.get_mut(&id) {
                    t.stop(Status::Cancelled);
                }
            }
            Control::Eof(Eof { id, stream }) => {
                if let Some(t) = self.tasks.get_mut(&id).filter(|_| stream == STREAM_STDIN) {
                    t.input_closed = true;
                    t.handle.close_input();
                }
            }
            Control::Event(e) => {
                if let Some(t) = self.tasks.get_mut(&e.id) {
                    t.touch();
                    if let Err(err) = t.handle.event(&e.name, &e.data.to_string()) {
                        log!("задача {}: событие отброшено: {err}", e.id);
                    }
                }
            }
            Control::Credit(c) => {
                if let Some(t) = self.tasks.get_mut(&c.id) {
                    t.handle.credit(c.stream, c.bytes);
                }
            }
            Control::Ping(s) => return self.link.control(&Control::Pong(s)),
            Control::Pong(_) => {}
            Control::ModuleDescribe(m) => {
                let Some((manifest, signature)) = self.registry.manifest(&m.name) else {
                    return self.link.error("unknown_module", &m.name);
                };
                let msg = Control::ModuleManifest(ModuleManifest {
                    name: m.name,
                    manifest,
                    signature,
                });
                return self.link.control(&msg);
            }
            // Обновление агента и доставка модулей: этап 4.
            Control::UpdateOffer(_) => return self.link.error("unsupported", "update_offer"),
            Control::Error(e) => {
                let (code, r) = (log::clean(&e.code, 64), log::clean(&e.reference, 64));
                log!("сервер сообщил об ошибке: {code} {r}");
            }
            _ => log!("неожиданное сообщение сервера пропущено"),
        }
        Ok(())
    }

    fn start(&mut self, t: TaskMsg) -> io::Result<()> {
        if t.id == 0 || t.id >= AGENT_ID_BASE {
            return Err(invalid("неверный id задачи"));
        }
        if self.tasks.contains_key(&t.id) {
            return Err(invalid("повторный id задачи"));
        }
        let timeout = t.timeout_ms.map(Duration::from_millis);
        let task = Task {
            id: t.id,
            action: t.action,
            args_json: t.args.to_string(),
            timeout,
            run_as: match t.run_as {
                RunAsWire::User => RunAs::User,
                RunAsWire::System => RunAs::System,
            },
        };
        let started = if self.tasks.len() >= MAX_TASKS {
            Err(TaskError {
                code: "internal".into(),
                message: format!("уже идёт {MAX_TASKS} задач"),
            })
        } else {
            self.registry.start(&t.module, task, self.tx.clone())
        };
        let handle = match started {
            Ok(h) => h,
            Err(e) => return self.done(t.id, Status::Error, None, Value::Null, Some(e)),
        };
        let now = Instant::now();
        self.tasks.insert(
            t.id,
            Active {
                handle,
                deadline: timeout.map(|d| now + d.min(MAX_TIMEOUT)),
                idle_since: timeout.is_none().then_some(now),
                stopping: None,
                unacked: 0,
                consumed: 0,
                input_closed: false,
            },
        );
        self.link.control(&Control::Accepted(Id { id: t.id }))
    }

    fn input(&mut self, id: u64, stream: u8, bytes: &[u8]) -> io::Result<()> {
        if stream != STREAM_STDIN {
            return Err(invalid("сервер прислал данные не в тот поток"));
        }
        // Задача могла уже закончиться.
        let Some(t) = self.tasks.get_mut(&id) else {
            return Ok(());
        };
        t.touch();
        let n = bytes.len() as u64;
        t.unacked += n;
        if t.unacked > INITIAL_WINDOW {
            return Err(invalid("сервер превысил окно"));
        }
        if t.input_closed || t.handle.input(bytes).is_err() {
            // Модуль вход больше не читает; окно всё равно надо вернуть.
            return self.consumed(id, n);
        }
        Ok(())
    }

    fn consumed(&mut self, id: u64, bytes: u64) -> io::Result<()> {
        let Some(t) = self.tasks.get_mut(&id) else {
            return Ok(());
        };
        t.consumed += bytes;
        if t.consumed < CREDIT_STEP {
            return Ok(());
        }
        let bytes = std::mem::take(&mut t.consumed);
        t.unacked = t.unacked.saturating_sub(bytes);
        self.link.control(&Control::Credit(Credit {
            id,
            stream: STREAM_STDIN,
            bytes,
        }))
    }

    fn module_event(&mut self, ev: ModuleEvent) -> io::Result<()> {
        let id = match &ev {
            ModuleEvent::Data { id, .. }
            | ModuleEvent::Eof { id, .. }
            | ModuleEvent::InputConsumed { id, .. }
            | ModuleEvent::Event { id, .. }
            | ModuleEvent::Done { id, .. } => *id,
        };
        // Задача уже закрыта, а её вывод ещё был в очереди.
        let Some(t) = self.tasks.get_mut(&id) else {
            return Ok(());
        };
        match ev {
            ModuleEvent::Data { stream, bytes, .. } => {
                t.touch();
                self.link.data(id, stream, &bytes)
            }
            ModuleEvent::Eof { stream, .. } => self.link.control(&Control::Eof(Eof { id, stream })),
            ModuleEvent::InputConsumed { bytes, .. } => self.consumed(id, bytes),
            ModuleEvent::Event {
                name, data_json, ..
            } => {
                t.touch();
                let data = serde_json::from_str(&data_json).unwrap_or(Value::Null);
                match self.link.control(&Control::Event(Event { id, name, data })) {
                    Err(e) if e.kind() == io::ErrorKind::InvalidInput => {
                        log!("задача {id}: событие не поместилось в кадр");
                        Ok(())
                    }
                    r => r,
                }
            }
            ModuleEvent::Done { result, .. } => {
                let stopping = t.stopping.map(|(status, _)| status);
                self.tasks.remove(&id);
                match result {
                    Ok((code, json)) => {
                        let value = json.and_then(|j| serde_json::from_str(&j).ok());
                        let status = stopping.unwrap_or(Status::Ok);
                        self.done(id, status, Some(code), value.unwrap_or_default(), None)
                    }
                    // После отмены модуль вправе упасть: причина уже известна.
                    Err(e) => {
                        let error = stopping.is_none().then_some(e);
                        let status = stopping.unwrap_or(Status::Error);
                        self.done(id, status, None, Value::Null, error)
                    }
                }
            }
        }
    }

    fn done(
        &mut self,
        id: u64,
        status: Status,
        exit_code: Option<i32>,
        result: Value,
        error: Option<TaskError>,
    ) -> io::Result<()> {
        let error = error.map(|e| ErrorBody {
            code: e.code,
            message: e.message,
        });
        let msg = Control::Done(Done {
            id,
            status,
            exit_code,
            result,
            error,
        });
        match self.link.control(&msg) {
            Err(e) if e.kind() == io::ErrorKind::InvalidInput => {
                self.link.control(&Control::Done(Done {
                    id,
                    status: Status::Error,
                    exit_code,
                    result: Value::Null,
                    error: Some(ErrorBody {
                        code: "internal".into(),
                        message: "результат не поместился в кадр".into(),
                    }),
                }))
            }
            r => r,
        }
    }
}

fn heartbeat() -> Duration {
    Duration::from_secs(HEARTBEAT_MIN_S)
        + random_up_to(Duration::from_secs(HEARTBEAT_MAX_S - HEARTBEAT_MIN_S))
}

/// Равномерно от 0 до `max`.
pub fn random_up_to(max: Duration) -> Duration {
    let mut b = [0; 4];
    // Без случайности остаётся полная пауза: это безопасная сторона.
    if getrandom::fill(&mut b).is_err() {
        return max;
    }
    max.mul_f64(f64::from(u32::from_le_bytes(b)) / f64::from(u32::MAX))
}
