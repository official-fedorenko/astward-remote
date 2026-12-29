//! Живой поток настоящим процессом. На экране личное: картинки остаются в памяти теста,
//! проверяются только размеры и порядок записей. Ввод не посылается: везде `view`.
#![cfg(windows)]

#[path = "../../../tools/test_program.rs"]
mod test_program;

use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};
use std::{
    io::{BufRead, BufReader, Write},
    process::{Child, ChildStdin, Command, Stdio},
    sync::{
        mpsc::{channel, Receiver, RecvTimeoutError},
        Mutex, MutexGuard,
    },
    time::{Duration, Instant},
};
use test_program::program;

/// Новый живой сеанс вытесняет прежний, поэтому тесты идут по одному.
static ONE: Mutex<()> = Mutex::new(());

struct Live {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: Receiver<Value>,
    rest: Vec<u8>,
}

#[derive(Debug)]
enum Got {
    Record(u8, Vec<u8>),
    Viewer(u64),
    /// `done` или `fail`.
    Last(Value),
    Nothing,
}

impl Drop for Live {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Live {
    fn start(args: Value) -> Self {
        let mut child = Command::new(program("screen"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let (tx, lines) = channel();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        std::thread::spawn(move || {
            for line in stdout.lines().map_while(Result::ok) {
                let _ = tx.send(serde_json::from_str(&line).unwrap());
            }
        });
        let mut live = Self {
            stdin: child.stdin.take(),
            child,
            lines,
            rest: Vec::new(),
        };
        live.line(
            json!({"t": "start", "api": 1, "id": 1, "action": "view", "args": args,
                         "run_as": "user"}),
        );
        live
    }

    fn line(&mut self, v: Value) {
        let _ = writeln!(self.stdin.as_mut().unwrap(), "{v}");
    }

    fn viewer(&mut self, id: u64) {
        self.line(json!({"t": "event", "name": "viewer", "data": {"id": id}}));
    }

    fn bytes(&mut self, b: &[u8]) {
        self.line(json!({"t": "data", "b64": STANDARD.encode(b)}));
    }

    fn ack(&mut self, number: u32) {
        let mut b = vec![5, 0, 0, 0, 1];
        b.extend(number.to_le_bytes());
        self.bytes(&b);
    }

    fn next(&mut self, wait: Duration) -> Got {
        let until = Instant::now() + wait;
        loop {
            if let Some(len) = self.rest.first_chunk::<4>() {
                let len = u32::from_le_bytes(*len) as usize;
                assert!((1..=2 * 1024 * 1024).contains(&len));
                if self.rest.len() >= 4 + len {
                    let r: Vec<u8> = self.rest.drain(..4 + len).skip(4).collect();
                    return Got::Record(r[0], r[1..].to_vec());
                }
            }
            let left = until.saturating_duration_since(Instant::now());
            let v = match self.lines.recv_timeout(left) {
                Ok(v) => v,
                Err(RecvTimeoutError::Timeout) => return Got::Nothing,
                Err(e) => panic!("модуль закончился без итога: {e}"),
            };
            match v["t"].as_str().unwrap() {
                "data" => {
                    assert_eq!(v["stream"], 4);
                    let part = STANDARD.decode(v["b64"].as_str().unwrap()).unwrap();
                    self.rest.extend(part);
                }
                "event" => {
                    assert_eq!(v["name"], "viewer");
                    // Ответ стоит на границе записей.
                    assert!(self.rest.is_empty());
                    return Got::Viewer(v["data"]["id"].as_u64().unwrap());
                }
                _ => return Got::Last(v),
            }
        }
    }

    /// Следующая запись этого вида; прочие, кроме `frame`, пропускаются.
    fn record(&mut self, kind: u8) -> Vec<u8> {
        loop {
            match self.next(Duration::from_secs(5)) {
                Got::Record(k, body) if k == kind => return body,
                Got::Record(k, _) => assert_ne!(k, 2, "лишний кадр"),
                other => panic!("вместо записи {kind}: {other:?}"),
            }
        }
    }

    /// Ближайший `hello`; кадры прежнего вида пропускаются.
    fn hello(&mut self) -> Value {
        loop {
            match self.next(Duration::from_secs(5)) {
                Got::Record(1, body) => return serde_json::from_slice(&body).unwrap(),
                Got::Record(..) => {}
                other => panic!("{other:?}"),
            }
        }
    }

    fn last(&mut self) -> Value {
        loop {
            match self.next(Duration::from_secs(10)) {
                Got::Last(v) => return v,
                Got::Nothing => panic!("нет итога"),
                _ => {}
            }
        }
    }

    /// Кадр со всеми плитками, которые идут сразу за ним.
    fn frame(&mut self) -> Frame {
        let head = self.record(2);
        let mut frame = Frame {
            number: u32(&head, 0),
            width: u16(&head, 8),
            height: u16(&head, 10),
            whole: head[12] == 1,
            tiles: Vec::new(),
        };
        assert_eq!(head.len(), 15);
        for _ in 0..u16(&head, 13) {
            let Got::Record(3, t) = self.next(Duration::from_secs(5)) else {
                panic!("плитки не подряд");
            };
            assert_eq!(u32(&t, 0), frame.number);
            let [x, y, width, height] = [4, 6, 8, 10].map(|i| u16(&t, i));
            assert!(x + width <= frame.width && y + height <= frame.height);
            assert!(width > 0 && (1..=256).contains(&height));
            let (w, h, full_colour) = sides(&t[12..]);
            assert_eq!((w, h), (width, height));
            frame.tiles.push((width * height, full_colour));
        }
        frame
    }

    fn quiet(&mut self, time: Duration) {
        let until = Instant::now() + time;
        while Instant::now() < until {
            match self.next(until.saturating_duration_since(Instant::now())) {
                // Курсор и состояние идут и без кадров.
                Got::Record(5..=7, _) | Got::Nothing => {}
                _ => panic!("кадр без подтверждения"),
            }
        }
    }
}

struct Frame {
    number: u32,
    width: u32,
    height: u32,
    whole: bool,
    /// Площадь и полный ли цвет.
    tiles: Vec<(u32, bool)>,
}

impl Frame {
    fn area(&self) -> u32 {
        self.tiles.iter().map(|t| t.0).sum()
    }
}

fn u16(b: &[u8], at: usize) -> u32 {
    u16::from_le_bytes([b[at], b[at + 1]]).into()
}

fn u32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}

/// Стороны из SOF0 и признак 4:4:4.
fn sides(jpeg: &[u8]) -> (u32, u32, bool) {
    assert_eq!(jpeg[..3], [0xff, 0xd8, 0xff]);
    assert_eq!(jpeg[jpeg.len() - 2..], [0xff, 0xd9]);
    let mut at = 2;
    while jpeg[at + 1] != 0xc0 {
        at += 2 + u16::from_be_bytes([jpeg[at + 2], jpeg[at + 3]]) as usize;
    }
    let side = |i: usize| u16::from_be_bytes([jpeg[at + i], jpeg[at + i + 1]]).into();
    (side(7), side(5), jpeg[at + 11] == 0x11)
}

fn alone() -> MutexGuard<'static, ()> {
    ONE.lock().unwrap_or_else(|e| e.into_inner())
}

/// `None`: экрана сейчас нет или он занят, и проверять нечего.
fn greeted(args: Value) -> Option<(Live, Value)> {
    let mut live = Live::start(args);
    // Без вкладки модуль молчит.
    match live.next(Duration::from_millis(700)) {
        Got::Nothing => {}
        Got::Last(v) => {
            let code = v["code"].as_str().unwrap().to_owned();
            let known = ["no_user_session", "no_display", "stopped_by_user"];
            assert!(known.contains(&code.as_str()), "{v}");
            eprintln!("экран недоступен ({code}), поток не проверен");
            return None;
        }
        other => panic!("до вкладки пришло {other:?}"),
    }
    live.viewer(5);
    let Got::Viewer(5) = live.next(Duration::from_secs(5)) else {
        panic!("нет ответа viewer");
    };
    let hello: Value = serde_json::from_slice(&live.record(1)).unwrap();
    let state = live.record(7);
    if state[0] == 1 || state[0] == 2 {
        eprintln!("экран заблокирован, кадры не проверены");
        return None;
    }
    Some((live, hello))
}

#[test]
fn whole_session() {
    let _one = alone();
    let Some((mut live, hello)) = greeted(json!({"codecs": "h264,jpeg"})) else {
        return;
    };
    assert_eq!((&hello["v"], &hello["codec"]), (&json!(1), &json!("jpeg")));
    assert_eq!(hello["control"], false);
    let shown = &hello["display"];
    let all = hello["displays"].as_array().unwrap();
    assert!(all
        .iter()
        .any(|d| d["display"] == *shown && d["primary"] == true));

    let first = live.frame();
    assert!(first.whole);
    assert_eq!(
        (hello["width"].as_u64(), hello["height"].as_u64()),
        (Some(first.width.into()), Some(first.height.into()))
    );
    assert_eq!(first.area(), first.width * first.height);

    // Дальше без подтверждения: не больше ещё одного кадра, если на экране что-то движется.
    let mut number = first.number;
    let until = Instant::now() + Duration::from_secs(2);
    while Instant::now() < until {
        match live.next(until.saturating_duration_since(Instant::now())) {
            Got::Record(2, head) => {
                number += 1;
                assert_eq!(u32(&head, 0), number);
                assert!(number <= first.number + 1, "поток не остановился");
            }
            Got::Record(..) | Got::Nothing => {}
            other => panic!("{other:?}"),
        }
    }
    live.ack(number);

    // Покой: то, что не меняется, досылается чётко.
    let until = Instant::now() + Duration::from_secs(10);
    let mut sharp = 0;
    while sharp == 0 {
        assert!(Instant::now() < until, "чёткие плитки не пришли");
        let f = live.frame();
        assert!(!f.whole);
        sharp += f.tiles.iter().filter(|t| t.1).count();
        live.ack(f.number);
    }

    // Вкладка ушла, не подтвердив ни одного из последних кадров и не дописав записи: ответ и тишина.
    let number = shown.as_u64().unwrap() as u8;
    for _ in 0..7 {
        live.bytes(&[4, 0, 0, 0, 8, number, 0, 0x10]);
        std::thread::sleep(Duration::from_millis(200));
    }
    live.bytes(&[5, 0, 0]);
    live.viewer(0);
    loop {
        match live.next(Duration::from_secs(5)) {
            Got::Viewer(0) => break,
            Got::Record(..) => {}
            other => panic!("{other:?}"),
        }
    }
    assert!(matches!(live.next(Duration::from_secs(1)), Got::Nothing));

    // Новая начинает с целого.
    live.viewer(6);
    assert!(matches!(live.next(Duration::from_secs(5)), Got::Viewer(6)));
    live.record(1);
    let f = live.frame();
    assert!(f.whole && f.area() == f.width * f.height);
    live.ack(f.number);

    // Другой размер: снова `hello` и кадр целиком. Несуществующий монитор пропускается.
    live.bytes(&[
        4, 0, 0, 0, 8, 200, 0x80, 0x02, 4, 0, 0, 0, 8, number, 0x20, 0x03,
    ]);
    let hello = live.hello();
    assert_eq!(
        hello["width"].as_u64().max(hello["height"].as_u64()),
        Some(800)
    );
    let f = live.frame();
    assert!(f.whole && f.area() == f.width * f.height && f.width.max(f.height) == 800);
    live.ack(f.number);

    // Каждый монитор показывается целиком.
    for d in all {
        let number = d["display"].as_u64().unwrap() as u8;
        live.bytes(&[4, 0, 0, 0, 8, number, 0, 0x10]);
        let hello = live.hello();
        assert_eq!(hello["display"], d["display"]);
        assert_eq!(hello["width"], d["width"]);
        let f = live.frame();
        assert!(f.whole && f.area() == f.width * f.height);
        live.ack(f.number);
    }

    // Скрытая вкладка.
    live.bytes(&[2, 0, 0, 0, 9, 1]);
    std::thread::sleep(Duration::from_millis(300));
    while !matches!(live.next(Duration::ZERO), Got::Nothing) {}
    live.quiet(Duration::from_secs(1));

    // Агент ушёл.
    live.stdin = None;
    let last = live.last();
    assert_eq!(
        (&last["t"], &last["exit_code"]),
        (&json!("done"), &json!(0))
    );
}

/// Полоска этого модуля.
fn badge(live: &Live) -> Option<windows::Win32::Foundation::HWND> {
    use windows::{
        core::w,
        Win32::UI::WindowsAndMessaging::{
            FindWindowExW, GetWindowThreadProcessId, IsWindowVisible,
        },
    };
    let mut after = None;
    loop {
        // SAFETY: строка постоянная, указатель на локальную переменную.
        unsafe {
            let found = FindWindowExW(None, after, w!("homectl-screen-live"), None).ok()?;
            let mut process = 0;
            GetWindowThreadProcessId(found, Some(&mut process));
            if process == live.child.id() {
                return IsWindowVisible(found).as_bool().then_some(found);
            }
            after = Some(found);
        }
    }
}

/// Закрытая полоска возвращается один раз, потом сеанс заканчивается.
#[test]
fn no_badge_no_session() {
    use windows::Win32::{
        Foundation::{LPARAM, WPARAM},
        UI::WindowsAndMessaging::{PostMessageW, WM_CLOSE},
    };
    let _one = alone();
    let Some((mut live, _)) = greeted(json!({})) else {
        return;
    };
    let close = |window| {
        // SAFETY: окно своего же дочернего процесса.
        unsafe { PostMessageW(Some(window), WM_CLOSE, WPARAM(0), LPARAM(0)) }.unwrap();
    };
    let first = badge(&live).expect("нет полоски");
    close(first);
    let until = Instant::now() + Duration::from_secs(5);
    let second = loop {
        assert!(Instant::now() < until, "полоска не вернулась");
        // Идут кадры и курсор, но не конец задачи.
        let got = live.next(Duration::from_millis(50));
        assert!(!matches!(got, Got::Last(_)), "{got:?}");
        match badge(&live) {
            Some(w) if w != first => break w,
            _ => {}
        }
    };
    close(second);
    assert_eq!(live.last()["code"], "internal");
}

#[test]
fn bad_record_ends_task() {
    let _one = alone();
    // Подтверждён кадр, которого не было; незнакомый вид.
    for bytes in [&[5, 0, 0, 0, 1, 9, 9, 9, 9][..], &[1, 0, 0, 0, 99]] {
        let Some((mut live, _)) = greeted(json!({})) else {
            return;
        };
        live.bytes(bytes);
        assert_eq!(live.last()["code"], "bad_args");
    }
}

#[test]
fn newer_session_replaces() {
    let _one = alone();
    let Some((mut old, _)) = greeted(json!({})) else {
        return;
    };
    let Some((mut new, _)) = greeted(json!({})) else {
        return;
    };
    assert_eq!(old.last()["code"], "replaced");
    assert!(new.frame().whole);
}

#[test]
fn refusals() {
    let _one = alone();
    for (args, code) in [
        (json!({"max_side": 199}), "bad_args"),
        (json!({"max_side": 4097}), "bad_args"),
        (json!({"display": -1}), "bad_args"),
        (json!({"codecs": 1}), "bad_args"),
        (json!({"display": 1000}), "no_display"),
    ] {
        let last = Live::start(args.clone()).last();
        let skip = ["no_user_session", "stopped_by_user"];
        if !skip.contains(&last["code"].as_str().unwrap()) {
            assert_eq!(last["code"], code, "{args}");
        }
    }
}

#[path = "common/moving.rs"]
mod moving;

fn processor(child: &Child) -> Duration {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::{
        Foundation::{FILETIME, HANDLE},
        System::Threading::GetProcessTimes,
    };
    let mut t = [FILETIME::default(); 4];
    let [a, b, kernel, user] = &mut t;
    // SAFETY: описатель живого процесса, указатели на локальные переменные.
    unsafe { GetProcessTimes(HANDLE(child.as_raw_handle()), a, b, kernel, user) }.unwrap();
    let ticks = |t: &FILETIME| u64::from(t.dwHighDateTime) << 32 | u64::from(t.dwLowDateTime);
    Duration::from_nanos((ticks(&t[2]) + ticks(&t[3])) * 100)
}

/// Движение: частота, остановка без подтверждений и сколько это стоит.
#[test]
#[ignore = "показывает своё окно на 15 секунд"]
fn motion() {
    let _one = alone();
    let _moving = moving::Moving::show();
    for max_side in [1920, 1280] {
        let Some((mut live, _)) = greeted(json!({"max_side": max_side})) else {
            return;
        };
        let mut sharp = 0;
        for round in [0, 120] {
            // Подтверждения с задержкой: `round` мс после прихода кадра.
            let (begin, before) = (Instant::now(), processor(&live.child));
            let mut due: Vec<(Instant, u32)> = Vec::new();
            let (mut frames, mut bytes, mut late) = (0, 0, 0);
            while begin.elapsed() < Duration::from_secs(3) {
                let wait = due.first().map_or(Duration::from_millis(50), |d| {
                    d.0.saturating_duration_since(Instant::now())
                });
                if let Got::Record(kind, body) = live.next(wait) {
                    bytes += body.len();
                    if kind == 3 && sides(&body[12..]).2 {
                        sharp += u16(&body, 8) * u16(&body, 10);
                    }
                    if kind == 2 {
                        frames += 1;
                        let at = Instant::now() + Duration::from_millis(round);
                        due.push((at, u32(&body, 0)));
                        late = late.max(due.len());
                    }
                }
                while due.first().is_some_and(|d| d.0 <= Instant::now()) {
                    live.ack(due.remove(0).1);
                }
            }
            let used = processor(&live.child) - before;
            println!(
                "сторона {max_side}, круг {round} мс: {} к/с, {} КБ на кадр, процессор {:.0} %, \
                 неподтверждённых до {late}, чётко {sharp} точек",
                frames / 3,
                bytes / frames.max(1) / 1024,
                used.as_secs_f64() / begin.elapsed().as_secs_f64() * 100.0
            );
            assert!(frames >= 30 && late <= 6);
        }
        // Подтверждений нет: поток встаёт.
        let until = Instant::now() + Duration::from_millis(1500);
        while Instant::now() < until {
            live.next(Duration::from_millis(50));
        }
        live.quiet(Duration::from_secs(1));
        // Рядом с движением остальной экран всё равно досылается чётко.
        assert!(sharp > 0);
    }
}
