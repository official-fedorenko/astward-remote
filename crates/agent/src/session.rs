//! Работа по установленному соединению: задачи, окна, heartbeat.

use crate::{
    invalid,
    link::{Link, Message},
    log,
    modules::{After, Registry},
    runner::{Nudge, Stopper},
    transfer::{Ask, Part, Transfers},
    update::{rules, Report, Updater},
};
use homectl_proto::{
    frame::{AGENT_ID_BASE, STREAM_RESULT, STREAM_STDIN},
    msg::{
        Credit, Done, Eof, ErrorBody, Event, Id, ModuleManifest, Modules, RunAsWire, Seq, Status,
        TaskMsg, UpdateGet,
    },
    Control, ModuleEvent, RunAs, Task, TaskError, TaskHandle, DEAD_AFTER_S, HEARTBEAT_MAX_S,
    HEARTBEAT_MIN_S, INITIAL_WINDOW,
};
use serde_json::Value;
use std::{
    collections::HashMap,
    io,
    sync::{
        mpsc::{sync_channel, Receiver, Sender, SyncSender},
        Arc,
    },
    time::{Duration, Instant},
};

const MAX_TASKS: usize = 64;
/// Событие не больше 64 КиБ, значит в очереди не больше 1 МиБ.
const QUEUE: usize = 16;
/// Вход кредитуется кусками: `credit` на каждое нажатие клавиши не нужен.
const CREDIT_STEP: u64 = INITIAL_WINDOW / 4;
/// `data` события модуля.
const MAX_EVENT: usize = 32 * 1024;
/// Запас, чтобы `done` дошёл до сервера раньше разрыва.
const FAREWELL: Duration = Duration::from_millis(500);
const KILL_AFTER: Duration = Duration::from_secs(2);
const MAX_TIMEOUT: Duration = Duration::from_secs(7 * 24 * 3600);

/// Окно на приём: сколько получено и ещё не возвращено серверу через `credit`.
#[derive(Default)]
struct Inflow {
    unacked: u64,
    /// Из них уже обработано.
    consumed: u64,
}

impl Inflow {
    fn received(&mut self, n: usize) -> io::Result<()> {
        self.unacked += n as u64;
        if self.unacked > INITIAL_WINDOW {
            return Err(invalid("сервер превысил окно"));
        }
        Ok(())
    }

    /// Сколько пора вернуть.
    fn consumed(&mut self, n: u64) -> Option<u64> {
        self.consumed += n;
        if self.consumed < CREDIT_STEP {
            return None;
        }
        let bytes = std::mem::take(&mut self.consumed);
        self.unacked = self.unacked.saturating_sub(bytes);
        Some(bytes)
    }
}

/// Файл, который агент скачивает с сервера.
struct Incoming {
    to: Sender<Part>,
    flow: Inflow,
}

struct Active {
    /// Сброс убивает дерево процессов.
    handle: Box<dyn TaskHandle>,
    deadline: Option<Instant>,
    /// Есть только у интерактивной задачи (`timeout_ms: null`).
    idle_since: Option<Instant>,
    stopping: Option<(Status, Instant)>,
    flow: Inflow,
    input_closed: bool,
}

