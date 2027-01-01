//! Запуск внешнего модуля: процесс, протокол stdin/stdout и окна (docs/plugins.md).

use super::{
    fail,
    installed::Installed,
    launch::launch,
    pipe::{Gate, Output},
    spawn,
    tree::Tree,
    user::User,
};
use crate::{
    embed::{Builtin, Run},
    log,
    net::Notifier,
};
use homectl_manifest::Manifest;
use homectl_module_sdk::{
    line::{data_line, decode_data, read_line},
    serve, Out, API, MAX_LINE, MAX_RESULT,
};
use homectl_proto::{
    frame::MAX_CHUNK, Module, ModuleEvent, RunAs, Task, TaskError, TaskHandle, INITIAL_WINDOW,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::{HashMap, VecDeque},
    io::{self, BufRead, BufReader, Read, Write},
    sync::{
        mpsc::{channel, sync_channel, RecvTimeoutError, SyncSender},
        Arc, Condvar, Mutex, MutexGuard,
    },
    time::{Duration, Instant},
};

const MAX_WINDOW: u64 = 16 * 1024 * 1024;
const MAX_STDERR: usize = 64 * 1024;
/// Событий в очереди к модулю, в байтах; объём данных ограничен окном.
const MAX_EVENTS: usize = 256 * 1024;
/// Модуль вышел, а его вывод держит открытым потомок: сколько ждать остаток.
const DRAIN: Duration = Duration::from_secs(1);
/// Связь оборвалась: столько модуль после `cancel` прибирает за собой, например отпускает
/// зажатые клавиши.
const GRACE: Duration = Duration::from_millis(500);

/// Задачи прошлых соединений, которые ещё прибирают за собой.
#[derive(Default)]
pub struct Ending(Mutex<usize>, Condvar);

impl Ending {
    fn count(&self) -> MutexGuard<'_, usize> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn end(&self) {
        *self.count() -= 1;
        self.1.notify_all();
    }

    /// Без этого выход агента убил бы их раньше срока, а на Linux оставил бы жить.
    pub fn wait(&self) {
        // Запас на перегруженный компьютер: остановка службы зависнуть не должна.
        let limit = GRACE * 6;
        let running = self.1.wait_timeout_while(self.count(), limit, |n| *n > 0);
        drop(running);
    }
}

pub struct External {
    installed: Arc<Installed>,
    notifier: Arc<Notifier>,
    run_user: Option<String>,
    ending: Arc<Ending>,
}

impl External {
    pub fn new(
        installed: Arc<Installed>,
        notifier: Arc<Notifier>,
        run_user: Option<String>,
        ending: Arc<Ending>,
    ) -> Self {
        Self {
            installed,
            notifier,
            run_user,
            ending,
        }
    }
}

enum Item {
    Data(Vec<u8>),
    /// Готовая строка без `\n`.
    Line(Vec<u8>),
    /// Тоже строка, но сервер может прислать таких сколько угодно.
    Event(Vec<u8>),
}

#[derive(Default)]
struct State {
    /// Остаток окна по потокам; потока нет в таблице, пока он не начат.
    windows: HashMap<u8, u64>,
    input: VecDeque<Item>,
    /// Байт в `Item::Event`.
    events: usize,
    /// Модуль больше не читает stdin.
    input_dead: bool,
    /// Задача закончена: потоки выходят, дерево убито.
    closed: bool,
    /// Соединения уже нет: вывод модуля выбрасывается, пока он прибирает за собой.
    abandoned: bool,
    cancelled: Option<Instant>,
    tree: Option<Arc<Tree>>,
}

struct Shared {
    id: u64,
    out: SyncSender<ModuleEvent>,
    notifier: Arc<Notifier>,
    state: Mutex<State>,
    changed: Condvar,
}

