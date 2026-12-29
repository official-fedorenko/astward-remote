//! Настоящая установка под именем `homectl-test-<pid>`: от администратора (root) службой,
//! иначе автозапуском пользователя. Меняет систему, поэтому запускается только явно:
//! `--ignored`. За собой убирает и при падении. Нужен собранный `exec`.

mod common;
mod kit;

use common::*;
use homectl_agent::{place::Place, sysinfo::privileged};
use homectl_proto::{
    msg::{Pair, RunAsWire, Status},
    setup::{encode, Setup},
    Control,
};
use kit::*;
use serde_json::{json, Value};
use std::{
    fs,
    io::Write,
    path::PathBuf,
    process::{Child, Command, Output, Stdio},
    thread,
    time::{Duration, Instant},
};

struct Install {
    name: String,
    place: Place,
    /// Чем устанавливать.
    agent: PathBuf,
}

impl Install {
    fn new(agent: &str) -> Self {
        let name = format!("homectl-test-{}", std::process::id());
        let bin = format!("{name}-bin");
        let place = Place::new(privileged(), Some(&name), Some(&bin), None).unwrap();
        let agent = built(agent);
        Self { name, place, agent }
    }

    fn command(&self, mode: &str, args: &[&str]) -> Command {
        let mut c = Command::new(&self.agent);
        c.arg(mode).args(["--service-name", &self.name]).args(args);
        c
    }

    fn call(&self, mode: &str, args: &[&str]) -> String {
        text(self.command(mode, args).output().unwrap())
    }

    /// Установка ждёт первого ответа сервера, поэтому идёт параллельно с ним.
    fn install(&self, server: &Server, args: &[&str]) -> (Peer, homectl_proto::msg::Hello) {
        let mut c = self.command("-install", args);
        let t = thread::spawn(move || c.output().unwrap());
        let r = server.welcome();
        let out = text(t.join().unwrap());
        assert!(out.contains("на связи"), "{out}");
        r
    }

    /// Кладёт `exec` без подписи и разрешает его.
    fn add_exec(&self) {
        let config = self.place.data.join("config.json");
        let mut c: Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
        assert_eq!(c.get("enroll_token"), None);
        c["allow_unsigned_modules"] = json!(true);
        fs::write(&config, c.to_string()).unwrap();
        let module = self.place.program.join("modules").join("exec");
        fs::create_dir_all(&module).unwrap();
        let exec = built("exec");
        let bytes = fs::read(&exec).unwrap();
        let actions = &["run", "spawn", "shell"];
        fs::write(
            module.join("manifest.json"),
            manifest("exec", "0.1.0", &bytes, actions),
        )
        .unwrap();
        fs::copy(&exec, module.join(exec.file_name().unwrap())).unwrap();
    }

    fn assert_gone(&self) {
        let until = Instant::now() + Duration::from_secs(20);
        while self.place.program.exists() || self.place.data.exists() {
            assert!(Instant::now() < until, "остались файлы: {:?}", self.place);
            thread::sleep(Duration::from_millis(100));
        }
        while homectl_agent::service::exists(&self.place).unwrap() {
            assert!(Instant::now() < until, "остался автозапуск");
            thread::sleep(Duration::from_millis(100));
        }
    }
}

impl Drop for Install {
    fn drop(&mut self) {
        if self.place.file().exists() {
            let _ = self.command("-uninstall", &[]).output();
        }
    }
}

fn text(o: Output) -> String {
    let s = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
    let all = s(&o.stdout) + &s(&o.stderr);
    assert!(o.status.success(), "{all}");
    all
}

fn run(p: &mut Peer, id: u64, who: RunAsWire, cmd: &str) -> Finished {
    p.start_as(who, id, "exec", "run", json!({"cmd": cmd}), Some(60_000));
    p.finish(id)
}

#[cfg(unix)]
fn ordinary_user() -> String {
    let list = fs::read_to_string("/etc/passwd").unwrap();
    let mut lines = list.lines().map(|l| l.split(':').collect::<Vec<_>>());
    let user = lines.find(|f| (1000..60_000).contains(&f[2].parse().unwrap_or(0)));
    user.unwrap()[0].into()
}