impl Active {
    fn next_deadline(&self, idle_limit: Duration) -> Option<Instant> {
        match self.stopping {
            Some((_, at)) => Some(at),
            None => self.deadline.or(self.idle_since.map(|t| t + idle_limit)),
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

pub struct Work<'a> {
    pub registry: &'a Registry,
    pub transfers: &'a Transfers,
    /// Нет у запущенного вручную и у испытуемого.
    pub updater: Option<&'a Arc<Updater>>,
    pub idle_limit: Duration,
    pub on_link: Option<fn(&str)>,
    pub nudge: &'a Nudge,
    pub probe_limit: Duration,
    /// `false`: протокол не подошёл, сервер ждёт только обновления.
    pub full: bool,
}

struct Run<'a> {
    link: Link,
    /// Номер последнего своего ping.
    seq: u64,
    /// Отправленные итоги обновления и ping, ответ на который их подтвердит.
    reported: Vec<Report>,
    confirm: Option<u64>,
    /// Проверка после смены сети: ping отправлен, до этого срока сервер должен подать голос.
    probe: Option<Instant>,
    work: Work<'a>,
    tasks: HashMap<u64, Active>,
    incoming: HashMap<u64, Incoming>,
    tx: SyncSender<ModuleEvent>,
}

/// Работает до обрыва связи или `stop`. На выходе все задачи остановлены.
pub fn run(link: Link, work: Work<'_>, stop: &Stopper) -> io::Result<()> {
    let (tx, rx) = sync_channel(QUEUE);
    let mut run = Run {
        link,
        seq: 0,
        reported: Vec::new(),
        confirm: None,
        probe: None,
        work,
        tasks: HashMap::new(),
        incoming: HashMap::new(),
        tx,
    };
    let result = run.main_loop(&rx, stop);
    // Раньше закрытия соединения: модулю пора прибирать за собой.
    run.tasks.clear();
    run.link.close();
    result
}

impl Run<'_> {
    fn main_loop(&mut self, rx: &Receiver<ModuleEvent>, stop: &Stopper) -> io::Result<()> {
        let mut last_rx = Instant::now();
        let on_link = self.work.on_link;
        let heartbeat = || match on_link {
            Some(_) => rules().ping,
            None => heartbeat(),
        };
        let mut ping_at = Instant::now() + heartbeat();
        let mut leave_at = None;
        let mut is_nudged = false;
        let mut quiet_since = Instant::now();
        while !stop.is_set() {
            let mut busy = false;
            // По одному событию между чтениями сокета: отмена не ждёт конца вывода.
            // Просьбы раньше события: `modules` должно уйти до `done` установки.
            let ev = rx.try_recv();
            for ask in self.work.transfers.take() {
                self.ask(ask)?;
            }
            if let Ok(ev) = ev {
                self.module_event(ev)?;
                busy = true;
            }
            self.timers()?;
            let now = Instant::now();
            leave_at = match self.work.registry.after() {
                None => None,
                Some(After::Leave) if !self.tasks.is_empty() && !self.is_overdue() => None,
                Some(_) => leave_at.or(Some(now + FAREWELL)),
            };
            if self.work.full || self.work.updater.is_some_and(|u| u.is_busy()) {
                quiet_since = now;
            } else if now >= quiet_since + rules().linger {
                return Ok(());
            }
            // Срок уже начатой проверки не сдвигается: иначе скачущая сеть продлевала бы его.
            is_nudged |= self.work.nudge.take() && self.probe.is_none();
            if now >= ping_at || self.confirm.is_some_and(|c| c > self.seq) {
                self.seq += 1;
                self.link.control(&Control::Ping(Seq { seq: self.seq }))?;
                ping_at = now + heartbeat();
            }
            let dead_at = last_rx + Duration::from_secs(DEAD_AFTER_S);
            if now >= dead_at {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "сервер молчит 70 с",
                ));
            }
            if leave_at.is_some_and(|t| now >= t) {
                return Ok(());
            }
            let mut wake_at = ping_at.min(dead_at).min(leave_at.unwrap_or(dead_at));
            if let Some(t) = self.probe {
                wake_at = wake_at.min(t);
            }
            for t in self.tasks.values() {
                wake_at = t
                    .next_deadline(self.work.idle_limit)
                    .map_or(wake_at, |d| wake_at.min(d));
            }
            let mut wait = wake_at.saturating_duration_since(now);
            if busy || is_nudged {
                wait = Duration::ZERO;
            } else if !self.tasks.is_empty() {
                // Страховка на случай потерянного сигнала Notifier.
                wait = wait.min(Duration::from_millis(250));
            }
            if !self.work.full {
                wait = wait.min(Duration::from_millis(500));
            }
            if let Some(plain) = self.link.recv(wait)? {
                last_rx = Instant::now();
                // Любой кадр: ответ на ping может стоять в очереди за данными медленной связи.
                self.probe = None;
                match self.link.parse(&plain)? {
                    Some(Message::Control(c)) => self.control(c)?,
                    Some(Message::Data { id, stream, bytes }) => self.input(id, stream, bytes)?,
                    None => {}
                }
            } else if self.probe.is_some_and(|t| Instant::now() >= t) {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "после смены сети сервер не ответил",
                ));
            } else if is_nudged {
                // Только теперь: кадры, пришедшие до смены сети, прочитаны и за ответ не сойдут.
                is_nudged = false;
                self.seq += 1;
                self.link.control(&Control::Ping(Seq { seq: self.seq }))?;
                let now = Instant::now();
                ping_at = now + heartbeat();
                self.probe = Some(now + self.work.probe_limit);
            }
        }
        Ok(())
    }

    /// Обновление ждало достаточно, задачи обрываются.
    fn is_overdue(&self) -> bool {
        let waits = self.work.registry.leaving_for();
        waits.is_some_and(|w| w >= rules().force)
    }

    fn timers(&mut self) -> io::Result<()> {
        let now = Instant::now();
        let mut kill = Vec::new();
        for (&id, t) in &mut self.tasks {
            if t.next_deadline(self.work.idle_limit)
                .is_some_and(|d| now >= d)
            {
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
        let for_update = matches!(
            msg,
            Control::Ping(_)
                | Control::Pong(_)
                | Control::Error(_)
                | Control::UpdateOffer(_)
                | Control::UpdateEnd(_)
        );
        if !self.work.full && !for_update {
            log!("до обновления выполняется только оно, сообщение пропущено");
            return Ok(());
        }
        match msg {
            Control::Task(t) => return self.start(t),
            Control::Cancel(Id { id }) => {
                if let Some(t) = self.tasks.get_mut(&id) {
                    t.stop(Status::Cancelled);
                }
            }
            Control::Eof(Eof { id, stream }) => {
                if let Some(t) = self.tasks.get_mut(&id).filter(|_| stream == STREAM_STDIN) {
                    if !std::mem::replace(&mut t.input_closed, true) {
                        t.handle.close_input();
                    }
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
            Control::Pong(Seq { seq }) => {
                if self.confirm.is_some_and(|c| seq >= c) {
                    self.confirm = None;
                    if let Some(u) = self.work.updater {
                        u.delivered(&std::mem::take(&mut self.reported));
                    }
                }
                if let Some(f) = self.work.on_link {
                    f("pong");
                }
            }
            Control::ModuleDescribe(m) => {
                let Some((manifest, signature)) = self.work.registry.manifest(&m.name) else {
                    return self.link.error("unknown_module", &m.name);
                };
                let msg = Control::ModuleManifest(ModuleManifest {
                    name: m.name,
                    manifest,
                    signature,
                });
                return self.link.control(&msg);
            }
            Control::UpdateEnd(Id { id }) => {
                if let Some(t) = self.incoming.remove(&id) {
                    let _ = t.to.send(Part::End);
                }
            }
            Control::UpdateOffer(offer) => match self.work.updater {
                Some(u) => u.offer(offer),
                None => return self.link.error("update_refused", "not_available"),
            },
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
        let waits = self.work.registry.leaving_for();
        let started = if t.module != "core" && waits.is_some_and(|w| w >= rules().drain) {
            Err(TaskError {
                code: "update_pending".into(),
                message: "агент ждёт конца задач, чтобы обновиться; повторите позже".into(),
            })
        } else if self.tasks.len() >= MAX_TASKS {
            Err(TaskError {
                code: "internal".into(),
                message: format!("уже идёт {MAX_TASKS} задач"),
            })
        } else {
            self.work.registry.start(&t.module, task, self.tx.clone())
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
                flow: Inflow::default(),
                input_closed: false,
            },
        );
        self.link.control(&Control::Accepted(Id { id: t.id }))
    }

    fn input(&mut self, id: u64, stream: u8, bytes: &[u8]) -> io::Result<()> {
        if id >= AGENT_ID_BASE && stream == STREAM_RESULT {
            // Передача могла уже закончиться отказом.
            let Some(t) = self.incoming.get_mut(&id) else {
                return Ok(());
            };
            t.flow.received(bytes.len())?;
            if t.to.send(Part::Data(bytes.to_vec())).is_err() {
                // Рабочий поток бросил передачу; окно не возвращается, и она замрёт.
                self.incoming.remove(&id);
            }
            return Ok(());
        }
        if stream != STREAM_STDIN {
            return Err(invalid("сервер прислал данные не в тот поток"));
        }
        // Задача могла уже закончиться.
        let Some(t) = self.tasks.get_mut(&id) else {
            return Ok(());
        };
        t.touch();
        let n = bytes.len() as u64;
        t.flow.received(bytes.len())?;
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
        match t.flow.consumed(bytes) {
            Some(bytes) => self.credit(id, STREAM_STDIN, bytes),
            None => Ok(()),
        }
    }

    fn credit(&mut self, id: u64, stream: u8, bytes: u64) -> io::Result<()> {
        self.link
            .control(&Control::Credit(Credit { id, stream, bytes }))
    }

    fn ask(&mut self, ask: Ask) -> io::Result<()> {
        match ask {
            Ask::Get { id, sha256, to } => {
                let flow = Inflow::default();
                self.incoming.insert(id, Incoming { to, flow });
                self.link
                    .control(&Control::UpdateGet(UpdateGet { id, sha256 }))
            }
            Ask::Consumed { id, bytes } => {
                let due = self.incoming.get_mut(&id);
                match due.and_then(|t| t.flow.consumed(bytes)) {
                    Some(bytes) => self.credit(id, STREAM_RESULT, bytes),
                    None => Ok(()),
                }
            }
            Ask::Reports => {
                let list = self.work.updater.map_or(Vec::new(), |u| u.unsent());
                for r in &list {
                    self.link.error(&r.code, &r.reference)?;
                }
                if !list.is_empty() {
                    self.reported.extend(list);
                    // Ответ на ping после них покажет, что они дошли.
                    self.confirm = Some(self.seq + 1);
                }
                Ok(())
            }
            // Старый сервер ждёт только обновления.
            Ask::Modules if !self.work.full => Ok(()),
            Ask::Modules => {
                let modules = self.work.registry.infos();
                self.link.control(&Control::Modules(Modules { modules }))
            }
        }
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
                if data_json.len() > MAX_EVENT {
                    log!("задача {id}: событие модуля больше 32 КиБ отброшено");
                    return Ok(());
                }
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
