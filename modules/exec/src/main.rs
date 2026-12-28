//! Модуль `exec`: команды оболочки (docs/protocol.md, раздел 7).

mod args;
mod platform;
#[cfg_attr(windows, path = "pty_windows.rs")]
#[cfg_attr(unix, path = "pty_unix.rs")]
mod pty;
mod shell;
mod text;

use args::Args;
use homectl_module_sdk::{json, run, Done, Fail, Input, Inputs, Out, Task};
use std::{
    io::Read,
    process::Stdio,
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc::{channel, RecvTimeoutError, Sender},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};

/// Оболочка вышла, а канал вывода держит фоновый потомок: дочитать готовое и закончить.
const DRAIN: Duration = Duration::from_secs(1);
const TICK: Duration = Duration::from_millis(100);
/// Больше, чем вмещают оба канала: всё сверх этого написал уже фоновый потомок.
/// Каналы не всегда по 64 КиБ: `cat` из coreutils сам увеличивает свой до 1 МиБ.
const DRAIN_BYTES: u64 = 4 * 1024 * 1024;
/// Меньше 2 с агента: успеть ответить самим.
const GRACE: Duration = Duration::from_millis(1500);

fn main() {
    run(|task, inputs, out| match task.action.as_str() {
        "run" => run_command(&task, inputs, out),
        "spawn" => spawn_detached(&task),
        "shell" => shell::shell(&task, inputs, out),
        other => Err(Fail::unknown_action(other)),
    })
}

enum Event {
    Exited(Option<i32>),
    StreamEnd,
    Cancel,
}

fn run_command(task: &Task, inputs: Inputs, out: &Out) -> Result<Done, Fail> {
    let args = Args::parse(&task.args)?;
    platform::prepare();
    let mut cmd = args.command();
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn()?;
    let pid = child.id();
    let (tx, rx) = channel();
    let progress = Arc::new(Progress::default());
    let (stdout, stderr) = (child.stdout.take(), child.stderr.take());
    if let Some(s) = stdout {
        forward(s, 1, out, &tx, &progress);
    }
    if let Some(s) = stderr {
        forward(s, 2, out, &tx, &progress);
    }
    let exit = tx.clone();
    thread::spawn(move || {
        let code = child.wait().ok().map(platform::exit_code);
        let _ = exit.send(Event::Exited(code));
    });
    thread::spawn(move || {
        while inputs.recv() != Input::Cancel {}
        let _ = tx.send(Event::Cancel);
    });

    let mut code = None;
    let mut open = 2;
    let mut kill_at: Option<Instant> = None;
    let (mut drained, mut at_exit) = (Duration::ZERO, 0);
    loop {
        if code.is_some() && open == 0 {
            break;
        }
        let wait = match kill_at {
            Some(at) => at.saturating_duration_since(Instant::now()),
            None if code.is_some() => TICK,
            None => Duration::MAX,
        };
        match recv(&rx, wait) {
            Ok(Event::Exited(c)) => {
                code = Some(c.unwrap_or(-1));
                at_exit = progress.bytes.load(Ordering::SeqCst);
            }
            Ok(Event::StreamEnd) => open -= 1,
            Ok(Event::Cancel) => {
                if !platform::terminate(pid) {
                    break;
                }
                kill_at = Some(Instant::now() + GRACE);
            }
            Err(RecvTimeoutError::Timeout) if kill_at.is_some() => break,
            Err(RecvTimeoutError::Timeout) => {
                // Время без окна не считается: готовый вывод ещё не ушёл.
                if progress.writing.load(Ordering::SeqCst) == 0 {
                    drained += TICK;
                }
                let extra = progress.bytes.load(Ordering::SeqCst) - at_exit;
                if drained >= DRAIN || extra > DRAIN_BYTES {
                    break;
                }
            }
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    if kill_at.is_some() {
        platform::kill_if_orphaned();
    }
    Ok(Done::code(code.unwrap_or(-1)))
}

fn recv(rx: &std::sync::mpsc::Receiver<Event>, wait: Duration) -> Result<Event, RecvTimeoutError> {
    if wait == Duration::MAX {
        return rx.recv().map_err(|_| RecvTimeoutError::Disconnected);
    }
    rx.recv_timeout(wait)
}

#[derive(Default)]
struct Progress {
    bytes: AtomicU64,
    /// Сколько читателей сейчас пишут агенту (возможно, ждут окна).
    writing: AtomicU64,
}

/// Отдаёт вывод сразу, как он появился.
fn forward(
    mut from: impl Read + Send + 'static,
    stream: u8,
    out: &Out,
    tx: &Sender<Event>,
    progress: &Arc<Progress>,
) {
    let (out, tx, progress) = (out.clone(), tx.clone(), progress.clone());
    thread::spawn(move || {
        let mut text = text::Decoder::new(platform::TO_UTF8);
        let mut buf = vec![0; 32 * 1024];
        loop {
            let n = match from.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            };
            progress.writing.fetch_add(1, Ordering::SeqCst);
            progress.bytes.fetch_add(n as u64, Ordering::SeqCst);
            let ok = out.data(stream, &text.push(&buf[..n])).is_ok();
            progress.writing.fetch_sub(1, Ordering::SeqCst);
            if !ok {
                break;
            }
        }
        let _ = out.data(stream, &text.finish());
        let _ = out.eof(stream);
        let _ = tx.send(Event::StreamEnd);
    });
}

fn spawn_detached(task: &Task) -> Result<Done, Fail> {
    if task.args.get("detached").is_some_and(|d| d != true) {
        return Err(Fail::bad_args("detached может быть только true"));
    }
    let args = Args::parse(&task.args)?;
    let mut cmd = args.command();
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    platform::detach(&mut cmd);
    // Отсоединённое остановку агента переживёт.
    cmd.env_remove(homectl_module_sdk::TASK_OF);
    let child = cmd.spawn()?;
    Ok(Done::result(json!({"pid": child.id()})))
}