impl Shared {
    fn new(id: u64, out: SyncSender<ModuleEvent>, notifier: Arc<Notifier>) -> Arc<Self> {
        Arc::new(Self {
            id,
            out,
            notifier,
            state: Mutex::default(),
            changed: Condvar::new(),
        })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn wait<'a>(&self, g: MutexGuard<'a, State>) -> MutexGuard<'a, State> {
        self.changed.wait(g).unwrap_or_else(|e| e.into_inner())
    }

    /// `false`: соединения уже нет.
    fn emit(&self, ev: ModuleEvent) -> bool {
        let ok = self.out.send(ev).is_ok();
        self.notifier.wake();
        ok || self.lock().abandoned
    }

    fn close(&self) {
        let mut s = self.lock();
        s.closed = true;
        s.input.clear();
        if let Some(tree) = s.tree.take() {
            tree.kill();
        }
        self.changed.notify_all();
    }

    /// Закрывает в срок или раньше, если модуль закончил сам.
    fn close_at(&self, until: Instant) {
        let mut s = self.lock();
        while !s.closed {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            let r = self.changed.wait_timeout(s, left);
            s = r.unwrap_or_else(|e| e.into_inner()).0;
        }
        drop(s);
        self.close();
    }

    /// Ждёт окно до общей очереди, поэтому чужие задачи не задерживает.
    fn send_data(&self, stream: u8, mut bytes: Vec<u8>) -> bool {
        while !bytes.is_empty() {
            let mut s = self.lock();
            let n = loop {
                if s.closed {
                    return false;
                }
                if s.abandoned {
                    return true;
                }
                let window = s.windows.entry(stream).or_insert(INITIAL_WINDOW);
                if *window > 0 {
                    let n = (bytes.len() as u64).min(*window).min(MAX_CHUNK as u64);
                    *window -= n;
                    break n as usize;
                }
                s = self.wait(s);
            };
            drop(s);
            let rest = bytes.split_off(n);
            let id = self.id;
            if !self.emit(ModuleEvent::Data { id, stream, bytes }) {
                return false;
            }
            bytes = rest;
        }
        true
    }

    fn push_line(&self, line: Vec<u8>, first: bool) {
        let mut s = self.lock();
        if s.closed || s.input_dead {
            return;
        }
        if first {
            s.input.push_front(Item::Line(line));
        } else {
            s.input.push_back(Item::Line(line));
        }
        self.changed.notify_all();
    }
}

struct Handle(Arc<Shared>, Arc<Ending>);