#[test]
#[ignore = "ставит настоящую службу или автозапуск"]
fn install_live_and_uninstall() {
    let service = privileged();
    println!(
        "вариант: {}",
        if service {
            "служба"
        } else {
            "пользователь"
        }
    );
    let (server, i, tmp) = (Server::new(), Install::new("homectl-agent"), TempDir::new());
    let file = tmp.0.join("connect");
    fs::write(&file, server.connect_string("tok-1")).unwrap();
    let file = file.to_str().unwrap().to_owned();
    let args = ["--connect-file", &file, "--bin-name", &i.place.bin];
    #[cfg(unix)]
    let user = ordinary_user();
    #[cfg(unix)]
    let args = [&args[..], &["--run-user", &user]]
        .concat()
        .into_iter()
        .take(if service { 6 } else { 4 })
        .collect::<Vec<_>>();
    let (p, hello) = i.install(&server, &args);
    assert_eq!(hello.enroll_token.as_deref(), Some("tok-1"));
    assert_eq!(hello.privileged, service);
    println!("user_session: {}", hello.user_session);
    let key = p.key;
    let s = i.call("-status", &[]);
    println!("{s}");
    assert!(s.contains("запущен: да") && s.contains("online"), "{s}");
    if !service {
        let e = i
            .command("-uninstall", &["--connect", "x"])
            .output()
            .unwrap();
        assert!(!e.status.success());
    }

    // Повторная установка перезапускает агента и сохраняет ключ и настройки.
    i.add_exec();
    // Прежнее соединение не рвётся: старый агент успел бы переподключиться до остановки.
    let _first = p;
    let (mut p, hello) = i.install(&server, &[]);
    assert_eq!((p.key, hello.enroll_token), (key, None));
    assert_eq!(hello.modules.len(), 1);

    // От чьего имени работают действия.
    let f = run(&mut p, 1, RunAsWire::User, "whoami");
    if f.done().status == Status::Ok {
        println!("run_as=user: {}", f.text(1).trim());
    } else {
        println!("run_as=user: {}", f.error());
    }
    assert_eq!(f.done().status == Status::Ok, hello.user_session);
    #[cfg(unix)]
    if service {
        assert_eq!(f.text(1).trim(), user);
        let cmd = "id -G; id -G $(whoami); pwd; echo $HOME; grep SigBlk /proc/self/status";
        let f = run(&mut p, 2, RunAsWire::User, cmd);
        let t = f.text(1);
        println!("{t}");
        let l: Vec<_> = t.lines().collect();
        assert_eq!(l[0], l[1]);
        assert!(l[4].ends_with("0000000000000000"), "{t}");
    }
    let f = run(&mut p, 3, RunAsWire::System, "whoami");
    if service {
        println!("run_as=system: {}", f.text(1).trim());
        #[cfg(unix)]
        assert_eq!(f.text(1).trim(), "root");
    } else {
        assert_eq!(f.error(), "no_privilege");
    }

    // Установщик, запущенный задачей самого агента, отказывается: остановка убила бы и его.
    let who = if service {
        RunAsWire::System
    } else {
        RunAsWire::User
    };
    let exe = i.place.exe();
    #[cfg(unix)]
    let cmd = format!("\"{}\" -uninstall", exe.display());
    // `exec` запускает через cmd, а он программе без консоли вывод не передаёт.
    #[cfg(windows)]
    let cmd = format!(
        "powershell -NoProfile -Command \"& '{}' -uninstall | Out-Host; exit $LASTEXITCODE\"",
        exe.display()
    );
    let f = run(&mut p, 6, who, &cmd);
    assert_eq!(f.done().exit_code, Some(1), "{f:?}");
    assert!(f.text(2).contains("exec.spawn"), "{}", f.text(2));
    #[cfg(unix)]
    {
        // Как у sudo: метки в окружении нет, но родители те же.
        let cmd = format!("env -u HOMECTL_TASK_OF \"{}\" -uninstall", exe.display());
        let f = run(&mut p, 7, who, &cmd);
        assert!(f.text(2).contains("exec.spawn"), "{}", f.text(2));
    }
    assert!(homectl_agent::service::is_ours(&i.place).unwrap());
    let other = Place {
        bin: "other".into(),
        ..i.place.clone()
    };
    assert!(!homectl_agent::service::is_ours(&other).unwrap());
    #[cfg(unix)]
    if service {
        // Обычный пользователь видит, что служба есть, но не подробности.
        let mut c = Command::new("runuser");
        c.args(["-u", &user, "--"]).arg(&exe).arg("-status");
        let s = text(c.output().unwrap());
        assert!(s.contains("подробности видны только"), "{s}");
        let mut c = i.command("-install", &["--run-user", "nobody-like-this"]);
        assert!(!c.output().unwrap().status.success());
    }

    // Остановка завершает задачи, но не то, что запущено через spawn.
    let sleep = if cfg!(windows) {
        "ping -n 60 127.0.0.1"
    } else {
        "sleep 60"
    };
    let detached = json!({"cmd": sleep, "detached": true});
    p.start_as(who, 4, "exec", "spawn", detached, Some(60_000));
    p.recv();
    let pid = p.finish(4).done().result["pid"].as_u64().unwrap() as u32;
    p.start_as(who, 5, "exec", "run", json!({"cmd": sleep}), Some(60_000));
    p.recv();
    thread::sleep(Duration::from_millis(500));
    let _second = p;
    let (p, _) = i.install(&server, &[]);
    assert!(alive(pid), "exec.spawn должен пережить остановку");
    kill(pid);

    // Упавший агент возвращается сам: службу и unit перезапускает система.
    if service || cfg!(unix) {
        crash(&i);
        drop(p);
        drop(server.welcome());
    } else {
        drop(p);
    }

    // Удаление командой сервера.
    let (mut p, _) = server.welcome();
    p.task(9, "core", "uninstall", Value::Null, Some(60_000));
    assert_eq!(p.finish(9).done().status, Status::Ok);
    i.assert_gone();
    println!("core.uninstall: чисто");

    // И из консоли.
    fs::write(tmp.0.join("connect"), server.connect_string("tok-2")).unwrap();
    let (p, _) = i.install(
        &server,
        &["--connect-file", &file, "--bin-name", &i.place.bin],
    );
    assert_ne!(p.key, key);
    i.call("-uninstall", &[]);
    i.assert_gone();
    println!("-uninstall: чисто");

    // И отсоединённой задачей самого агента.
    fs::write(tmp.0.join("connect"), server.connect_string("tok-3")).unwrap();
    let args = ["--connect-file", &file, "--bin-name", &i.place.bin];
    let _first = i.install(&server, &args);
    i.add_exec();
    let (mut p, _) = i.install(&server, &[]);
    let cmd = format!("\"{}\" -uninstall", exe.display());
    let args = json!({"cmd": cmd, "detached": true});
    p.start_as(who, 1, "exec", "spawn", args, Some(60_000));
    while p.try_recv().is_some() {}
    i.assert_gone();
    println!("-uninstall через exec.spawn: чисто");
}

