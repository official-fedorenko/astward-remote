//! Запуск внешнего модуля: процесс, протокол stdin/stdout и окна (docs/plugins.md).

use super::{fail, installed::Installed, tree::Tree};
use crate::{log, net::Notifier};
use homectl_module_sdk::{
    line::{data_line, decode_data, read_line},
    API, MAX_LINE, MAX_RESULT,
};
use homectl_proto::{
    frame::MAX_CHUNK, Module, ModuleEvent, RunAs, Task, TaskError, TaskHandle, INITIAL_WINDOW,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::{HashMap, VecDeque},
    io::{self, BufRead, BufReader, Read, Write},
    process::{ChildStderr, ChildStdin, ChildStdout, Stdio},
    sync::{
        mpsc::{sync_channel, SyncSender},
        Arc, Condvar, Mutex, MutexGuard,
    },
    thread,
    time::Duration,
};

const MAX_WINDOW: u64 = 16 * 1024 * 1024;
const MAX_STDERR: usize = 64 * 1024;
/// Событий без данных в очереди к модулю; объём данных ограничен окном.
const MAX_EVENTS: usize = 256;

pub struct External {
    installed: Arc<Installed>,
    notifier: Arc<Notifier>,
}

impl External {
    pub fn new(installed: Arc<Installed>, notifier: Arc<Notifier>) -> Self {
        Self {
            installed,
            notifier,
        }
    }
}

enum Item {
    Data(Vec<u8>),
    /// Готовая строка без `\n`.
    Line(Vec<u8>),
}

#[derive(Default)]
struct State {
    /// Остаток окна по потокам; потока нет в таблице, пока он не начат.
    windows: HashMap<u8, u64>,
    input: VecDeque<Item>,
    events: usize,
    /// Модуль больше не читает stdin.
    input_dead: bool,
    /// Задача закончена: потоки выходят, дерево убито.
    closed: bool,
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
        ok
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

    /// Ждёт окно до общей очереди, поэтому чужие задачи не задерживает.
    fn send_data(&self, stream: u8, mut bytes: Vec<u8>) -> bool {
        while !bytes.is_empty() {
            let mut s = self.lock();
            let n = loop {
                if s.closed {
                    return false;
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

struct Handle(Arc<Shared>);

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
        if line.len() > MAX_LINE || s.events >= MAX_EVENTS {
            return Err(io::ErrorKind::QuotaExceeded.into());
        }
        s.events += 1;
        drop(s);
        self.0.push_line(line, false);
        Ok(())
    }

    /// Вне очереди: перед отменой не должно стоять 256 КиБ ввода.
    fn cancel(&mut self) {
        self.0.push_line(br#"{"t":"cancel"}"#.to_vec(), true);
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.0.close();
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
        if self.installed.manifest.action(&task.action).is_none() {
            let action = log::clean(&task.action, 64);
            return Err(fail("unknown_action", action));
        }
        let run_as = match task.run_as {
            RunAs::User => "user",
            RunAs::System if crate::sysinfo::privileged() => "system",
            RunAs::System => return Err(fail("no_privilege", "агент запущен без прав")),
        };
        let args: Value = serde_json::from_str(&task.args_json)
            .map_err(|_| fail("bad_args", "args не разобраны"))?;
        let start = serde_json::to_vec(&json!({
            "t": "start", "api": API, "id": task.id, "action": task.action, "args": args,
            "run_as": run_as, "timeout_ms": task.timeout.map(|t| t.as_millis() as u64),
        }))
        .map_err(|e| fail("internal", e.to_string()))?;
        if start.len() > MAX_LINE {
            return Err(fail("bad_args", "args больше 64 КиБ"));
        }
        let shared = Arc::new(Shared {
            id: task.id,
            out,
            notifier: self.notifier.clone(),
            state: Mutex::default(),
            changed: Condvar::new(),
        });
        // Сверка хеша и запуск процесса занимают десятки миллисекунд: не в потоке соединения.
        let (installed, worker) = (self.installed.clone(), shared.clone());
        spawn("module", move || {
            let result = execute(&installed, &worker, start);
            worker.close();
            let id = worker.id;
            worker.emit(ModuleEvent::Done { id, result });
        })
        .map_err(|e| fail("internal", e.to_string()))?;
        Ok(Box::new(Handle(shared)))
    }
}

/// `thread::spawn` паникует, если поток создать нельзя.
fn spawn(name: &str, f: impl FnOnce() + Send + 'static) -> io::Result<()> {
    let b = thread::Builder::new().name(name.into());
    b.stack_size(256 * 1024).spawn(f).map(drop)
}

type Outcome = Result<(i32, Option<String>), TaskError>;

/// Поток читателя stdout: живёт всю задачу.
fn execute(m: &Installed, shared: &Arc<Shared>, start: Vec<u8>) -> Outcome {
    let internal = |what: &str, e: io::Error| fail("internal", format!("{what}: {e}"));
    let (mut cmd, verified) = m.command().map_err(|e| internal("модуль", e))?;
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    Tree::prepare(&mut cmd);
    let mut child = cmd.spawn().map_err(|e| internal("запуск модуля", e))?;
    drop(verified);
    let tree = match Tree::attach(&child) {
        Ok(t) => Arc::new(t),
        Err(e) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(internal("задание Windows", e));
        }
    };
    let (stdin, stdout, stderr) = (child.stdin.take(), child.stdout.take(), child.stderr.take());
    {
        let mut s = shared.lock();
        if s.closed {
            tree.kill();
        } else {
            s.tree = Some(tree.clone());
        }
    }
    let (code_tx, code_rx) = sync_channel(1);
    let waiter = tree.clone();
    if let Err(e) = spawn("module-wait", move || {
        let _ = code_tx.send(waiter.wait(&mut child));
    }) {
        tree.kill();
        return Err(internal("поток", e));
    }
    let (Some(stdin), Some(stdout), Some(stderr)) = (stdin, stdout, stderr) else {
        return Err(fail("internal", "нет каналов модуля"));
    };
    let writer = shared.clone();
    let label = format!("{} #{}", m.manifest.name, shared.id);
    spawn("module-in", move || write_input(&writer, stdin, start))
        .and_then(|()| spawn("module-err", move || log_stderr(&label, stderr)))
        .map_err(|e| internal("поток", e))?;

    read_output(shared, stdout).unwrap_or_else(|reason| {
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
fn read_output(shared: &Shared, stdout: ChildStdout) -> Result<Outcome, String> {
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

fn write_input(shared: &Shared, mut stdin: ChildStdin, start: Vec<u8>) {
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
        };
        if bytes == 0 {
            let mut s = shared.lock();
            s.events = s.events.saturating_sub(1);
        }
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

fn log_stderr(label: &str, stderr: ChildStderr) {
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