impl TaskHandle for Handle {
    fn input(&mut self, data: &[u8]) -> io::Result<()> {
        let mut s = self.0.lock();
        if s.closed || s.input_dead {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        // Склейка: иначе однобайтовые кадры заняли бы в очереди в десятки раз больше окна.
        match s.input.back_mut() {
            Some(Item::Data(last)) if last.len() + data.len() <= MAX_CHUNK => {
                last.extend_from_slice(data)
            }
            _ => s.input.push_back(Item::Data(data.to_vec())),
        }
        self.0.changed.notify_all();
        Ok(())
    }

    fn close_input(&mut self) {
        self.0.push_line(br#"{"t":"eof"}"#.to_vec(), false);
    }

    fn credit(&mut self, stream: u8, bytes: u64) {
        let mut s = self.0.lock();
        let w = s.windows.entry(stream).or_insert(INITIAL_WINDOW);
        *w = w.saturating_add(bytes).min(MAX_WINDOW);
        self.0.changed.notify_all();
    }

    fn event(&mut self, name: &str, data: &str) -> io::Result<()> {
        let data: Value = serde_json::from_str(data)?;
        let line = serde_json::to_vec(&json!({"t": "event", "name": name, "data": data}))?;
        let mut s = self.0.lock();
        if line.len() > MAX_LINE || s.events + line.len() > MAX_EVENTS {
            return Err(io::ErrorKind::QuotaExceeded.into());
        }
        if !s.closed && !s.input_dead {
            s.events += line.len();
            s.input.push_back(Item::Event(line));
            self.0.changed.notify_all();
        }
        Ok(())
    }

    /// Вне очереди: перед отменой не должно стоять 256 КиБ ввода.
    fn cancel(&mut self) {
        self.0.lock().cancelled.get_or_insert_with(Instant::now);
        self.0.push_line(br#"{"t":"cancel"}"#.to_vec(), true);
    }
}

impl Drop for Handle {
    /// Соединение не ждёт: оно может сразу открываться заново.
    fn drop(&mut self) {
        let cancelled = {
            let mut s = self.0.lock();
            s.abandoned = true;
            self.0.changed.notify_all();
            s.cancelled
        };
        if cancelled.is_none() {
            self.cancel();
        }
        let until = cancelled.unwrap_or_else(Instant::now) + GRACE;
        let is_over = self.0.lock().closed || Instant::now() >= until;
        if is_over {
            return self.0.close();
        }
        *self.1.count() += 1;
        let (shared, ending) = (self.0.clone(), self.1.clone());
        let started = spawn("module-end", move || {
            shared.close_at(until);
            ending.end();
        });
        if started.is_err() {
            self.0.close();
            self.1.end();
        }
    }
}

impl Module for External {
    fn name(&self) -> &str {
        &self.installed.manifest.name
    }

    fn start(
        &self,
        task: Task,
        out: SyncSender<ModuleEvent>,
    ) -> Result<Box<dyn TaskHandle>, TaskError> {
        let start = first_line(&self.installed.manifest, &task)?;
        let shared = Shared::new(task.id, out, self.notifier.clone());
        // Свои повышенные права под видом `user` не выдаются: такая задача могла пройти
        // без подтверждения.
        let switch = matches!(task.run_as, RunAs::User) && crate::sysinfo::privileged();
        let run_user = self.run_user.clone();
        // Сверка хеша и запуск процесса занимают десятки миллисекунд: не в потоке соединения.
        let (installed, worker) = (self.installed.clone(), shared.clone());
        let busy = installed.busy.clone();
        spawn("module", move || {
            let _busy = busy;
            let result = find_user(switch, run_user.as_deref())
                .and_then(|user| execute(&installed, &worker, start, user));
            worker.close();
            let id = worker.id;
            worker.emit(ModuleEvent::Done { id, result });
        })
        .map_err(|e| fail("internal", e.to_string()))?;
        Ok(Box::new(Handle(shared, self.ending.clone())))
    }
}

/// Модуль внутри этой же программы: тот же протокол, но вместо процесса поток.
pub fn start_builtin(
    b: &Builtin,
    task: Task,
    out: SyncSender<ModuleEvent>,
    notifier: Arc<Notifier>,
    ending: Arc<Ending>,
) -> Result<Box<dyn TaskHandle>, TaskError> {
    let start = first_line(&b.manifest, &task)?;
    let shared = Shared::new(task.id, out, notifier);
    let (worker, run) = (shared.clone(), b.run.clone());
    spawn("module", move || {
        let result = converse(&worker, start, run);
        worker.close();
        let id = worker.id;
        worker.emit(ModuleEvent::Done { id, result });
    })
    .map_err(|e| fail("internal", e.to_string()))?;
    Ok(Box::new(Handle(shared, ending)))
}

fn converse(shared: &Arc<Shared>, start: Vec<u8>, run: Arc<Run>) -> Outcome {
    let talk = || -> io::Result<Outcome> {
        let (input, to_module) = io::pipe()?;
        let (from_module, output) = io::pipe()?;
        let writer = shared.clone();
        spawn("module-in", move || write_input(&writer, to_module, start))?;
        // Своему коду нужен обычный стек, а не 256 КиБ.
        let work = std::thread::Builder::new().name("module-run".into());
        work.spawn(move || {
            serve(BufReader::new(input), &Out::new(output), |t, i, o| {
                run(t, i, o)
            });
        })?;
        let result = read_output(shared, from_module);
        Ok(result.unwrap_or_else(|reason| Err(fail("module_crashed", reason))))
    };
    talk().unwrap_or_else(|e| Err(fail("internal", e.to_string())))
}

fn first_line(manifest: &Manifest, task: &Task) -> Result<Vec<u8>, TaskError> {
    if manifest.action(&task.action).is_none() {
        return Err(fail("unknown_action", log::clean(&task.action, 64)));
    }
    let run_as = match task.run_as {
        RunAs::User => "user",
        RunAs::System if crate::sysinfo::privileged() => "system",
        RunAs::System => return Err(fail("no_privilege", "агент запущен без прав")),
    };
    let args: Value =
        serde_json::from_str(&task.args_json).map_err(|_| fail("bad_args", "args не разобраны"))?;
    let start = serde_json::to_vec(&json!({
        "t": "start", "api": API, "id": task.id, "action": task.action, "args": args,
        "run_as": run_as, "timeout_ms": task.timeout.map(|t| t.as_millis() as u64),
    }))
    .map_err(|e| fail("internal", e.to_string()))?;
    if start.len() > MAX_LINE {
        return Err(fail("bad_args", "args больше 64 КиБ"));
    }
    Ok(start)
}

type Outcome = Result<(i32, Option<String>), TaskError>;

fn find_user(switch: bool, name: Option<&str>) -> Result<Option<User>, TaskError> {
    if !switch {
        return Ok(None);
    }
    match User::find(name) {
        Ok(Some(u)) => Ok(Some(u)),
        Ok(None) => Err(fail("no_user_session", "нет пользователя для run_as=user")),
        Err(e) => Err(fail("no_user_session", e.to_string())),
    }
}

/// Поток читателя stdout: живёт всю задачу.
fn execute(m: &Installed, shared: &Arc<Shared>, start: Vec<u8>, user: Option<User>) -> Outcome {
    let internal = |what: &str, e: io::Error| fail("internal", format!("{what}: {e}"));
    let gate = Arc::new(Gate::new().map_err(|e| internal("канал", e))?);
    let mut s = launch(m, user.as_ref()).map_err(|e| internal("запуск модуля", e))?;
    let tree = Arc::new(s.tree);
    {
        let mut state = shared.lock();
        if state.closed {
            tree.kill();
        } else {
            state.tree = Some(tree.clone());
        }
    }
    let (code_tx, code_rx) = sync_channel(1);
    // Отправителя держат читатели: их конец виден как обрыв.
    let (reading, readers) = channel::<()>();
    let (stdout, stderr) = (Output::new(s.stdout, &gate), Output::new(s.stderr, &gate));
    let waiter = tree.clone();
    if let Err(e) = spawn("module-wait", move || {
        let _ = code_tx.send(waiter.wait(&mut s.child));
        if readers.recv_timeout(DRAIN) == Err(RecvTimeoutError::Timeout) {
            gate.close();
        }
    }) {
        tree.kill();
        return Err(internal("поток", e));
    }
    let (writer, stdin) = (shared.clone(), s.stdin);
    let label = format!("{} #{}", m.manifest.name, shared.id);
    let logging = reading.clone();
    spawn("module-in", move || write_input(&writer, stdin, start))
        .and_then(|()| {
            spawn("module-err", move || {
                log_stderr(&label, stderr);
                drop(logging);
            })
        })
        .map_err(|e| internal("поток", e))?;

    let result = read_output(shared, stdout);
    drop(reading);
    result.unwrap_or_else(|reason| {
        let code = code_rx.recv_timeout(Duration::from_millis(500)).ok();
        let code = code
            .flatten()
            .map_or(String::new(), |c| format!(" (код {c})"));
        Err(fail("module_crashed", format!("{reason}{code}")))
    })
}

#[derive(Deserialize)]
#[serde(tag = "t", rename_all = "lowercase")]
enum Line {
    Data {
        stream: u8,
        b64: String,
    },
    Eof {
        stream: u8,
    },
    Event {
        name: String,
        #[serde(default)]
        data: Value,
    },
    Session {
        id: i32,
    },
    Done {
        #[serde(default)]
        exit_code: i32,
        #[serde(default)]
        result: Value,
    },
    Fail {
        code: String,
        #[serde(default)]
        message: String,
    },
}

/// `Err`: модуль нарушил протокол или вышел без `done`/`fail`.
fn read_output(shared: &Shared, stdout: impl Read) -> Result<Outcome, String> {
    let mut r = BufReader::with_capacity(MAX_LINE, stdout);
    let mut buf = Vec::new();
    let id = shared.id;
    loop {
        match read_line(&mut r, &mut buf) {
            Ok(true) => {}
            Ok(false) => return Err("модуль вышел без done".into()),
            Err(e) => return Err(e.to_string()),
        }
        let line: Line = serde_json::from_slice(&buf).map_err(|e| format!("не разобрано: {e}"))?;
        let alive = match line {
            Line::Data { stream: 0, .. } | Line::Eof { stream: 0 } => {
                return Err("модуль пишет в поток 0".into())
            }
            Line::Data { stream, b64 } => {
                shared.send_data(stream, decode_data(&b64).map_err(|e| e.to_string())?)
            }
            Line::Eof { stream } => shared.emit(ModuleEvent::Eof { id, stream }),
            Line::Event { name, data } => shared.emit(ModuleEvent::Event {
                id,
                name,
                data_json: data.to_string(),
            }),
            Line::Session { id } => {
                let tree = shared.lock().tree.clone();
                tree.iter().for_each(|t| t.add_session(id));
                tree.is_some()
            }
            Line::Done { exit_code, result } => {
                let json = (!result.is_null()).then(|| result.to_string());
                if json.as_ref().is_some_and(|j| j.len() > MAX_RESULT) {
                    return Ok(Err(fail("internal", "result больше 32 КиБ")));
                }
                return Ok(Ok((exit_code, json)));
            }
            Line::Fail { code, message } => {
                return Ok(Err(fail(&log::clean(&code, 64), clip(&message, 4096))))
            }
        };
        if !alive {
            return Err("задача закрыта".into());
        }
    }
}

fn clip(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

fn write_input(shared: &Shared, mut stdin: impl Write, start: Vec<u8>) {
    let id = shared.id;
    // Мимо очереди: отмена могла прийти раньше, чем процесс запустился.
    let mut first = Some(Item::Line(start));
    loop {
        let item = if let Some(i) = first.take() {
            i
        } else {
            let mut s = shared.lock();
            loop {
                if s.closed {
                    return;
                }
                match s.input.pop_front() {
                    Some(i) => break i,
                    None => s = shared.wait(s),
                }
            }
        };
        let (mut line, mut bytes) = match item {
            Item::Data(d) => (data_line(None, &d), d.len() as u64),
            Item::Line(mut l) => {
                l.push(b'\n');
                (l, 0)
            }
            Item::Event(mut l) => {
                shared.lock().events -= l.len();
                l.push(b'\n');
                (l, 0)
            }
        };
        let ok = stdin.write_all(&line).is_ok();
        line.clear();
        if !ok {
            // Окно возвращается и за то, что модуль так и не прочитал.
            let mut s = shared.lock();
            s.input_dead = true;
            for i in s.input.drain(..) {
                if let Item::Data(d) = i {
                    bytes += d.len() as u64;
                }
            }
        }
        if bytes > 0 && !shared.emit(ModuleEvent::InputConsumed { id, bytes }) {
            return;
        }
        if !ok {
            return;
        }
    }
}

fn log_stderr(label: &str, stderr: Output) {
    let mut r = BufReader::new(stderr);
    let mut left = MAX_STDERR;
    let mut buf = Vec::new();
    loop {
        buf.clear();
        // Лишнее дочитывается: иначе модуль встал бы на записи в stderr.
        match r.by_ref().take(4096).read_until(b'\n', &mut buf) {
            Ok(0) | Err(_) => return,
            Ok(n) => {
                if left > 0 {
                    let text = log::clean(String::from_utf8_lossy(&buf).trim_end(), 4096);
                    log!("[{label}] {text}");
                    if n >= left {
                        log!("[{label}] дальше stderr не пишется");
                    }
                }
                left = left.saturating_sub(n);
            }
        }
    }
}