fn crash(i: &Install) {
    let mut c = if cfg!(windows) {
        let mut c = Command::new("taskkill");
        c.args(["/F", "/IM", &format!("{}.exe", i.place.bin)]);
        c
    } else {
        let mut c = Command::new("systemctl");
        if !privileged() {
            c.arg("--user");
        }
        c.args(["kill", "-s", "KILL", "--kill-whom=main", &i.name]);
        c
    };
    text(c.output().unwrap());
}

/// Обновление под настоящей службой или автозапуском: неудача, падение посреди испытания,
/// удача, удаление обновлённого.
#[test]
#[ignore = "ставит настоящую службу или автозапуск"]
fn update_under_autostart() {
    let (server, i) = (Server::new(), Install::new("examples/testagent"));
    let connect = server.connect_string("tok-1");
    let args = ["--connect", &connect, "--bin-name", &i.place.bin];
    let (mut p, hello) = i.install(&server, &args);
    assert_eq!(hello.agent_version, OLD);
    let next = |version: &str| {
        let (p, h) = server.welcome();
        assert_eq!(h.agent_version, version);
        p
    };

    let bad = new_version(json!({"trial": "crash"}));
    p.send(Control::UpdateOffer(offer(NEW, &bad)));
    p.serve(&bad);
    let mut p = next(OLD);
    assert_eq!(error(&mut p), ("update_failed".into(), NEW.into()));
    println!("не подошла, вернулась прежняя: да");

    let good = new_version(json!({}));
    p.send(Control::UpdateOffer(offer(NEW, &good)));
    p.serve(&good);
    let mut p = next(NEW);
    // Кто перезапустит прежнюю программу, если она упала во время испытания.
    if privileged() || cfg!(unix) {
        crash(&i);
        while p.try_recv().is_some() {}
        p = next(NEW);
    }
    // Испытание удалось: испытуемый выходит, дальше работает сама служба.
    while p.try_recv().is_some() {}
    let mut p = next(NEW);
    assert!(!i.place.new_exe().exists());
    assert!(fs::read(i.place.exe()).unwrap() == good);
    let status = i.call("-status", &[]);
    println!("обновлена: да\n{status}");
    assert!(status.contains("запущен: да"));

    p.start(9, "core", "uninstall", Value::Null, Some(60_000));
    p.finish(9);
    i.assert_gone();
    println!("удалена: да");
}

