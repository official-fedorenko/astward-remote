//! Отправка данных агенту: окно потока и подача файла.

use homectl_proto::{frame::MAX_CHUNK, Control, INITIAL_WINDOW};
use std::{io, path::Path, time::Duration};
use tokio::{
    fs::File,
    io::{AsyncReadExt, AsyncSeekExt, SeekFrom},
    sync::{mpsc, Semaphore, SemaphorePermit},
    time::timeout,
};

const MAX_WINDOW: usize = 16 * 1024 * 1024;

/// То, что должно уйти агенту строго по порядку: данные и сообщения между ними.
pub enum Down {
    Data { id: u64, stream: u8, bytes: Vec<u8> },
    Control(Control),
}

pub type DownTx = mpsc::Sender<Down>;

/// Сколько байт потока агент ещё готов принять. Закрытое окно останавливает отправителя.
pub struct Window(Semaphore);

impl Default for Window {
    fn default() -> Self {
        Self(Semaphore::new(INITIAL_WINDOW as usize))
    }
}

impl Window {
    pub fn grant(&self, bytes: u64) {
        let room = MAX_WINDOW.saturating_sub(self.0.available_permits());
        self.0
            .add_permits(usize::try_from(bytes).unwrap_or(room).min(room));
    }

    /// Место для `bytes`. Пока данные не отправлены (`forget`), его можно вернуть, бросив.
    /// `None`: окно закрыто, получателя больше нет.
    pub async fn room(&self, bytes: usize) -> Option<SemaphorePermit<'_>> {
        self.0.acquire_many(bytes as u32).await.ok()
    }

    pub fn close(&self) {
        self.0.close();
    }

    pub fn is_closed(&self) -> bool {
        self.0.is_closed()
    }

    /// Агент возвращает не меньше половины окна, поэтому кусок в 32 КиБ когда-нибудь поместится.
    pub async fn send(&self, down: &DownTx, id: u64, stream: u8, bytes: &[u8]) -> bool {
        for chunk in bytes.chunks(MAX_CHUNK) {
            let msg = Down::Data {
                id,
                stream,
                bytes: chunk.to_vec(),
            };
            let Some(room) = self.room(chunk.len()).await else {
                return false;
            };
            // Ушедшая здесь вкладка не должна унести с собой часть окна.
            let Ok(slot) = down.reserve().await else {
                return false;
            };
            room.forget();
            slot.send(msg);
        }
        true
    }
}

pub struct Feed<'a> {
    pub path: &'a Path,
    pub id: u64,
    pub stream: u8,
    pub from: u64,
    pub size: u64,
    /// Предел простоя передачи.
    pub idle: Duration,
}

/// Подаёт файл с места `from`. Ошибка: получатель пропал, замолчал или файл не читается.
/// Завершающее сообщение шлёт вызывающий.
pub async fn feed(feed: Feed<'_>, window: &Window, down: &DownTx) -> io::Result<()> {
    let mut file = File::open(feed.path).await?;
    file.seek(SeekFrom::Start(feed.from)).await?;
    let mut file = file.take(feed.size - feed.from);
    let mut buf = vec![0; MAX_CHUNK];
    loop {
        let n = file.read(&mut buf).await?;
        if n == 0 {
            return Ok(());
        }
        match timeout(
            feed.idle,
            window.send(down, feed.id, feed.stream, &buf[..n]),
        )
        .await
        {
            Ok(true) => {}
            Ok(false) => return Err(io::ErrorKind::BrokenPipe.into()),
            Err(_) => return Err(io::ErrorKind::TimedOut.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::FutureExt;

    #[test]
    fn window_blocks_saturates_and_closes() {
        let w = Window::default();
        let soon = |n| {
            let room = w.room(n).now_or_never()?;
            Some(room.map(SemaphorePermit::forget).is_some())
        };
        assert_eq!(soon(INITIAL_WINDOW as usize), Some(true));
        assert_eq!(soon(1), None);
        w.grant(10);
        assert_eq!((soon(10), soon(1)), (Some(true), None));
        w.grant(u64::MAX);
        w.grant(u64::MAX);
        assert_eq!(w.0.available_permits(), MAX_WINDOW);
        assert_eq!(w.room(9).now_or_never().map(|r| r.is_some()), Some(true));
        assert_eq!(w.0.available_permits(), MAX_WINDOW, "брошенное вернулось");
        w.close();
        assert_eq!(soon(1), Some(false));
    }
}
