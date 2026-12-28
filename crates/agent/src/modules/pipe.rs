//! Чтение вывода модуля, которое можно прервать.
//!
//! Конца канала можно не дождаться: его держит открытым отделившийся потомок модуля.
//! После `Gate::close` прочитанным считается то, что уже лежит в канале.

use std::{
    fs::File,
    io::{self, Read},
    sync::Arc,
};

pub use imp::Gate;

pub struct Output {
    file: Arc<File>,
    gate: Arc<Gate>,
}

impl Output {
    pub fn new(file: File, gate: &Arc<Gate>) -> Self {
        let file = Arc::new(file);
        gate.watch(&file);
        Self {
            file,
            gate: gate.clone(),
        }
    }
}

impl Read for Output {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.gate.read(&self.file, buf)
    }
}

#[cfg(unix)]
mod imp {
    use super::*;
    use std::{
        io::{PipeReader, PipeWriter},
        os::fd::AsRawFd,
        sync::Mutex,
    };

    /// Закрытие пишущего конца будит `poll` у всех читателей.
    pub struct Gate(PipeReader, Mutex<Option<PipeWriter>>);

    impl Gate {
        pub fn new() -> io::Result<Self> {
            let (r, w) = io::pipe()?;
            Ok(Self(r, Mutex::new(Some(w))))
        }

        pub fn watch(&self, _: &Arc<File>) {}

        pub fn close(&self) {
            self.1.lock().unwrap_or_else(|e| e.into_inner()).take();
        }

        pub fn read(&self, mut file: &File, buf: &mut [u8]) -> io::Result<usize> {
            let poll = |fd| libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            let mut fds = [poll(file.as_raw_fd()), poll(self.0.as_raw_fd())];
            // SAFETY: массив живёт весь вызов.
            while unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) } < 0 {
                let e = io::Error::last_os_error();
                if e.kind() != io::ErrorKind::Interrupted {
                    return Err(e);
                }
            }
            if fds[0].revents == 0 {
                return Ok(0);
            }
            file.read(buf)
        }
    }
}

#[cfg(windows)]
mod imp {
    use super::*;
    use std::{
        os::windows::io::AsRawHandle,
        ptr::null_mut,
        sync::{
            atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
            Mutex,
        },
        time::Duration,
    };
    use windows_sys::Win32::System::{Pipes::PeekNamedPipe, IO::CancelIoEx};

    #[derive(Default)]
    pub struct Gate {
        closed: AtomicBool,
        reading: AtomicUsize,
        files: Mutex<Vec<Arc<File>>>,
    }

    impl Gate {
        pub fn new() -> io::Result<Self> {
            Ok(Self::default())
        }

        pub fn watch(&self, f: &Arc<File>) {
            let mut files = self.files.lock().unwrap_or_else(|e| e.into_inner());
            files.push(f.clone());
        }

        pub fn close(&self) {
            self.closed.store(true, SeqCst);
            // Ждущее чтение прерывается; начатое после `closed` ждать уже не станет.
            while self.reading.load(SeqCst) > 0 {
                for f in &*self.files.lock().unwrap_or_else(|e| e.into_inner()) {
                    // SAFETY: дескриптор живой.
                    unsafe { CancelIoEx(f.as_raw_handle(), null_mut()) };
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            let mut files = self.files.lock().unwrap_or_else(|e| e.into_inner());
            files.clear();
        }

        pub fn read(&self, mut file: &File, buf: &mut [u8]) -> io::Result<usize> {
            const ABORTED: i32 = 995;
            loop {
                self.reading.fetch_add(1, SeqCst);
                let r = if self.closed.load(SeqCst) && is_empty(file) {
                    Ok(0)
                } else {
                    file.read(buf)
                };
                self.reading.fetch_sub(1, SeqCst);
                match r {
                    Err(e) if e.raw_os_error() == Some(ABORTED) && self.closed.load(SeqCst) => {}
                    r => return r,
                }
            }
        }
    }

    fn is_empty(file: &File) -> bool {
        let mut n = 0;
        let h = file.as_raw_handle();
        // SAFETY: нужен только размер, остальные указатели могут быть нулевыми.
        let ok = unsafe { PeekNamedPipe(h, null_mut(), 0, null_mut(), &mut n, null_mut()) };
        ok == 0 || n == 0
    }
}
