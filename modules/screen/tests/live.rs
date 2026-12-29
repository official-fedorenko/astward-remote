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
        Self::run(Command::new(program("screen")), args)
    }

    fn run(mut program: Command, args: Value) -> Self {
        let mut child = program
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

    /// Кадр со всеми плитками или видео, которые идут сразу за ним.
    fn frame(&mut self) -> Frame {
        let head = self.record(2);
        let mut frame = Frame {
            number: u32(&head, 0),
            width: u16(&head, 8),
            height: u16(&head, 10),
            whole: head[12] == 1,
            tiles: Vec::new(),
            video: None,
        };
        assert_eq!(head.len(), 15);
        if head[12] == 2 {
            assert_eq!(u16(&head, 13), 0);
            let Got::Record(4, v) = self.next(Duration::from_secs(5)) else {
                panic!("видео не сразу за кадром");
            };
            assert_eq!(u32(&v, 0), frame.number);
            frame.video = Some(video(&v, frame.width, frame.height));
            return frame;
        }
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
    video: Option<Video>,
}

struct Video {
    key: bool,
    area: u32,
    bytes: usize,
}

impl Frame {
    fn area(&self) -> u32 {
        self.tiles.iter().map(|t| t.0).sum()
    }
}

/// Запись `video` с проверкой областей и блоков H.264.
fn video(v: &[u8], width: u32, height: u32) -> Video {
    assert!(v[4] <= 1);
    let (key, count) = (v[4] == 1, u16(v, 5) as usize);
    assert!((1..=64).contains(&count));
    let mut area = 0;
    for at in (0..count).map(|i| 7 + i * 8) {
        let [x, y, w, h] = [0, 2, 4, 6].map(|i| u16(v, at + i));
        assert!(w > 0 && h > 0 && x + w <= width && y + h <= height);
        area += w * h;
    }
    let h264 = &v[7 + count * 8..];
    let starts = h264
        .windows(4)
        .enumerate()
        .filter(|(_, w)| *w == [0, 0, 0, 1]);
    let kinds: Vec<_> = starts.map(|(i, _)| h264[i + 4] & 31).collect();
    match key {
        true => {
            assert_eq!(kinds[..3], [7, 8, 5]);
            assert_eq!(h264[4..7], [0x67, 66, 0xe0]);
        }
        false => assert!(kinds.iter().all(|k| *k == 1) && !kinds.is_empty()),
    }
    Video {
        key,
        area,
        bytes: h264.len(),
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
    welcomed(Live::start(args))
}

fn welcomed(mut live: Live) -> Option<(Live, Value)> {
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
    assert_eq!((&hello["v"], &hello["codec"]), (&json!(1), &json!("h264")));
    assert!(hello["avc"].as_str().unwrap().starts_with("avc1.42E0"));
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

#[link(name = "kernel32")]
extern "system" {
    fn K32EnumProcessModules(
        process: *mut std::ffi::c_void,
        modules: *mut usize,
        bytes: u32,
        needed: *mut u32,
    ) -> i32;
    fn K32GetModuleFileNameExW(
        process: *mut std::ffi::c_void,
        module: usize,
        name: *mut u16,
        len: u32,
    ) -> u32;
    fn K32GetProcessMemoryInfo(
        process: *mut std::ffi::c_void,
        info: *mut [usize; 9],
        bytes: u32,
    ) -> i32;
}

/// Рабочий набор и выделенная память, МБ.
fn memory(child: &Child) -> [usize; 2] {
    use std::os::windows::io::AsRawHandle;
    // `PROCESS_MEMORY_COUNTERS`: два u32 и восемь размеров.
    let mut info = [0; 9];
    // SAFETY: описатель живого процесса, размер структуры верный.
    unsafe { K32GetProcessMemoryInfo(child.as_raw_handle(), &mut info, 72) };
    [info[2], info[7]].map(|b| b >> 20)
}

/// Библиотеки, загруженные программой сейчас.
fn modules(child: &Child) -> Vec<String> {
    use std::os::windows::io::AsRawHandle;
    let (process, mut all, mut needed) = (child.as_raw_handle(), [0usize; 1024], 0);
    // SAFETY: описатель живого процесса, размеры буферов верные.
    unsafe {
        let ok = K32EnumProcessModules(process, all.as_mut_ptr(), 8192, &mut needed);
        assert!(ok != 0);
        let name = |module: &usize| {
            let mut name = [0; 1024];
            let len = K32GetModuleFileNameExW(process, *module, name.as_mut_ptr(), 1024);
            String::from_utf16_lossy(&name[..len as usize]).to_lowercase()
        };
        all[..needed as usize / 8].iter().map(name).collect()
    }
}

/// Кодер в настоящей программе: библиотеки берутся из Windows и от производителя
/// видеокарты, а подложенные рядом с программой и в текущий каталог не загружаются.
#[test]
fn video_with_planted_libraries() {
    struct Dir(std::path::PathBuf);
    impl Drop for Dir {
        fn drop(&mut self) {
            for _ in 0..50 {
                if std::fs::remove_dir_all(&self.0).is_ok() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
    let _one = alone();
    let dir = Dir(std::env::temp_dir().join(format!("homectl-video-{}", std::process::id())));
    std::fs::create_dir_all(&dir.0).unwrap();
    let own = dir.0.join("screen.exe");
    std::fs::copy(program("screen"), &own).unwrap();
    let system = std::path::Path::new(r"C:\Windows\System32");
    let mut planted = 0;
    for name in [
        "mfplat",
        "mf",
        "mfh264enc",
        "rtworkq",
        "mfperfhelper",
        "nvencodeapi64",
        "nvcuda",
        "nvapi64",
        "amfrt64",
        "libmfxhw64",
        "d3d11",
        "d3d9",
        "dxgi",
        "dxcore",
        "cfgmgr32",
        "version",
        "winmm",
        "msvcp140",
        "windowscodecs",
        "powrprof",
    ] {
        let name = format!("{name}.dll");
        planted += u32::from(std::fs::copy(system.join(&name), dir.0.join(&name)).is_ok());
    }
    assert!(planted > 8);

    let mut command = Command::new(&own);
    command.current_dir(&dir.0);
    let live = Live::run(command, json!({"codecs": "h264,jpeg"}));
    let Some((mut live, _)) = welcomed(live) else {
        return;
    };
    let first = live.frame();
    assert!(first.whole);
    live.ack(first.number);
    // Ключевой кадр нужен и на неподвижном экране, пусть кодер ещё не создан.
    live.bytes(&[2, 0, 0, 0, 10, 1]);
    let until = Instant::now() + Duration::from_secs(12);
    let key = loop {
        assert!(Instant::now() < until, "видео не пришло");
        let f = live.frame();
        live.ack(f.number);
        if let Some(v) = f.video {
            assert!(v.key && v.area == f.width * f.height && v.bytes > 100);
            break f.number;
        }
    };
    let loaded = modules(&live.child);
    let here = dir.0.file_name().unwrap().to_str().unwrap().to_lowercase();
    let near: Vec<_> = loaded.iter().filter(|m| m.contains(&here)).collect();
    assert!(
        near.len() == 1 && near[0].ends_with("screen.exe"),
        "{near:?}"
    );
    assert!(loaded.iter().any(|m| m.ends_with(r"\system32\mfplat.dll")));
    let known = [r"c:\windows\", r"c:\program files", r"c:\programdata\"];
    for m in loaded.iter().filter(|m| !m.contains(&here)) {
        assert!(known.iter().any(|k| m.starts_with(k)), "{m}");
    }
    let driver = loaded.iter().filter(|m| m.contains("driverstore"));
    println!(
        "видео в кадре {key}, из DriverStore: {:#?}",
        driver.collect::<Vec<_>>()
    );

    // Браузер отказался от видео: `hello` и кадр целиком плитками.
    live.bytes(&[2, 0, 0, 0, 10, 0]);
    let hello = live.hello();
    assert!(hello["codec"] == "jpeg" && hello["avc"].is_null());
    let f = live.frame();
    assert!(f.whole && f.area() == f.width * f.height);
    // Просьба, которая разминулась с `hello`, ничего не ломает.
    live.bytes(&[2, 0, 0, 0, 10, 1]);
    live.ack(f.number);
    live.stdin = None;
    assert_eq!(live.last()["t"], "done");
}

/// Невидимое окно значка этого модуля.
fn badge(live: &Live) -> Option<windows::Win32::Foundation::HWND> {
    use windows::{
        core::w,
        Win32::UI::WindowsAndMessaging::{FindWindowExW, GetWindowThreadProcessId},
    };
    let mut after = None;
    loop {
        // SAFETY: строка постоянная, указатель на локальную переменную.
        unsafe {
            let found = FindWindowExW(None, after, w!("homectl-screen-live"), None).ok()?;
            let mut process = 0;
            GetWindowThreadProcessId(found, Some(&mut process));
            if process == live.child.id() {
                return Some(found);
            }
            after = Some(found);
        }
    }
}

/// Закрытый значок возвращается один раз, потом сеанс заканчивается.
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
    let first = badge(&live).expect("нет значка");
    close(first);
    let until = Instant::now() + Duration::from_secs(5);
    let second = loop {
        assert!(Instant::now() < until, "значок не вернулся");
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
    for (codec, max_side) in [("jpeg", 1920), ("h264", 1920), ("h264", 1280)] {
        let args = json!({"max_side": max_side, "codecs": codec});
        let Some((mut live, _)) = greeted(args) else {
            return;
        };
        let mut sharp = 0;
        for round in [0, 120] {
            // Подтверждения с задержкой: `round` мс после прихода кадра.
            let (begin, before) = (Instant::now(), processor(&live.child));
            let mut due: Vec<(Instant, u32)> = Vec::new();
            let (mut frames, mut bytes, mut late, mut videos) = (0, 0, 0, 0);
            while begin.elapsed() < Duration::from_secs(3) {
                let wait = due.first().map_or(Duration::from_millis(50), |d| {
                    d.0.saturating_duration_since(Instant::now())
                });
                if let Got::Record(kind, body) = live.next(wait) {
                    bytes += body.len();
                    videos += u32::from(kind == 4);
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
                "{codec}, сторона {max_side}, круг {round} мс: {} к/с (видео {}), {} КБ на кадр, процессор {:.0} %, \
                 неподтверждённых до {late}, чётко {sharp} точек, память {:?} МБ",
                frames / 3,
                videos / 3,
                bytes / frames.max(1) / 1024,
                used.as_secs_f64() / begin.elapsed().as_secs_f64() * 100.0,
                memory(&live.child),
            );
            assert!(frames >= 30 && late <= 6);
            assert_eq!(videos > 0, codec == "h264");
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
