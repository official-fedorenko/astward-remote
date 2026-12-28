//! Приём файлов с сервера: `update_get`, данные, `update_end` (docs/protocol.md, разделы 9 и 13).
//!
//! Просит и пишет рабочий поток, а сокетом владеет поток соединения. Между ними эта очередь.

use crate::{invalid, net::Notifier};
use homectl_proto::frame::AGENT_ID_BASE;
use std::{
    io::{self, Write},
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc::{channel, Receiver, RecvTimeoutError, Sender},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

const IDLE: Duration = Duration::from_secs(60);
/// Как часто проверять отмену, пока данных нет.
const TICK: Duration = Duration::from_millis(100);

/// Просьбы к потоку соединения.
pub enum Ask {
    Get {
        id: u64,
        sha256: String,
        to: Sender<Part>,
    },
    /// Записано на диск: можно выдать `credit`.
    Consumed { id: u64, bytes: u64 },
    /// Список модулей изменился.
    Modules,
    /// Сообщить серверу `error`.
    Error {
        code: &'static str,
        reference: String,
    },
}

/// Объём данных в канале ограничен окном, которое проверяет поток соединения.
pub enum Part {
    Data(Vec<u8>),
    End,
}

pub struct Transfers {
    asks: Mutex<Vec<Ask>>,
    next: AtomicU64,
    notifier: Arc<Notifier>,
}

impl Transfers {
    pub fn new(notifier: Arc<Notifier>) -> Self {
        Self {
            asks: Mutex::default(),
            next: AtomicU64::new(AGENT_ID_BASE),
            notifier,
        }
    }

    pub fn ask(&self, a: Ask) {
        self.asks.lock().unwrap_or_else(|e| e.into_inner()).push(a);
        self.notifier.wake();
    }

    /// Забирает просьбы. Новое соединение так же выбрасывает просьбы старого:
    /// вместе с ними пропадают отправители, и рабочий поток узнаёт об обрыве.
    pub fn take(&self) -> Vec<Ask> {
        std::mem::take(&mut *self.asks.lock().unwrap_or_else(|e| e.into_inner()))
    }

    /// Скачивает ровно `size` байт. Хеш проверяет вызывающий.
    pub fn fetch(
        &self,
        sha256: &str,
        size: u64,
        to: &mut impl Write,
        cancelled: impl Fn() -> bool,
    ) -> io::Result<()> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = channel();
        self.ask(Ask::Get {
            id,
            sha256: sha256.into(),
            to: tx,
        });
        let mut got = 0;
        while let Part::Data(bytes) = next(&rx, &cancelled)? {
            let n = bytes.len() as u64;
            got += n;
            if got > size {
                return Err(invalid("сервер прислал больше, чем обещал манифест"));
            }
            to.write_all(&bytes)?;
            self.ask(Ask::Consumed { id, bytes: n });
        }
        if got < size {
            return Err(invalid("сервер не отдал файл целиком"));
        }
        Ok(())
    }
}

fn next(rx: &Receiver<Part>, cancelled: &impl Fn() -> bool) -> io::Result<Part> {
    let until = Instant::now() + IDLE;
    loop {
        if cancelled() {
            return Err(io::Error::other("отменено"));
        }
        match rx.recv_timeout(TICK) {
            Ok(p) => return Ok(p),
            Err(RecvTimeoutError::Disconnected) => {
                return Err(io::Error::other("связь с сервером прервана"))
            }
            Err(RecvTimeoutError::Timeout) if Instant::now() >= until => {
                return Err(io::Error::other("передача стоит больше 60 с"))
            }
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
}
