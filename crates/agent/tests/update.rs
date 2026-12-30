//! Обновление с наблюдателем и откатом: настоящие процессы, но без записи в автозапуск.

mod common;
mod kit;

use common::*;
use homectl_agent::{
    place::Place,
    state::Data,
    update::{Build, Failure, Journal, Trial},
};
use homectl_manifest::sha256_hex;
use homectl_proto::{msg::Hello, Control};
use kit::*;
use serde_json::{json, Value};
use std::{
    fs,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

struct Host {
    server: Server,
    dir: TempDir,
    place: Place,
    process: Option<Child>,
}

impl Host {
    /// `tail`: поведение прежней программы.
    fn new(tail: Value) -> Self {
        let (server, dir) = (Server::new(), TempDir::new());
        dir.config(json!({"endpoints": [server.endpoint(0)], "allow_unsigned_modules": true}));
        let place = Place {
            service: false,
            name: format!("homectl-test-{}", std::process::id()),
            bin: "agent".into(),
            program: dir.0.clone(),
            data: dir.0.clone(),
        };
        place.save().unwrap();
        write_program(&place.exe(), &program(tail));
        Self {
            server,
            dir,
            place,
            process: None,
        }
    }

    /// Будто загрузка уже закончилась: сразу начнётся испытание.
    fn staged(tail: Value, new: &[u8], starts: u32) -> Self {
        let mut h = Self::new(tail);
        h.dir.install("test", &built("examples/testmod"), &["echo"]);
        write_program(&h.place.new_exe(), new);
        h.save(&Journal {
            trial: Some(Trial {
                build: build(new),
                starts,
            }),
            ..Journal::default()
        });
        h.start();
        h
    }

    fn start(&mut self) {
        let mode = if cfg!(windows) {
            "-background"
        } else {
            "-service"
        };
        let mut c = Command::new(self.place.exe());
        c.arg(mode).stdin(Stdio::null()).stdout(Stdio::null());
        let until = Instant::now() + Duration::from_secs(60);
        self.process = Some(loop {
            match c.spawn() {
                // Параллельный тест запускал процесс, пока этот писал файл: на занятом диске надолго.
                Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy => {
                    assert!(Instant::now() < until, "{e}");
                    thread::sleep(Duration::from_millis(20));
                }
                r => break r.unwrap(),
            }
        });
    }

    fn data(&self) -> Data {
        Data::peek(&self.place.data, &self.place.program)
    }

    fn journal(&self) -> Journal {
        self.data().journal()
    }

    fn save(&self, j: &Journal) {
        self.data().save_journal(j).unwrap();
    }

    fn welcome(&self, version: &str) -> Peer {
        let (p, h) = self.server.welcome();
        assert_eq!(h.agent_version, version);
        p
    }

    fn accept(&self, version: &str) -> (Peer, Hello) {
        let (p, h) = self.server.accept();
        assert_eq!(h.agent_version, version);
        (p, h)
    }

    fn until(&self, what: &str, f: impl Fn() -> bool) {
        let until = Instant::now() + Duration::from_secs(20);
        while !f() {
            assert!(Instant::now() < until, "не дождались: {what}");
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// То же, пока сервер отвечает на ping этого соединения.
    fn until_on(&self, p: &mut Peer, what: &str, f: impl Fn() -> bool) {
        let until = Instant::now() + Duration::from_secs(20);
        while !f() {
            assert!(Instant::now() < until, "не дождались: {what}");
            p.assert_silent_but_credit(Duration::from_millis(50));
        }
    }

    fn assert_installed(&self, bytes: &[u8]) {
        assert!(fs::read(self.place.exe()).unwrap() == bytes);
        self.until("лишние файлы убраны", || {
            !self.place.new_exe().exists() && !self.place.old_exe().exists()
        });
    }

    fn stop(&mut self) {
        let until = Instant::now() + Duration::from_secs(20);
        while self.data().is_running().unwrap_or(false) && Instant::now() < until {
            #[cfg(windows)]
            let _ = homectl_agent::service::stop(&self.place);
            #[cfg(unix)]
            if let Some(p) = &self.process {
                let _ = Command::new("kill").arg(p.id().to_string()).output();
            }
            thread::sleep(Duration::from_millis(50));
        }
        if let Some(mut p) = self.process.take() {
            let _ = p.kill();
            let _ = p.wait();
        }
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        self.stop();
    }
}

fn build(bytes: &[u8]) -> Build {
    Build {
        version: NEW.into(),
        sha256: sha256_hex(bytes),
    }
}

fn refused(why: &str) -> (String, String) {
    ("update_refused".into(), why.into())
}

/// Соединение закрывает агент.
fn assert_closed(mut p: Peer) {
    while let Some(m) = p.try_recv() {
        assert!(matches!(m, Msg::Control(Control::Credit(_))), "{m:?}");
    }
}

#[test]
fn update_waits_for_tasks_and_replaces_the_program() {
    let mut h = Host::new(json!({}));
    h.dir.install("test", &built("examples/testmod"), &["echo"]);
    h.start();
    let mut p = h.welcome(OLD);
    let (key, bytes) = (p.key, new_version(json!({})));
    p.task(1, "test", "echo", Value::Null, None);
    p.send(Control::UpdateOffer(offer(NEW, &bytes)));
    p.serve(&bytes);
    // Идущая задача доработает на прежней программе.
    h.until("загрузка", || h.journal().trial.is_some());
    p.assert_silent_but_credit(Duration::from_millis(800));
    // Повторное нажатие готовое не стирает.
    p.send(Control::UpdateOffer(offer(NEW, &bytes)));
    assert_eq!(error(&mut p), refused("waiting"));
    p.eof(1);
    p.finish(1);
    assert_closed(p);

    let mut p = h.welcome(NEW);
    assert_eq!(p.key, key);
    p.task(2, "test", "echo", Value::Null, None);
    h.until_on(&mut p, "замена", || h.journal().trial.is_none());
    // Принята, но выйдет только без задач.
    p.assert_silent_but_credit(Duration::from_millis(800));
    p.data(2, b"abc");
    p.eof(2);
    assert_eq!(p.finish(2).text(1), "abc");
    assert_closed(p);

    let mut p = h.welcome(NEW);
    h.assert_installed(&bytes);
    assert!(h.journal().failures.is_empty());
    if cfg!(windows) {
        let log = fs::read_to_string(Data::log_path(&h.place.data)).unwrap();
        assert!(
            !log.contains("замена одной транзакцией не удалась"),
            "{log}"
        );
    }
    // Теперь это обычный агент и сам принимает обновления.
    p.send(Control::UpdateOffer(offer(NEW, &bytes)));
    assert_eq!(error(&mut p), refused("not_newer"));
}

/// Новая программа не подошла: работает прежняя и сообщает об этом.
fn assert_returned(h: &Host, new: &[u8]) {
    let (mut p, _) = h.accept(OLD);
    let j = h.journal();
    assert_eq!(j.returned, Some(build(new)));
    assert!(j.trial.is_none() && j.failures.is_empty(), "{j:?}");
    p.send(Control::Welcome(homectl_proto::msg::Welcome {
        proto: 1,
        server_time: 0,
    }));
    assert_eq!(error(&mut p), ("update_failed".into(), NEW.into()));
    let j = h.journal();
    assert_eq!(j.failures[&sha256_hex(new)].count, 1);
    assert!(j.returned.is_none());
    assert!(!h.place.new_exe().exists() && !h.place.old_exe().exists());
}

#[test]
fn program_that_does_not_start_is_returned() {
    let mut h = Host::new(json!({}));
    h.start();
    let mut p = h.welcome(OLD);
    let bytes = b"not a program at all".repeat(100);
    p.send(Control::UpdateOffer(offer(NEW, &bytes)));
    p.serve(&bytes);
    assert_closed(p);
    assert_returned(&h, &bytes);
}

#[test]
fn program_that_exits_at_once_is_returned() {
    let bytes = new_version(json!({"trial": "crash"}));
    let h = Host::staged(json!({}), &bytes, 0);
    assert_returned(&h, &bytes);
}

#[test]
fn program_that_hangs_is_killed_and_returned() {
    let bytes = new_version(json!({"trial": "hang"}));
    let h = Host::staged(json!({"welcome": 1000}), &bytes, 0);
    assert_returned(&h, &bytes);
}

#[test]
fn program_without_a_connection_is_returned() {
    let bytes = new_version(json!({}));
    let h = Host::staged(json!({"welcome": 4000}), &bytes, 0);
    let (mut p, _) = h.accept(NEW);
    p.reject("unknown_device", 0);
    assert_returned(&h, &bytes);
}

#[test]
fn program_that_crashes_after_welcome_is_returned() {
    let bytes = new_version(json!({"trial": "crash_later", "after": 2500}));
    let h = Host::staged(json!({"probation": 15_000}), &bytes, 0);
    let _p = h.welcome(NEW);
    assert_returned(&h, &bytes);
}

/// Короткие соединения испытания не проходят.
#[test]
fn program_that_keeps_losing_the_connection_is_returned() {
    let bytes = new_version(json!({}));
    let h = Host::staged(json!({"welcome": 5000, "probation": 3000}), &bytes, 0);
    loop {
        let (mut p, hello) = h.server.accept();
        if hello.agent_version == OLD {
            break;
        }
        p.send(Control::Welcome(homectl_proto::msg::Welcome {
            proto: 1,
            server_time: 0,
        }));
        thread::sleep(Duration::from_millis(100));
        p.drop_connection();
    }
    assert_eq!(h.journal().returned, Some(build(&bytes)));
}

/// Итог дошёл, только если сервер ответил на отправленное после него.
#[test]
fn failure_is_reported_until_the_server_gets_it() {
    let failed = ("update_failed".to_owned(), NEW.to_owned());
    let bytes = new_version(json!({"trial": "crash"}));
    let mut h = Host::staged(json!({}), &bytes, 0);
    // Обрыв сразу после welcome.
    h.welcome(OLD).drop_connection();
    let mut p = h.welcome(OLD);
    assert_eq!(error(&mut p), failed);
    // Ответа на ping не было, а агента перезапустили.
    let mut old = h.process.take().unwrap();
    old.kill().unwrap();
    old.wait().unwrap();
    h.start();
    let mut p = h.welcome(OLD);
    assert_eq!(error(&mut p), failed);
    h.until_on(&mut p, "подтверждение", || {
        h.journal().report.is_none()
    });
    p.drop_connection();
    h.welcome(OLD)
        .assert_silent_but_credit(Duration::from_millis(500));
    assert_eq!(h.journal().failures[&sha256_hex(&bytes)].count, 1);
}

#[test]
fn broken_download_is_reported_after_reconnect() {
    let mut h = Host::new(json!({}));
    h.start();
    let mut p = h.welcome(OLD);
    let bytes = vec![5; 100_000];
    p.send(Control::UpdateOffer(offer(NEW, &bytes)));
    let id = p.update_get().id;
    p.file(id, &bytes[..30_000]);
    p.drop_connection();
    for _ in 0..2 {
        let mut p = h.welcome(OLD);
        assert_eq!(error(&mut p), refused("download"));
        p.drop_connection();
    }
}

/// Посторонний вывод не заслоняет сроки.
#[test]
fn noisy_program_is_returned_in_time() {
    let bytes = new_version(json!({"trial": "noisy"}));
    let h = Host::staged(json!({"welcome": 3000}), &bytes, 0);
    let (mut p, _) = h.accept(NEW);
    p.reject("unknown_device", 0);
    assert_returned(&h, &bytes);
}

/// Процесс жив и соединение открыто, но агент уже ничего не делает.
#[test]
fn program_that_freezes_after_welcome_is_returned() {
    let bytes = new_version(json!({"trial": "freeze", "after": 4000}));
    let tail = json!({"probation": 8000, "silence": 2000});
    let h = Host::staged(tail, &bytes, 0);
    let p = h.welcome(NEW);
    assert_closed(p);
    assert_returned(&h, &bytes);
}

/// Сервер молчит: `welcome` без ответов на ping не считается связью.
#[test]
fn welcome_without_pongs_is_not_enough() {
    let bytes = new_version(json!({}));
    let h = Host::staged(json!({"probation": 100, "silence": 1500}), &bytes, 0);
    let _silent = h.welcome(NEW);
    assert_returned(&h, &bytes);
}

/// Зависла уже после замены: завершается и запускается обычным образом.
#[test]
fn program_that_freezes_after_acceptance_is_restarted() {
    let bytes = new_version(json!({"trial": "freeze", "after": 4000}));
    let h = Host::staged(json!({"hung": 1500}), &bytes, 0);
    let mut p = h.welcome(NEW);
    p.task(1, "test", "echo", Value::Null, None);
    h.until_on(&mut p, "замена", || h.journal().trial.is_none());
    assert_closed(p);
    let _p = h.welcome(NEW);
    h.assert_installed(&bytes);
}

/// Испытание прошла, а обычный запуск сломан: прежняя возвращается на четвёртый раз.
#[test]
fn program_that_cannot_start_normally_is_put_back() {
    let bytes = new_version(json!({"start": "crash"}));
    let mut h = Host::staged(json!({}), &bytes, 0);
    assert_closed(h.welcome(NEW));
    h.until("первый запуск", || {
        h.journal().fresh.is_some_and(|f| f.starts == 1)
    });
    for starts in 2..=3 {
        thread::sleep(Duration::from_millis(200));
        h.stop();
        h.start();
        h.until("запуск", || {
            h.journal().fresh.is_some_and(|f| f.starts == starts)
        });
        assert!(h.place.old_exe().exists());
    }
    h.stop();
    h.start();
    assert_returned(&h, &bytes);
}

/// Антивирус держит новый файл: прежний всё это время на месте.
#[cfg(windows)]
#[test]
fn busy_file_only_delays_the_replacement() {
    use std::os::windows::fs::OpenOptionsExt;
    let bytes = new_version(json!({}));
    let h = Host::staged(json!({}), &bytes, 0);
    let mut p = h.welcome(NEW);
    let mut open = fs::OpenOptions::new();
    // Только общее чтение: переименовать нельзя.
    let held = open.read(true).share_mode(1).open(h.place.new_exe());
    let held = held.unwrap();
    for _ in 0..30 {
        p.assert_silent_but_credit(Duration::from_millis(50));
        assert!(h.place.exe().exists() && h.journal().trial.is_some());
    }
    drop(held);
    assert_closed(p);
    let _p = h.welcome(NEW);
    h.assert_installed(&bytes);
}

#[test]
fn endless_tasks_do_not_block_the_update() {
    let mut h = Host::new(json!({"drain": 500, "force": 3000}));
    h.dir.install("test", &built("examples/testmod"), &["echo"]);
    h.start();
    let mut p = h.welcome(OLD);
    p.task(1, "test", "echo", Value::Null, None);
    let bytes = new_version(json!({}));
    p.send(Control::UpdateOffer(offer(NEW, &bytes)));
    p.serve(&bytes);
    h.until_on(&mut p, "загрузка", || h.journal().trial.is_some());
    p.assert_silent_but_credit(Duration::from_millis(1000));
    p.start(2, "test", "echo", Value::Null, None);
    assert_eq!(p.finish(2).error(), "update_pending");
    assert_closed(p);
    let _p = h.welcome(NEW);
}

#[test]
fn three_failures_forbid_the_build() {
    let bytes = b"not a program".to_vec();
    let mut h = Host::new(json!({"retry": 600_000}));
    let failure = |count, at| Journal {
        failures: [(
            sha256_hex(&bytes),
            Failure {
                version: NEW.into(),
                count,
                at,
            },
        )]
        .into(),
        ..Journal::default()
    };
    h.save(&Journal {
        returned: Some(build(&bytes)),
        ..failure(1, 1)
    });
    h.start();
    let mut p = h.welcome(OLD);
    assert_eq!(error(&mut p).0, "update_failed");
    p.send(Control::UpdateOffer(offer(NEW, &bytes)));
    assert_eq!(error(&mut p), refused("too_soon"));
    // Срок прошёл, но неудач уже три.
    h.save(&failure(3, 1));
    p.send(Control::UpdateOffer(offer(NEW, &bytes)));
    assert_eq!(error(&mut p), refused("failed_3_times"));
    // Другую сборку той же версии это не касается.
    p.send(Control::UpdateOffer(offer(NEW, b"other")));
    p.update_get();
}

#[test]
fn bad_offers_change_nothing() {
    let mut h = Host::new(json!({}));
    h.start();
    let mut p = h.welcome(OLD);
    let (before, bytes) = (fs::read(h.place.exe()).unwrap(), vec![5; 100_000]);
    let mut unsigned = offer(NEW, &bytes);
    unsigned.signature = None;
    p.send(Control::UpdateOffer(unsigned));
    assert_eq!(error(&mut p), refused("bad_signature"));
    p.send(Control::UpdateOffer(offer("0.0.9", &bytes)));
    assert_eq!(error(&mut p), refused("not_newer"));
    // Отказ сервера, недосланный файл и подменённый файл.
    for sent in [&[][..], &bytes[..50_000], &[6; 100_000][..]] {
        p.send(Control::UpdateOffer(offer(NEW, &bytes)));
        let id = loop {
            match p.recv() {
                Msg::Control(Control::UpdateGet(g)) => break g.id,
                Msg::Control(Control::Credit(_)) => {}
                m => panic!("{m:?}"),
            }
        };
        // Второе предложение во время загрузки.
        p.send(Control::UpdateOffer(offer(NEW, &bytes)));
        assert_eq!(error(&mut p), refused("busy"));
        for part in sent.chunks(30_000) {
            p.file(id, part);
        }
        p.update_end(id);
        assert_eq!(error(&mut p), refused("download"));
        assert!(!h.place.new_exe().exists());
    }
    assert!(h.journal().trial.is_none());
    assert!(fs::read(h.place.exe()).unwrap() == before);
}

// --- Питание пропало ---

#[test]
fn killed_watcher_takes_the_trainee_along_and_resumes() {
    let bytes = new_version(json!({}));
    let mut h = Host::staged(json!({"probation": 2000}), &bytes, 0);
    let p = h.welcome(NEW);
    let mut old = h.process.take().unwrap();
    old.kill().unwrap();
    old.wait().unwrap();
    assert_closed(p);
    assert_eq!(h.journal().trial.unwrap().starts, 1);
    // Автозапуск ведёт на прежнюю программу, она продолжает испытание.
    h.start();
    assert_closed(h.welcome(NEW));
    drop(h.welcome(NEW));
    h.assert_installed(&bytes);
}

#[test]
fn power_loss_after_the_replacement_is_a_success() {
    let bytes = new_version(json!({}));
    let mut h = Host::new(json!({}));
    fs::rename(h.place.exe(), h.place.old_exe()).unwrap();
    write_program(&h.place.exe(), &bytes);
    h.save(&Journal {
        trial: Some(Trial {
            build: build(&bytes),
            starts: 1,
        }),
        ..Journal::default()
    });
    h.start();
    let _p = h.welcome(NEW);
    h.assert_installed(&bytes);
    let j = h.journal();
    assert!(j.trial.is_none() && j.returned.is_none() && j.failures.is_empty());
}

#[test]
fn torn_download_is_dropped() {
    let bytes = new_version(json!({}));
    let mut h = Host::new(json!({}));
    write_program(&h.place.new_exe(), &bytes[..1000]);
    h.save(&Journal {
        trial: Some(Trial {
            build: build(&bytes),
            starts: 0,
        }),
        ..Journal::default()
    });
    h.start();
    let mut p = h.welcome(OLD);
    assert_eq!(error(&mut p), refused("download"));
    let j = h.journal();
    assert!(j.trial.is_none() && j.returned.is_none() && j.dropped.is_none());
    assert!(!h.place.new_exe().exists());
}

/// Версия, от которой система падает, не испытывается после каждой загрузки.
#[test]
fn interrupted_trials_are_limited() {
    let bytes = new_version(json!({}));
    let h = Host::staged(json!({}), &bytes, 3);
    assert_returned(&h, &bytes);
}

#[test]
fn stop_ends_the_trial_but_keeps_it() {
    let bytes = new_version(json!({}));
    let mut h = Host::staged(json!({"probation": 15_000}), &bytes, 0);
    let p = h.welcome(NEW);
    h.stop();
    assert_closed(p);
    let j = h.journal();
    assert!(j.trial.is_some() && j.returned.is_none());
}

#[test]
fn uninstall_works_before_and_after_acceptance() {
    for accepted in [false, true] {
        let bytes = new_version(json!({}));
        let probation = if accepted { 100 } else { 15_000 };
        let h = Host::staged(json!({"probation": probation}), &bytes, 0);
        let mut p = h.welcome(NEW);
        if accepted {
            // Задача удерживает испытуемого после замены файлов.
            p.task(7, "test", "echo", Value::Null, None);
            h.until_on(&mut p, "замена", || h.journal().trial.is_none());
        }
        p.task(9, "core", "uninstall", Value::Null, Some(60_000));
        // Вторая задача обрывается вместе с соединением.
        while p.try_recv().is_some() {}
        h.until("удаление", || !h.place.program.exists());
    }
}

#[cfg(windows)]
#[test]
fn uninstall_stops_what_outlived_its_task() {
    let mut h = Host::new(json!({}));
    h.dir
        .install("test", &built("examples/testmod"), &["orphan"]);
    // Каталог с похожим именем не наш.
    let near = h.place.program.join("modules-near");
    fs::create_dir_all(&near).unwrap();
    fs::copy(built("examples/testmod"), near.join("test.exe")).unwrap();
    let mut other = Command::new(near.join("test.exe"))
        .arg("sleep")
        .spawn()
        .unwrap();
    h.start();
    let mut p = h.welcome(OLD);
    p.task(1, "test", "orphan", Value::Null, None);
    let pid = p.event().1[0].as_u64().unwrap() as u32;
    p.finish(1);
    assert!(alive(pid));
    p.task(9, "core", "uninstall", Value::Null, Some(60_000));
    while p.try_recv().is_some() {}
    h.until("удаление", || !h.place.exe().exists());
    let is_alive = other.try_wait().unwrap().is_none();
    let _ = other.kill();
    let _ = other.wait();
    assert!(is_alive, "завершён чужой процесс");
    assert!(!alive(pid) && !h.place.program.join("modules").exists());
}

/// Каталог держит то, что завершить нельзя: агент остаётся целым и слушает дальше.
#[cfg(windows)]
#[test]
fn uninstall_is_called_off_while_modules_are_held() {
    let mut h = Host::new(json!({"release": 300}));
    h.dir.install("test", &built("examples/testmod"), &["echo"]);
    h.start();
    let mut p = h.welcome(OLD);
    let modules = h.place.program.join("modules");
    let held = std::fs::File::open(modules.join("test").join("manifest.json")).unwrap();
    p.task(9, "core", "uninstall", Value::Null, Some(60_000));
    while p.try_recv().is_some() {}
    let (mut p, hello) = h.server.welcome();
    assert_eq!(hello.modules.len(), 1);
    p.task(1, "test", "echo", Value::Null, Some(60_000));
    p.data(1, b"x");
    assert_eq!(p.recv(), Msg::Data(1, 1, b"x".to_vec()));
    drop(held);
    p.task(9, "core", "uninstall", Value::Null, Some(60_000));
    while p.try_recv().is_some() {}
    h.until("удаление", || !h.place.program.exists());
}

/// То же сразу после принятого обновления: дальше работает уже новая программа.
#[cfg(windows)]
#[test]
fn called_off_uninstall_after_update_starts_the_new_program_once() {
    let tail = json!({"release": 300, "probation": 100});
    let bytes = new_version(tail.clone());
    let h = Host::staged(tail, &bytes, 0);
    let mut p = h.welcome(NEW);
    p.task(7, "test", "echo", Value::Null, None);
    h.until_on(&mut p, "замена", || h.journal().trial.is_none());
    let file = h.place.program.join("modules").join("test");
    let held = fs::File::open(file.join("manifest.json")).unwrap();
    // Первая отмена сменяет процесс, вторая уже нет: по кругу программа не перезапускается.
    for id in [9, 10] {
        p.start(id, "core", "uninstall", Value::Null, Some(60_000));
        while p.try_recv().is_some() {}
        p = h.welcome(NEW);
        p.assert_silent(Duration::from_secs(2));
        assert_eq!(h.journal().fresh.map_or(0, |f| f.starts), 0);
    }
    drop(held);
    p.start(11, "core", "uninstall", Value::Null, Some(60_000));
    while p.try_recv().is_some() {}
    h.until("удаление", || !h.place.program.exists());
}

// --- Протокол не подошёл ---

#[test]
fn outdated_agent_gets_only_the_update() {
    let mut h = Host::new(json!({"linger": 3000}));
    h.dir.install("test", &built("examples/testmod"), &["echo"]);
    // До соединения: агент ждёт предложения всего 3 с, а подготовка файла бывает долгой.
    let bytes = new_version(json!({}));
    h.start();
    let (mut p, _) = h.accept(OLD);
    p.reject_with("proto_unsupported", 3600, true);
    p.start(1, "test", "echo", Value::Null, None);
    p.assert_silent(Duration::from_millis(500));
    p.send(Control::UpdateOffer(offer(NEW, &bytes)));
    p.serve(&bytes);
    assert_closed(p);
    assert_closed(h.welcome(NEW));
    drop(h.welcome(NEW));
    h.assert_installed(&bytes);
}

#[test]
fn outdated_agent_leaves_when_nothing_is_offered() {
    let mut h = Host::new(json!({"linger": 500}));
    h.start();
    let (mut p, _) = h.accept(OLD);
    p.reject_with("proto_unsupported", 3600, true);
    assert_closed(p);
    let state = || h.data().status().map(|s| s.state);
    h.until("состояние", || {
        state().as_deref() == Some("rejected")
    });
}

#[test]
fn agent_started_by_hand_does_not_update() {
    let (server, dir) = (Server::new(), TempDir::new());
    dir.config(json!({"endpoints": [server.endpoint(0)]}));
    let _a = TestAgent::start(&dir);
    let (mut p, _) = server.welcome();
    p.send(Control::UpdateOffer(offer(NEW, b"x")));
    assert_eq!(error(&mut p), refused("not_available"));
}