/// Запускает установщик под именем `i` и заранее отвечает на вопросы.
fn run_installer(i: &Install, file: &PathBuf, setup: &Value, answers: &str) -> Child {
    let setup: Setup = serde_json::from_value(setup.clone()).unwrap();
    // Прошлый запуск мог удалить файл не сразу.
    let until = Instant::now() + Duration::from_secs(10);
    while fs::copy(&i.agent, file).is_err() {
        assert!(Instant::now() < until, "файл занят");
        thread::sleep(Duration::from_millis(100));
    }
    let mut f = fs::OpenOptions::new().append(true).open(file).unwrap();
    f.write_all(&encode(&setup).unwrap()).unwrap();
    drop(f);
    let mut c = Command::new(file);
    // Без `--no-elevate` на экране появился бы запрос Windows.
    c.args(["--no-elevate", "--service-name", &i.name])
        .args(["--bin-name", &i.place.bin])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = c.spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(answers.as_bytes()).unwrap();
    child
}

/// Установщик одним файлом: отказ без следов, с кодом, повторный запуск, починка, без кода.
#[test]
#[ignore = "ставит настоящую службу или автозапуск"]
fn single_file_installer() {
    const INVITE: &str = "invite-that-must-not-stay";
    let (server, i, dir) = (Server::new(), Install::new("homectl-agent"), TempDir::new());
    let file = dir.0.join(format!("s{}", std::env::consts::EXE_SUFFIX));
    let original = fs::read(&i.agent).unwrap();
    let by_code = |s: &Server| json!({"e": [s.endpoint(0)]});
    let by_invite = |s: &Server| json!({"e": [s.endpoint(0)], "t": INVITE});
    // Первый вопрос без прав администратора: ставить ли только для пользователя.
    let first = if privileged() { "" } else { "д\n" };
    let output = |c: Child| {
        let o = c.wait_with_output().unwrap();
        let all = [o.stdout, o.stderr].concat();
        let text = String::from_utf8(all).unwrap();
        println!("{text}");
        assert!(!text.contains(INVITE));
        (o.status.success(), text)
    };
    // Со встроенного диска файл удаляется сам, как только программа закроется.
    let assert_file = |text: &str| {
        let gone = text.contains("сейчас удалится") || text.contains("установщика удалён");
        println!("файл удаляется: {gone}");
        let until = Instant::now() + Duration::from_secs(15);
        while gone && file.exists() {
            assert!(Instant::now() < until, "файл остался");
            thread::sleep(Duration::from_millis(100));
        }
        assert_eq!(file.exists(), !gone);
        assert!(!text.contains("Удалить файл"));
    };
    let pair = |p: &mut Peer| {
        p.send(Control::Pair(Pair {
            code: "4821".into(),
            expires_in_s: 900,
        }));
    };
    let accepted = |p: &mut Peer| {
        p.send(Control::Welcome(homectl_proto::msg::Welcome {
            proto: 1,
            server_time: 0,
        }));
    };

    let c = run_installer(&i, &file, &by_code(&server), first);
    let (mut p, _) = server.accept();
    pair(&mut p);
    p.reject("pair_denied", 0);
    let (ok, text) = output(c);
    assert!(!ok && text.contains("отклонил"));
    i.assert_gone();

    let c = run_installer(&i, &file, &by_code(&server), first);
    let (mut p, hello) = server.accept();
    assert!(hello.pair && hello.temporary && hello.enroll_token.is_none());
    pair(&mut p);
    assert!(!i.place.program.exists() && !i.place.data.exists());
    accepted(&mut p);
    let key = p.key;
    let (_agent, hello) = server.welcome();
    assert_eq!(
        (_agent.key, hello.pair, hello.enroll_token),
        (key, false, None)
    );
    assert!(!hello.temporary && hello.privileged == privileged());
    let (ok, text) = output(c);
    assert!(ok && text.contains("Готово, компьютер подключён"));
    assert_file(&text);
    assert!(fs::read(i.place.exe()).unwrap() == original);

    // Агент стоит, удалять не согласились: ничего не меняется, приглашение не тратится.
    let config = i.place.data.join("config.json");
    let before = fs::read(&config).unwrap();
    let (ok, text) = output(run_installer(&i, &file, &by_invite(&server), "н\n"));
    assert!(
        ok && text.contains("уже установлен и работает") && text.contains("Ничего не изменено")
    );
    server.assert_nobody();
    assert!(fs::read(&config).unwrap() == before);

    // Стоит, но не работает: сначала запускается, удаление предлагают потом.
    let halt = || {
        homectl_agent::service::stop(&i.place).unwrap();
        let data = homectl_agent::state::Data::peek(&i.place.data, &i.place.program);
        let until = Instant::now() + Duration::from_secs(20);
        while data.is_running().unwrap() {
            assert!(Instant::now() < until, "агент не остановился");
            thread::sleep(Duration::from_millis(50));
        }
    };
    halt();
    let c = run_installer(&i, &file, &by_invite(&server), "н\n");
    let (_agent, hello) = server.welcome();
    assert_eq!((_agent.key, hello.enroll_token), (key, None));
    let (ok, text) = output(c);
    assert!(ok && text.contains("снова работает, компьютер на связи"));
    assert!(text.find("снова работает") < text.find("Удалить программу"));
    assert!(fs::read(&config).unwrap() == before);

    // Не запускается совсем: ставится заново без вопросов, ключ и настройки целы.
    halt();
    let retry_write = |bytes: &[u8]| {
        let until = Instant::now() + Duration::from_secs(10);
        while fs::write(i.place.exe(), bytes).is_err() {
            assert!(Instant::now() < until, "программа занята");
            thread::sleep(Duration::from_millis(50));
        }
    };
    retry_write(b"junk");
    let c = run_installer(&i, &file, &by_invite(&server), "");
    let (mut p, hello) = server.accept();
    assert_eq!((p.key, hello.enroll_token), (key, None));
    assert!(hello.temporary);
    accepted(&mut p);
    let (_agent, hello) = server.welcome();
    assert_eq!((_agent.key, hello.temporary), (key, false));
    let (ok, text) = output(c);
    assert!(ok && text.contains("Запустить не удалось") && text.contains("Готово"));
    // Починка файл не тратит.
    assert!(!text.contains("(д/н)") && file.exists());
    assert!(fs::read(&config).unwrap() == before);
    assert!(fs::read(i.place.exe()).unwrap() == original);

    // Программу удалил антивирус: прежний ключ, местные запреты целы.
    let mut c: Value = serde_json::from_slice(&before).unwrap();
    c["disabled_modules"] = json!(["exec"]);
    fs::write(&config, c.to_string()).unwrap();
    let lose_program = || {
        homectl_agent::service::stop(&i.place).unwrap();
        let data = homectl_agent::state::Data::peek(&i.place.data, &i.place.program);
        let until = Instant::now() + Duration::from_secs(20);
        while data.is_running().unwrap() || fs::remove_file(i.place.exe()).is_err() {
            assert!(Instant::now() < until, "агент не остановился");
            thread::sleep(Duration::from_millis(50));
        }
    };
    let has_ban = || {
        let c: Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
        c["disabled_modules"] == json!(["exec"])
    };
    lose_program();
    let c = run_installer(&i, &file, &by_invite(&server), "");
    let (mut p, hello) = server.accept();
    assert_eq!((p.key, hello.enroll_token), (key, None));
    assert!(hello.temporary && !hello.pair);
    accepted(&mut p);
    let (_agent, hello) = server.welcome();
    assert_eq!((_agent.key, hello.temporary), (key, false));
    let (ok, text) = output(c);
    assert!(ok && text.contains("Восстанавливаю") && has_ban());

    // Первый запуск службы не удался: вторая попытка доводит установку до конца.
    #[cfg(unix)]
    if !privileged() {
        lose_program();
        let home = std::env::var("XDG_CONFIG_HOME")
            .unwrap_or_else(|_| std::env::var("HOME").unwrap() + "/.config");
        let extra = PathBuf::from(home).join(format!("systemd/user/{}.service.d", i.name));
        let flag = dir.0.join("tried");
        fs::create_dir_all(&extra).unwrap();
        let flag = flag.display();
        fs::write(
            extra.join("fail.conf"),
            format!("[Service]\nRestart=no\nExecStartPre=/bin/sh -c 'test -e {flag} || {{ touch {flag}; exit 1; }}'\n"),
        )
        .unwrap();
        let c = run_installer(&i, &file, &by_invite(&server), "д\nн\n");
        let (mut p, _) = server.accept();
        assert_eq!(p.key, key);
        accepted(&mut p);
        let r = server.welcome();
        fs::remove_dir_all(&extra).unwrap();
        assert_eq!((r.0.key, r.1.temporary), (key, false));
        let (ok, text) = output(c);
        assert!(ok && text.contains("Не удалось установить") && has_ban());
        assert!(text.contains("Готово") && !text.contains("уже установлен"));
    }

    // Машина отозвана. Без согласия ничего не меняется, с согласием новый ключ и те же запреты.
    lose_program();
    for (answers, again) in [("н\n", false), ("д\n", true)] {
        let c = run_installer(&i, &file, &by_invite(&server), answers);
        let (mut p, _) = server.accept();
        assert_eq!(p.key, key);
        p.reject("revoked", 0);
        if !again {
            let (ok, text) = output(c);
            assert!(ok && text.contains("Владелец отключил") && text.contains("Ничего"));
            assert!(!i.place.exe().exists());
            continue;
        }
        let (mut p, hello) = server.accept();
        assert_eq!(hello.enroll_token.as_deref(), Some(INVITE));
        assert_ne!(p.key, key);
        accepted(&mut p);
        let new = p.key;
        let (agent, hello) = server.welcome();
        assert_eq!((agent.key, hello.enroll_token), (new, None));
        let (ok, text) = output(c);
        assert!(ok && has_ban());
        assert_file(&text);
    }
    for root in [&i.place.program, &i.place.data] {
        for f in fs::read_dir(root).unwrap() {
            // Файл блокировки Windows читать не даёт, но он и пуст.
            let bytes = fs::read(f.unwrap().path()).unwrap_or_default();
            assert!(!bytes.windows(INVITE.len()).any(|w| w == INVITE.as_bytes()));
        }
    }

    let (ok, text) = output(run_installer(&i, &file, &by_code(&server), "д\n"));
    assert!(ok && text.contains("Программа удалена"));
    i.assert_gone();

    // Без кода на чистый компьютер.
    let server = Server::new();
    let c = run_installer(&i, &file, &by_invite(&server), first);
    let (p, hello) = server.welcome();
    assert_eq!(hello.enroll_token.as_deref(), Some(INVITE));
    let key = p.key;
    let (p, hello) = server.welcome();
    assert_eq!((p.key, hello.enroll_token), (key, None));
    let (ok, text) = output(c);
    assert!(ok);
    assert_file(&text);
    drop(p);
    // Установленная программа удаляет и саму себя.
    self::text(
        Command::new(i.place.exe())
            .arg("-uninstall")
            .output()
            .unwrap(),
    );
    i.assert_gone();
}

/// Чужую службу с занятым именем установка не трогает.
#[test]
#[ignore = "обращается к диспетчеру служб"]
fn foreign_service_name_is_refused() {
    if !privileged() {
        return;
    }
    let (name, server) = (
        if cfg!(windows) { "Spooler" } else { "dbus" },
        Server::new(),
    );
    let out = Command::new(built("homectl-agent"))
        .args(["-install", "--service-name", name])
        .args(["--connect", &server.connect_string("t")])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let e = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(e.contains("уже занято"), "{e}");
}
