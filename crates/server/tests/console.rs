//! Пароль администратора: ввод с консоли и через канал.
mod common;

use common::*;
use std::{
    io::Write,
    process::{Command, Stdio},
};

fn program() -> std::path::PathBuf {
    // Не CARGO_BIN_EXE: при сборке в WSL для Windows там путь Linux.
    let name = format!("homectl-server{}", std::env::consts::EXE_SUFFIX);
    let test = std::env::current_exe().unwrap();
    let mut places = test.ancestors().map(|dir| dir.join(&name));
    places.find(|p| p.is_file()).unwrap()
}

fn piped(dir: &TempDir, command: &str, input: &str) -> (bool, String) {
    let mut child = Command::new(program())
        .args([command, "--data"])
        .arg(&dir.0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(input.as_bytes()).unwrap();
    drop(stdin);
    let out = child.wait_with_output().unwrap();
    let text = [out.stdout, out.stderr].concat();
    (out.status.success(), String::from_utf8(text).unwrap())
}

#[test]
fn password_from_pipe() {
    let dir = TempDir::new();
    let line = format!("{PASSWORD}\r\n");
    assert!(!piped(&dir, "reset-admin", &line).0, "сбрасывать нечего");
    let mut secrets = Vec::new();
    for command in ["init", "reset-admin"] {
        let (ok, text) = piped(&dir, command, &line);
        assert!(ok, "{text}");
        assert!(!text.contains(PASSWORD));
        secrets.push(text.split("secret=").nth(1).unwrap()[..32].to_owned());
    }
    assert_ne!(secrets[0], secrets[1]);
    assert!(!piped(&dir, "init", &line).0, "второй init");
}

#[cfg(unix)]
mod terminal {
    use super::*;
    use std::{
        fs::File,
        io::Read,
        os::fd::{AsRawFd, FromRawFd},
        process::Child,
        time::{Duration, Instant},
    };

    struct Tty {
        master: File,
        slave: File,
        child: Child,
        seen: String,
    }

    impl Tty {
        fn start(dir: &TempDir) -> Self {
            let (mut master, mut slave) = (0, 0);
            let none = std::ptr::null_mut();
            // SAFETY: указатели на локальные переменные, остальное необязательно.
            let made =
                unsafe { libc::openpty(&mut master, &mut slave, none, none.cast(), none.cast()) };
            assert_eq!(made, 0);
            // SAFETY: оба дескриптора только что открыты и больше никому не принадлежат.
            let (master, slave) = unsafe { (File::from_raw_fd(master), File::from_raw_fd(slave)) };
            let end = || Stdio::from(slave.try_clone().unwrap());
            let child = Command::new(program())
                .args(["init", "--data"])
                .arg(&dir.0)
                .stdin(end())
                .stdout(end())
                .stderr(end())
                .spawn()
                .unwrap();
            Self {
                master,
                slave,
                child,
                seen: String::new(),
            }
        }

        fn echo(&self) -> bool {
            // SAFETY: структура заполняется tcgetattr.
            unsafe {
                let mut now: libc::termios = std::mem::zeroed();
                assert_eq!(libc::tcgetattr(self.slave.as_raw_fd(), &mut now), 0);
                now.c_lflag & libc::ECHO != 0
            }
        }

        fn wait_for(&mut self, text: &str) {
            let mut bytes = Vec::new();
            let mut chunk = [0; 512];
            let until = Instant::now() + Duration::from_secs(20);
            while !String::from_utf8_lossy(&bytes).contains(text) {
                let mut poll = libc::pollfd {
                    fd: self.master.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                // SAFETY: один действительный pollfd.
                let ready = unsafe { libc::poll(&mut poll, 1, 200) };
                assert!(Instant::now() < until, "нет «{text}»: {}", self.seen);
                if ready > 0 {
                    let n = self.master.read(&mut chunk).unwrap();
                    bytes.extend_from_slice(&chunk[..n]);
                }
            }
            self.seen += &String::from_utf8_lossy(&bytes);
        }

        fn enter(&mut self, password: &str) {
            self.master
                .write_all(format!("{password}\n").as_bytes())
                .unwrap();
        }
    }

    #[test]
    fn password_is_hidden_and_repeated() {
        for (again, message) in [(PASSWORD, "Больше он"), ("не тот пароль", "не совпали")]
        {
            let dir = TempDir::new();
            let mut tty = Tty::start(&dir);
            tty.wait_for("Пароль администратора: ");
            assert!(!tty.echo());
            tty.enter(PASSWORD);
            tty.wait_for("Ещё раз: ");
            assert!(!tty.echo());
            tty.enter(again);
            tty.wait_for(message);
            assert_eq!(tty.child.wait().unwrap().success(), again == PASSWORD);
            assert!(tty.echo(), "вид консоли не восстановлен");
            assert!(!tty.seen.contains(PASSWORD) && !tty.seen.contains(again));
            assert_eq!(dir.0.exists(), again == PASSWORD);
        }
    }

    #[test]
    fn interrupt_restores_the_console() {
        for signal in [libc::SIGINT, libc::SIGTERM] {
            let dir = TempDir::new();
            let mut tty = Tty::start(&dir);
            tty.wait_for("Пароль администратора: ");
            assert!(!tty.echo());
            // SAFETY: сигнал своему ещё не собранному процессу.
            unsafe { libc::kill(tty.child.id() as i32, signal) };
            tty.wait_for("прервано");
            assert!(!tty.child.wait().unwrap().success());
            assert!(tty.echo());
            assert!(!dir.0.exists());
        }
    }
}
