//! Интерактивный терминал: оболочка в pty (Linux) или ConPTY (Windows).

use crate::{
    args::{size, Place},
    pty::Pty,
};
use homectl_module_sdk::{Done, Fail, Input, Inputs, Out, Task};
use std::{
    io::{Read, Write},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{channel, RecvTimeoutError},
        Arc,
    },
    thread,
    time::Duration,
};

/// Остаток вывода после выхода оболочки.
const DRAIN: Duration = Duration::from_secs(1);

enum Event {
    Exited(i32),
    OutputEnd,
    Cancel,
}

pub fn shell(task: &Task, inputs: Inputs, out: &Out) -> Result<Done, Fail> {
    let (cols, rows) = size(&task.args)?;
    let place = Place::parse(&task.args)?;
    let (pty, mut reader, mut writer, child) = Pty::open(cols, rows, &place)?;
    #[cfg(unix)]
    out.session(pty.session())?;
    let pty = Arc::new(pty);
    let (tx, rx) = channel();

    let (exited, waiting) = (tx.clone(), pty.clone());
    thread::spawn(move || {
        let _ = exited.send(Event::Exited(waiting.wait(child)));
    });
    let (ended, stdout) = (tx.clone(), out.clone());
    let sending = Arc::new(AtomicBool::new(false));
    let busy = sending.clone();
    thread::spawn(move || {
        let mut buf = vec![0; 32 * 1024];
        loop {
            match reader.read(&mut buf) {
                Ok(n) if n > 0 => {
                    busy.store(true, Ordering::SeqCst);
                    let sent = stdout.data(1, &buf[..n]);
                    busy.store(false, Ordering::SeqCst);
                    if sent.is_err() {
                        break;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                // Ошибка здесь обычный конец: на Linux закрытый pty даёт EIO.
                _ => break,
            }
        }
        let _ = stdout.eof(1);
        let _ = ended.send(Event::OutputEnd);
    });
    let screen = pty.clone();
    thread::spawn(move || {
        loop {
            match inputs.recv() {
                // Программа могла закрыть терминал; о конце скажет `Exited`.
                Input::Data(d) => drop(writer.write_all(&d)),
                Input::Event { name, data } if name == "resize" => {
                    if let Ok((cols, rows)) = size(&data) {
                        screen.resize(cols, rows);
                    }
                }
                Input::Event { .. } => {}
                Input::Eof => screen.end_input(&mut writer),
                Input::Cancel => break,
            }
        }
        let _ = tx.send(Event::Cancel);
    });

    let mut output_open = true;
    let code = loop {
        match rx.recv() {
            Ok(Event::Exited(code)) => break code,
            Ok(Event::OutputEnd) => output_open = false,
            Ok(Event::Cancel) | Err(_) => {
                pty.hangup();
                return Ok(Done::code(-1));
            }
        }
    };
    // Фоновые программы терминала дольше оболочки не живут.
    pty.close();
    while output_open {
        match rx.recv_timeout(DRAIN) {
            Ok(Event::Exited(_)) => {}
            // Ждём не терминал, а окно на той стороне: хвост терять нельзя.
            Err(RecvTimeoutError::Timeout) if sending.load(Ordering::SeqCst) => {}
            _ => output_open = false,
        }
    }
    Ok(Done::code(code))
}
