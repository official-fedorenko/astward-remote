//! Живой поток: этот поток разбирает вход, второй снимает и пишет. Пишет только он: кадр и
//! его плитки идут подряд, а запись может надолго встать, пока сеть занята.

use crate::{
    badge::{self, Badge},
    capture, cursor, desktop,
    dxgi::{Duplicate, Refused},
    flow::{Flow, FPS},
    gdi::Grabber,
    geometry, h264,
    input::Injector,
    jpeg, stopped_by_user,
    tiles::{differ, Cells, Shrinker, SHARP_BESIDE, SHARP_CELLS},
    types::{Desktop, Display, Image, Rect},
    video::{self, Offer, Video},
    wire::{self, Parser, Record},
};
use homectl_module_sdk::{json, Done, Fail, Input, Inputs, Out, Task, Value, MAX_DATA};
use std::{
    sync::{Arc, Condvar, Mutex, MutexGuard},
    time::{Duration, Instant},
};
use windows::{
    core::w,
    Win32::{
        Foundation::{CloseHandle, FILETIME, HANDLE, WAIT_ABANDONED, WAIT_OBJECT_0},
        System::Threading::{
            CreateEventW, CreateMutexW, GetCurrentProcess, GetProcessTimes, ReleaseMutex,
            ResetEvent, SetEvent, WaitForSingleObject,
        },
    },
};

const STREAM: u8 = 4;
const POLL: Duration = Duration::from_millis(250);
const CURSOR: Duration = Duration::from_millis(33);
const FRAME: Duration = Duration::from_millis(1000 / FPS as u64);
/// Агент закрывает задачу, молчавшую 30 минут.
const REMIND: Duration = Duration::from_secs(60);
/// Столько захват простаивает, прежде чем видеокарта отпущена.
const RELEASE: Duration = Duration::from_secs(10);
const RETRY: Duration = Duration::from_millis(500);
const QUALITY: u8 = 60;
const SHARP: u8 = 90;
/// При движении чёткая картинка досылается с каждым таким кадром видео: чаще она отняла бы
/// у него канал.
const SHARP_EVERY: u32 = 3;

pub fn run(task: &Task, inputs: Inputs, out: &Out, control: bool) -> Result<Done, Fail> {
    let (display, max_side, h264) = arguments(&task.args)?;
    let displays = capture::displays()?;
    let selected = match display {
        None => primary(&displays),
        Some(n) => displays
            .iter()
            .find(|d| u64::from(d.number) == n)
            .cloned()
            .ok_or_else(|| Fail::new("no_display", format!("монитора {n} нет")))?,
    };
    let turn = Turn::take(&inputs)?;
    let shared = Arc::new(Shared::new(control, displays, selected, max_side));
    let (theirs, to) = (shared.clone(), out.clone());
    std::thread::spawn(move || {
        let coders: Option<video::Open> = h264.then_some(h264::open);
        let failed = Writer::new(&theirs, to, coders).run().err();
        let mut s = theirs.lock();
        (s.ended, s.failed) = (true, failed);
        theirs.changed.notify_all();
    });
    let mut reader = Reader {
        shared: &shared,
        inputs,
        turn,
        injector: Injector::new(),
        badge: None,
        revived: false,
        parser: Parser::default(),
        control,
        active: Instant::now(),
    };
    let result = reader.run();
    // Клавиши, значок и очередь отпускаются сразу: запись итога может ждать сеть.
    drop(reader);
    let mut s = shared.lock();
    s.quit = true;
    shared.changed.notify_all();
    // Второй поток может стоять на записи; тогда его оборвёт выход из программы.
    let until = Instant::now() + RETRY;
    while !s.ended && Instant::now() < until {
        s = shared.wait(s, until);
    }
    result
}

/// Монитор, предел стороны, показывает ли браузер H.264.
fn arguments(args: &Value) -> Result<(Option<u64>, u32, bool), Fail> {
    let int = |name: &str| match args.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v.as_u64().map(Some).ok_or_else(|| Fail::bad_args(name)),
    };
    let h264 = match args.get("codecs") {
        None | Some(Value::Null) => false,
        Some(Value::String(all)) => all.split(',').any(|c| c.trim() == "h264"),
        Some(_) => return Err(Fail::bad_args("codecs")),
    };
    let side = int("max_side")?.unwrap_or(1920);
    if !wire::side_ok(side) {
        return Err(Fail::bad_args("max_side: от 200 до 4096"));
    }
    Ok((int("display")?, side as u32, h264))
}

/// `all` не пуст: иначе `displays` вернула бы ошибку.
fn primary(all: &[Display]) -> Display {
    all.iter().find(|d| d.primary).unwrap_or(&all[0]).clone()
}

struct Shared {
    state: Mutex<State>,
    changed: Condvar,
}

struct State {
    /// 0: вкладки нет.
    viewer: u64,
    /// Растёт с каждой вкладкой.
    arrivals: u64,
    control: bool,
    displays: Vec<Display>,
    selected: Display,
    max_side: u32,
    /// Растёт, когда нужен новый `hello`.
    layout: u64,
    paused: bool,
    desk: Desktop,
    elevated: bool,
    flow: Flow,
    /// Последняя просьба браузера о видео.
    video: Option<bool>,
    quit: bool,
    ended: bool,
    failed: Option<Fail>,
}

impl Shared {
    fn new(control: bool, displays: Vec<Display>, selected: Display, max_side: u32) -> Self {
        Self {
            state: Mutex::new(State {
                viewer: 0,
                arrivals: 0,
                control,
                displays,
                selected,
                max_side,
                layout: 0,
                paused: false,
                desk: desktop::state(),
                elevated: false,
                flow: Flow::default(),
                video: None,
                quit: false,
                ended: false,
                failed: None,
            }),
            changed: Condvar::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn wait<'a>(&self, s: MutexGuard<'a, State>, until: Instant) -> MutexGuard<'a, State> {
        let left = until.saturating_duration_since(Instant::now());
        let r = self.changed.wait_timeout(s, left);
        r.unwrap_or_else(|e| e.into_inner()).0
    }
}

/// Один живой сеанс на сеанс Windows. Новый просит старый уйти.
struct Turn {
    mutex: HANDLE,
    leave: HANDLE,
}

impl Turn {
    fn take(inputs: &Inputs) -> Result<Self, Fail> {
        // SAFETY: имена статические, описатели закрывает `Drop`.
        let turn = unsafe {
            let mutex = CreateMutexW(None, false, w!("Local\\homectl-screen-live"));
            let mutex = mutex.map_err(|e| capture::failed("CreateMutex", &e))?;
            match CreateEventW(None, false, false, w!("Local\\homectl-screen-leave")) {
                Ok(leave) => Self { mutex, leave },
                Err(e) => {
                    let _ = CloseHandle(mutex);
                    return Err(capture::failed("CreateEvent", &e));
                }
            }
        };
        let until = Instant::now() + Duration::from_secs(5);
        loop {
            // Просьба повторяется: первую мог забрать другой такой же новичок.
            // SAFETY: описатели свои и открытые.
            let got = unsafe {
                let _ = SetEvent(turn.leave);
                WaitForSingleObject(turn.mutex, 200)
            };
            if got == WAIT_OBJECT_0 || got == WAIT_ABANDONED {
                // SAFETY: то же. Своя просьба к нам не относится.
                let _ = unsafe { ResetEvent(turn.leave) };
                return Ok(turn);
            }
            if inputs.cancelled() || Instant::now() > until {
                return Err(Fail::internal("прежний живой сеанс не закончился"));
            }
        }
    }

    fn asked_to_leave(&self) -> bool {
        // SAFETY: описатель свой и открытый.
        unsafe { WaitForSingleObject(self.leave, 0) == WAIT_OBJECT_0 }
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        // SAFETY: описатели свои; чужой мьютекс ReleaseMutex не отпустит.
        unsafe {
            let _ = ReleaseMutex(self.mutex);
            let _ = CloseHandle(self.mutex);
            let _ = CloseHandle(self.leave);
        }
    }
}

struct Reader<'a> {
    shared: &'a Shared,
    inputs: Inputs,
    // Порядок полей: клавиши отпускаются раньше, чем начнёт следующий сеанс.
    injector: Injector,
    badge: Option<Badge>,
    /// Пропавший значок создаётся заново один раз за сеанс.
    revived: bool,
    turn: Turn,
    parser: Parser,
    control: bool,
    active: Instant,
}

impl Reader<'_> {
    fn run(&mut self) -> Result<Done, Fail> {
        let mut poll = Instant::now();
        loop {
            let now = Instant::now();
            if now >= poll {
                self.check()?;
                poll = now + POLL;
            }
            match self
                .inputs
                .recv_timeout(poll.saturating_duration_since(now))
            {
                Some(Input::Cancel) => return Ok(Done::code(0)),
                Some(Input::Data(bytes)) => self.records(&bytes)?,
                Some(Input::Event { name, data }) if name == "viewer" => {
                    if let Some(id) = data["id"].as_u64() {
                        self.viewer(id)?;
                    }
                }
                _ => {}
            }
        }
    }

    fn check(&mut self) -> Result<(), Fail> {
        if desktop::stopped() {
            return Err(stopped_by_user());
        }
        if self.turn.asked_to_leave() {
            return Err(Fail::new("replaced", "экран открыли в другом месте"));
        }
        let limit = if self.control { 30 } else { 4 * 60 };
        if self.active.elapsed() > Duration::from_secs(limit * 60) {
            return Err(Fail::new("idle", format!("{limit} минут без действий")));
        }
        let desk = desktop::state();
        let elevated = desk == Desktop::Normal && desktop::elevated_window();
        // На чужом столе список может не отдаться: останется прежний.
        let displays = capture::displays().ok();
        let mut s = self.shared.lock();
        if s.ended {
            return Err(s
                .failed
                .take()
                .unwrap_or_else(|| Fail::internal("захват закончился")));
        }
        let moved = s.desk != desk;
        if (s.desk, s.elevated) != (desk, elevated) {
            (s.desk, s.elevated) = (desk, elevated);
            self.shared.changed.notify_all();
        }
        if let Some(all) = displays.filter(|all| *all != s.displays) {
            let same = all.iter().find(|d| d.number == s.selected.number);
            s.selected = same.cloned().unwrap_or_else(|| primary(&all));
            s.displays = all;
            s.layout += 1;
            self.shared.changed.notify_all();
        }
        let watched = s.viewer != 0;
        drop(s);
        if moved || badge::menu_open() {
            self.injector.release_all();
        } else if desk == Desktop::Normal {
            // Окно администратора могло появиться и уйти между проверками.
            self.injector.release_owed();
        }
        self.mark(watched)
    }

    /// Значок есть, пока есть вкладка. Без него ни показа, ни управления: ошибка заканчивает
    /// сеанс.
    fn mark(&mut self, watched: bool) -> Result<(), Fail> {
        if let Some(badge) = self.badge.as_ref().filter(|_| watched) {
            if badge.is_alive() {
                return Ok(());
            }
            if self.revived {
                return Err(Fail::internal("значок о показе экрана закрывают"));
            }
            self.revived = true;
        }
        // Прежний уходит раньше, чем появится новый.
        self.badge = None;
        if watched {
            self.badge = Some(Badge::show(self.control)?);
        }
        Ok(())
    }

    fn viewer(&mut self, id: u64) -> Result<(), Fail> {
        self.parser.clear();
        self.injector.release_all();
        self.active = Instant::now();
        // До первого кадра: незаметно смотреть нельзя.
        self.mark(id != 0)?;
        let mut s = self.shared.lock();
        s.viewer = id;
        s.arrivals += 1;
        (s.paused, s.video) = (false, None);
        self.shared.changed.notify_all();
        Ok(())
    }

    fn records(&mut self, bytes: &[u8]) -> Result<(), Fail> {
        // Прежняя вкладка могла не дописать запись.
        if self.shared.lock().viewer == 0 {
            return Ok(());
        }
        for r in self.parser.push(bytes)? {
            if !matches!(r, Record::Ack(_) | Record::Video(_)) {
                self.active = Instant::now();
            }
            self.record(r)?;
        }
        Ok(())
    }

    fn record(&mut self, r: Record) -> Result<(), Fail> {
        let mut s = self.shared.lock();
        match r {
            Record::Ack(number) => {
                if !s.flow.ack(number, Instant::now()) {
                    return Err(Fail::bad_args("подтверждён кадр, которого не было"));
                }
            }
            Record::Pause(on) => s.paused = on,
            // Отказ от видео не отменить.
            Record::Video(on) => s.video = Some(on && s.video != Some(false)),
            Record::Select { display, max_side } => {
                let known = s.displays.iter().find(|d| d.number == u32::from(display));
                let Some(d) = known.cloned() else {
                    return Ok(());
                };
                s.selected = d;
                s.max_side = max_side;
                drop(s);
                self.injector.release_all();
                self.shared.lock().layout += 1;
            }
            // Отпустить можно и на чужом столе.
            Record::Release if self.control => {
                drop(s);
                self.injector.release_all();
                return Ok(());
            }
            other => {
                if !self.control || s.desk != Desktop::Normal {
                    return Ok(());
                }
                let display = s.selected.clone();
                drop(s);
                return match self.inject(other, &display) {
                    // Стол мог смениться между проверками: это увидит `check`.
                    Err(e) if e.code != "bad_args" => Ok(()),
                    done => done,
                };
            }
        }
        self.shared.changed.notify_all();
        Ok(())
    }

    fn inject(&mut self, r: Record, display: &Display) -> Result<(), Fail> {
        if badge::menu_open() {
            self.injector.release_all();
            return Ok(());
        }
        let i = &mut self.injector;
        let go = |i: &mut Injector, x, y| {
            let (x, y) = geometry::from_unit(display, x, y);
            i.move_to(x, y)
        };
        match r {
            Record::Move { x, y } => go(i, x, y),
            Record::Button { button, down, x, y } => {
                go(i, x, y)?;
                i.button(button, down)
            }
            Record::Wheel { dx, dy, x, y } => {
                go(i, x, y)?;
                i.wheel(dx.into(), dy.into())
            }
            Record::Key { vk, down } => i.key(vk, down),
            Record::Text(text) => i.text(&text),
            _ => Ok(()),
        }
    }
}

/// Плитка из сплошного шума могла бы не войти в запись: тогда она сжимается сильнее.
fn squeeze(image: &Image, area: Rect, quality: u8) -> Result<Vec<u8>, Fail> {
    for quality in [quality, 40, 10] {
        let jpeg = jpeg::part(image, area, quality)?;
        if jpeg.len() < wire::MAX_OUT - 64 {
            return Ok(jpeg);
        }
    }
    Err(Fail::internal("плитка больше 2 МиБ"))
}

enum Source {
    Dxgi(Duplicate),
    Gdi(Grabber),
    #[cfg(test)]
    Scene(tests::Scene),
}

/// То, что видит вкладка.
struct Picture {
    /// Монитор целиком, в своём размере.
    screen: Image,
    shrinker: Option<Shrinker>,
    small: Image,
    cells: Cells,
    whole: bool,
}

impl Picture {
    fn image(&self) -> &Image {
        match self.shrinker {
            Some(_) => &self.small,
            None => &self.screen,
        }
    }
}

/// Вверх: ноль означал бы не ждать вовсе, и остаток миллисекунды прошёл бы в холостых кругах.
fn whole_ms(d: Duration) -> u32 {
    d.as_micros().div_ceil(1000) as u32
}

/// Процессорное время программы с её начала.
fn processor() -> Duration {
    let mut t = [FILETIME::default(); 4];
    let [created, ended, kernel, user] = &mut t;
    // SAFETY: указатели на локальные переменные. Ошибка оставит нули: нагрузка неизвестна.
    let _ = unsafe { GetProcessTimes(GetCurrentProcess(), created, ended, kernel, user) };
    let ticks = |t: &FILETIME| u64::from(t.dwHighDateTime) << 32 | u64::from(t.dwLowDateTime);
    let all = Duration::from_nanos((ticks(&t[2]) + ticks(&t[3])) * 100);
    #[cfg(test)]
    let all = all.saturating_sub(tests::foreign());
    all
}

struct Writer<'a> {
    shared: &'a Shared,
    out: Out,
    started: Instant,
    arrivals: u64,
    layout: u64,
    display: Display,
    max_side: u32,
    source: Option<Source>,
    /// Раньше этого времени DXGI заново не создавать; `None`: пользуемся им или он невозможен.
    better: Option<Instant>,
    refusals: u32,
    failures: u32,
    picture: Option<Picture>,
    /// `None`: браузер не показывает H.264 или для картинки такого размера нет кодеров.
    video: Option<Video>,
    coders: Option<video::Open>,
    /// Уровень H.264 и размер картинки из последнего `hello`.
    told: (u8, (u32, u32)),
    /// Кадров видео с последней досылки чёткой картинки.
    without_sharp: u32,
    next_frame: Instant,
    changed_at: Instant,
    used_at: Instant,
    cursor_at: Instant,
    cursor: Option<(u16, u16)>,
    shape: Option<isize>,
    state: Option<u8>,
    state_at: Instant,
}

impl<'a> Writer<'a> {
    fn new(shared: &'a Shared, out: Out, coders: Option<video::Open>) -> Self {
        let (now, s) = (Instant::now(), shared.lock());
        let (display, max_side) = (s.selected.clone(), s.max_side);
        drop(s);
        Self {
            shared,
            out,
            started: now,
            arrivals: 0,
            layout: 0,
            display,
            max_side,
            source: None,
            better: Some(now),
            refusals: 0,
            failures: 0,
            picture: None,
            video: None,
            coders,
            told: (0, (0, 0)),
            without_sharp: 0,
            next_frame: now,
            changed_at: now,
            used_at: now,
            cursor_at: now,
            cursor: None,
            shape: None,
            state: None,
            state_at: now,
        }
    }

    fn run(&mut self) -> Result<(), Fail> {
        while self.step()? {}
        Ok(())
    }

    /// Одно дело или одно ожидание; `false`: пора заканчивать.
    fn step(&mut self) -> Result<bool, Fail> {
        let mut s = self.shared.lock();
        if s.quit {
            return Ok(false);
        }
        let new_viewer = self.arrivals != s.arrivals;
        if new_viewer {
            self.arrivals = s.arrivals;
            s.flow.forget();
            let id = s.viewer;
            drop(s);
            self.out.event("viewer", json!({ "id": id }))?;
            if id == 0 {
                self.release();
            } else {
                self.greet()?;
            }
            return Ok(true);
        }
        if s.viewer == 0 {
            drop(self.shared.changed.wait(s));
            return Ok(true);
        }
        if self.layout != s.layout {
            drop(s);
            self.greet()?;
            return Ok(true);
        }
        let state = match (s.desk, s.elevated) {
            (Desktop::Locked, _) => 1,
            (Desktop::Secure, _) => 2,
            (Desktop::Normal, true) => 3,
            (Desktop::Normal, false) => 0,
        };
        let now = Instant::now();
        let visible = s.desk == Desktop::Normal && !s.paused && !s.flow.silent(now);
        let free = visible && s.flow.open();
        let rest = s.flow.idle();
        let asked = s.video.take();
        drop(s);
        if let Some(show) = asked {
            self.asked(show)?;
        }

        if self.state != Some(state) || now >= self.state_at + REMIND {
            (self.state, self.state_at) = (Some(state), now);
            self.send(&wire::state(state))?;
        }
        if !visible {
            if now >= self.used_at + RELEASE {
                self.park();
            }
            self.sleep(now + POLL);
            return Ok(true);
        }
        self.used_at = now;
        if now >= self.cursor_at + CURSOR {
            self.cursor_at = now;
            self.point()?;
        }
        if !free || now < self.next_frame {
            let until = self.cursor_at + CURSOR;
            self.sleep(match free {
                true => until.min(self.next_frame),
                false => until,
            });
            return Ok(true);
        }
        self.frame(rest)?;
        Ok(true)
    }

    fn sleep(&self, until: Instant) {
        let s = self.shared.lock();
        let news = s.quit || s.arrivals != self.arrivals || s.layout != self.layout;
        if !news {
            drop(self.shared.wait(s, until));
        }
    }

    fn send(&self, record: &[u8]) -> Result<(), Fail> {
        Ok(self.out.data(STREAM, record)?)
    }

    /// Просьба браузера: ключевой кадр или никакого видео.
    fn asked(&mut self, show: bool) -> Result<(), Fail> {
        match &mut self.video {
            Some(v) if show => {
                v.ask_key();
                Ok(())
            }
            Some(_) => self.no_video(),
            // Просьба разминулась с `hello`, где видео уже нет.
            None => Ok(()),
        }
    }

    /// До конца сеанса только JPEG.
    fn no_video(&mut self) -> Result<(), Fail> {
        (self.video, self.coders) = (None, None);
        self.greet()
    }

    /// Отпускает видеокарту. DXGI, который здесь работал, потом создаётся снова.
    fn park(&mut self) {
        if let Some(v) = &mut self.video {
            v.close();
        }
        if let Some(Source::Dxgi(_)) = self.source.take() {
            self.better = Some(Instant::now());
        }
    }

    fn release(&mut self) {
        self.park();
        self.picture = None;
    }

    /// `hello` и всё, что вкладка должна узнать заново.
    fn greet(&mut self) -> Result<(), Fail> {
        let mut s = self.shared.lock();
        self.layout = s.layout;
        if self.display.rect != s.selected.rect {
            self.release();
            (self.better, self.refusals) = (Some(Instant::now()), 0);
        }
        self.display = s.selected.clone();
        self.max_side = s.max_side;
        let (width, height) = self.size();
        if !self.video.as_mut().is_some_and(|v| v.reset(width, height)) {
            self.video = self.coders.and_then(|open| Video::new(open, width, height));
        }
        let level = self.video.as_ref().map_or(0, Video::level);
        let resized = self.told.1 != (width, height);
        self.told = (level, (width, height));
        let mut hello = json!({
            "v": 1, "control": s.control, "display": self.display.number, "codec": "jpeg",
            "width": width, "height": height, "displays": geometry::display_json(&s.displays),
        });
        if level != 0 {
            hello["codec"] = "h264".into();
            hello["avc"] = format!("avc1.42E0{level:02X}").into();
        }
        if resized {
            s.flow.rate.resize(width, height);
        }
        drop(s);
        if let Some(p) = self.picture.take() {
            self.picture = Some(self.fresh(p.screen));
        }
        (self.cursor, self.shape, self.state) = (None, None, None);
        self.send(&wire::hello(&hello))?;
        self.point()
    }

    fn size(&self) -> (u32, u32) {
        let r = self.display.rect;
        geometry::fit(r.width, r.height, self.max_side)
    }

    fn point(&mut self) -> Result<(), Fail> {
        // На чужом столе курсор не узнать: остаётся прежний.
        let Some(c) = cursor::now() else {
            return Ok(());
        };
        if self.shape != Some(c.handle) {
            self.shape = Some(c.handle);
            self.send(&cursor::shape(c.handle))?;
        }
        let at = geometry::to_unit(&self.display, c.x, c.y).unwrap_or(wire::ELSEWHERE);
        if self.cursor != Some(at) {
            self.cursor = Some(at);
            self.send(&wire::cursor_pos(at))?;
        }
        Ok(())
    }

    /// Картинка из целого снимка монитора.
    fn fresh(&self, screen: Image) -> Picture {
        let (width, height) = self.size();
        let shrinker = Shrinker::new((screen.width, screen.height), (width, height));
        let mut small = Image {
            width,
            height,
            bgra: Vec::new(),
        };
        if let Some(s) = &shrinker {
            small.bgra = vec![0; width as usize * height as usize * 4];
            let all = Rect {
                x: 0,
                y: 0,
                width,
                height,
            };
            s.apply(&screen, &mut small, all);
        }
        Picture {
            screen,
            shrinker,
            small,
            cells: Cells::new(width, height),
            whole: true,
        }
    }

    /// Снимает и посылает кадр, если есть что.
    fn frame(&mut self, rest: bool) -> Result<(), Fail> {
        let begin = Instant::now();
        match self.look(begin) {
            Ok(()) => self.failures = 0,
            // Сменился режим или стол: чаще всего пройдёт само.
            Err(e) => {
                self.park();
                self.failures += 1;
                if self.failures > 20 {
                    return Err(e);
                }
                self.next_frame = begin + RETRY;
                return Ok(());
            }
        }
        let Some(p) = &mut self.picture else {
            return Ok(());
        };
        let now = Instant::now();
        // Что из прежнего видео браузер успел показать, неизвестно: картинка идёт целиком, даже
        // если на экране ничего не меняется.
        if self.video.as_mut().is_some_and(|v| v.take_asked(now)) {
            p.cells = Cells::new(p.image().width, p.image().height);
        }
        let changed = p.cells.take_changed(now);
        if changed.is_empty() {
            let sharp = match rest {
                true => p.cells.take_rested(now, SHARP_CELLS),
                false => Vec::new(),
            };
            if !sharp.is_empty() {
                self.next_frame = (self.next_frame + FRAME).max(begin);
                return self.tiles(begin, &[], &sharp);
            }
            // GDI не ждёт изменений сам, а каждый снимок стоит процессора.
            if matches!(self.source, Some(Source::Gdi(_))) {
                let quiet = now > self.changed_at + Duration::from_secs(1);
                self.next_frame = begin + FRAME * if quiet { 2 } else { 1 };
            }
            return Ok(());
        }
        self.changed_at = now;
        let Some(changed) = self.moving(begin, now, changed)? else {
            return Ok(());
        };
        // От прошлого срока, а не от начала: система будит с опозданием до 16 мс.
        self.next_frame = (self.next_frame + FRAME).max(begin);
        let sharp = match &mut self.picture {
            Some(p) => p.cells.take_rested(now, SHARP_BESIDE),
            None => Vec::new(),
        };
        self.tiles(begin, &changed, &sharp)
    }

    /// Крупное изменение посылает видео. Возвращает области, если их надо послать плитками.
    fn moving(
        &mut self,
        begin: Instant,
        now: Instant,
        changed: Vec<Rect>,
    ) -> Result<Option<Vec<Rect>>, Fail> {
        let (Some(p), Some(v)) = (&mut self.picture, &mut self.video) else {
            return Ok(Some(changed));
        };
        // Первый кадр всегда плитками: он не должен зависеть от декодера.
        if p.whole || !v.wants(now, &changed) {
            return Ok(Some(changed));
        }
        let rate = self.shared.lock().flow.rate.now();
        match v.offer(now, rate) {
            Offer::Wait => return Ok(Some(changed)),
            Offer::Ready => {}
            Offer::Over => {
                self.no_video()?;
                return Ok(None);
            }
        }
        if v.level() != self.told.0 {
            // Кодер выбрал уровень выше обещанного: браузеру нужен новый `hello`.
            self.greet()?;
            return Ok(None);
        }
        let image = p.image();
        let size = (image.width, image.height);
        let Some(h264) = v.encode(image, now, rate) else {
            return Ok(Some(changed));
        };
        let areas = video::areas(changed);
        // Общая область шире самих изменений: видео закроет и чёткие места между ними.
        for r in &areas {
            p.cells.blur(*r, now);
        }
        let fps = v.pace.fps;
        self.next_frame = (self.next_frame + v.pace.interval()).max(begin);
        v.pace.frame(now, processor());
        let number = self.shared.lock().flow.begin(begin, Some(fps));
        let ms = begin.duration_since(self.started).as_millis() as u32;
        // Одной записью: иначе посредник без TCP_NODELAY задержал бы видео до ответа на `frame`,
        // это 40 мс на каждом кадре.
        let mut records = wire::frame(number, ms, size, wire::VIDEO, 0);
        records.extend(wire::video(number, h264.key, &areas, &h264.bytes));
        self.packet(records)?;
        // Рядом с движением досылается чёткая картинка, отдельным кадром.
        self.without_sharp += 1;
        if self.without_sharp >= SHARP_EVERY && self.shared.lock().flow.open() {
            let sharp = match &mut self.picture {
                Some(p) => p.cells.take_rested(now, SHARP_BESIDE),
                None => Vec::new(),
            };
            if !sharp.is_empty() {
                self.without_sharp = 0;
                self.tiles(begin, &[], &sharp)?;
            }
        }
        Ok(None)
    }

    /// Кадр из плиток: изменившееся грубо, постоявшее чётко.
    fn tiles(&mut self, begin: Instant, rough: &[Rect], sharp: &[Rect]) -> Result<(), Fail> {
        let Some(p) = &mut self.picture else {
            return Ok(());
        };
        let flags = if p.whole { wire::WHOLE } else { 0 };
        p.whole = false;
        let image = p.image();
        let rough = rough.iter().map(|r| (r, QUALITY));
        let tiles = rough
            .chain(sharp.iter().map(|r| (r, SHARP)))
            .map(|(r, quality)| Ok((*r, squeeze(image, *r, quality)?)))
            .collect::<Result<Vec<_>, Fail>>()?;
        let size = (image.width, image.height);
        let number = self.shared.lock().flow.begin(begin, None);
        let ms = begin.duration_since(self.started).as_millis() as u32;
        // Мелкие плитки вместе с `frame`, причина та же, что у видео.
        let mut records = wire::frame(number, ms, size, flags, tiles.len());
        for (r, jpeg) in &tiles {
            // Новой вкладке остаток старого кадра не нужен, она начнёт с целого.
            if self.shared.lock().arrivals != self.arrivals {
                break;
            }
            records.extend(wire::tile(number, *r, jpeg));
            if records.len() >= MAX_DATA {
                self.packet(std::mem::take(&mut records))?;
            }
        }
        match records.is_empty() {
            true => Ok(()),
            false => self.packet(records),
        }
    }

    /// Счёт вперёд записи: она может встать, а байты уже в пути.
    fn packet(&self, record: Vec<u8>) -> Result<(), Fail> {
        self.shared.lock().flow.add(record.len());
        self.send(&record)
    }

    /// Дописывает в картинку то, что изменилось на экране.
    fn look(&mut self, now: Instant) -> Result<(), Fail> {
        let area = self.display.rect;
        if self.picture.is_none() {
            // Начальный снимок через GDI: DXGI на неподвижном экране ничего бы не прислал.
            self.picture = Some(self.fresh(capture::grab(area)?));
            if let Some(v) = &mut self.video {
                v.picture.forget();
            }
            if self.source.is_none() && self.better.is_some() {
                // Картинка нужна сразу, а DXGI создаётся до 280 мс.
                self.better = Some(now + FRAME);
            }
            return Ok(());
        }
        self.open(now)?;
        let (Some(p), Some(source)) = (&mut self.picture, &mut self.source) else {
            return Ok(());
        };
        let areas = match source {
            Source::Dxgi(d) => {
                let left = (self.cursor_at + CURSOR).saturating_duration_since(now);
                match d.next(whole_ms(left), &mut p.screen) {
                    Ok(areas) => {
                        self.refusals = 0;
                        areas
                    }
                    Err(_) => {
                        self.source = None;
                        self.better = Some(now + RETRY);
                        return Ok(());
                    }
                }
            }
            Source::Gdi(g) => {
                let new = g.take()?;
                let areas = differ(&p.screen.bgra, new, area.width, area.height);
                if !areas.is_empty() {
                    p.screen.bgra.copy_from_slice(new);
                }
                areas
            }
            #[cfg(test)]
            Source::Scene(s) => s.next(&mut p.screen),
        };
        for r in areas {
            let place = match &p.shrinker {
                None => r,
                Some(s) => {
                    let place = s.affected(r);
                    s.apply(&p.screen, &mut p.small, place);
                    place
                }
            };
            p.cells.mark(place);
            if let Some(v) = &mut self.video {
                v.picture.mark(place);
            }
        }
        Ok(())
    }

    /// DXGI, пока он возможен, иначе GDI.
    fn open(&mut self, now: Instant) -> Result<(), Fail> {
        if matches!(self.source, Some(Source::Dxgi(_))) {
            return Ok(());
        }
        if self.better.is_some_and(|at| now >= at) {
            // Два дубликата одного монитора система не даст, а старый здесь уже отпущен.
            match Duplicate::open(self.display.rect) {
                Ok(d) => {
                    self.source = Some(Source::Dxgi(d));
                    self.better = None;
                    return Ok(());
                }
                Err(Refused::Never) => self.better = None,
                Err(Refused::Now) => {
                    self.refusals += 1;
                    let wait = if self.refusals < 4 { RETRY } else { RELEASE };
                    self.better = Some(now + wait);
                }
            }
        }
        if self.source.is_none() {
            self.source = Some(Source::Gdi(Grabber::new(self.display.rect)?));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{gdi::Canvas, h264::tests::Decoder, video::tests as fake};
    use std::collections::VecDeque;

    const FULL: (u32, u32) = (1920, 1080);
    /// В сборке для тестов декодер и сравнение картинок медленные.
    const SMALL: (u32, u32) = (960, 540);

    #[derive(Clone, Copy, PartialEq, Debug)]
    enum Kind {
        Still,
        Typing,
        /// Страница текста, 40 строк точек за кадр экрана.
        Scroll,
        /// Движущийся рисунок в части экрана.
        Clip,
        /// Мелочь по всему экрану: больше 64 отдельных мест.
        Specks,
    }

    /// Придуманный экран вместо настоящего: 60 кадров в секунду.
    pub struct Scene {
        size: (u32, u32),
        kind: Arc<Mutex<Kind>>,
        page: Vec<u8>,
        step: usize,
        next: Instant,
    }

    /// Время, ушедшее на придуманный экран и браузер: модулю оно не принадлежит.
    static FOREIGN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    pub fn foreign() -> Duration {
        Duration::from_nanos(FOREIGN.load(std::sync::atomic::Ordering::Relaxed))
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn QueryThreadCycleTime(thread: isize, cycles: &mut u64) -> i32;
        fn QueryProcessCycleTime(process: isize, cycles: &mut u64) -> i32;
    }

    /// Время этого потока и всей программы. Точнее `processor`: тот считает по 16 мс.
    fn exact() -> [Duration; 2] {
        static SPEED: std::sync::OnceLock<f64> = std::sync::OnceLock::new();
        let read = || {
            let (mut thread, mut process) = (0, 0);
            // SAFETY: -2 и -1 означают себя, указатели на локальные переменные.
            unsafe {
                QueryThreadCycleTime(-2, &mut thread);
                QueryProcessCycleTime(-1, &mut process);
            }
            [thread, process]
        };
        // Тактов в секунду: сколько их уходит за непрерывную работу.
        let speed = SPEED.get_or_init(|| {
            let (begin, before) = (Instant::now(), read()[0]);
            while begin.elapsed() < Duration::from_millis(50) {}
            (read()[0] - before) as f64 / begin.elapsed().as_secs_f64()
        });
        read().map(|c| Duration::from_secs_f64(c as f64 / speed))
    }

    struct Foreign(Duration);

    impl Foreign {
        fn start() -> Self {
            Self(exact()[0])
        }
    }

    impl Drop for Foreign {
        fn drop(&mut self) {
            let time = (exact()[0] - self.0).as_nanos() as u64;
            FOREIGN.fetch_add(time, std::sync::atomic::Ordering::Relaxed);
        }
    }

    fn own() -> Duration {
        exact()[1].saturating_sub(foreign())
    }

    /// Высота страницы, строк.
    const PAGE: usize = 4320;

    /// Страница кода, нарисованная самой Windows.
    fn page(width: u32) -> Vec<u8> {
        use windows::{
            core::w,
            Win32::{Foundation::COLORREF, Graphics::Gdi::*},
        };
        let mut canvas = Canvas::new(width, PAGE as u32).unwrap();
        canvas.pixels().fill(0xfa);
        // SAFETY: рисование в своём холсте.
        unsafe {
            let (dc, font) = (canvas.dc(), w!("Consolas"));
            let font = CreateFontW(
                -15,
                0,
                0,
                0,
                400,
                0,
                0,
                0,
                DEFAULT_CHARSET,
                OUT_DEFAULT_PRECIS,
                CLIP_DEFAULT_PRECIS,
                CLEARTYPE_QUALITY,
                0,
                font,
            );
            let old = SelectObject(dc, font.into());
            SetBkMode(dc, TRANSPARENT);
            for row in 0..PAGE as i32 / 18 {
                let mut x = 12 + (row * 7 % 5) * 32;
                for word in 0..(row * 11 % 17) {
                    let n = (row * 31 + word * 17) as usize;
                    let colour = [0x00ad_4e00, 0x0020_2020, 0x0015_8000, 0x0031_31a3][n % 4];
                    SetTextColor(dc, COLORREF(colour));
                    let words = [
                        "let mut",
                        "screen",
                        "== width",
                        "return Ok(());",
                        "fn",
                        "// ждём кадр",
                        "0x3f",
                    ];
                    let text: Vec<u16> = words[n % 7].encode_utf16().collect();
                    let _ = TextOutW(dc, x, row * 18, &text);
                    x += (text.len() as i32 + 1) * 8;
                }
            }
            SelectObject(dc, old);
            let _ = DeleteObject(font.into());
        }
        let mut page = canvas.pixels().to_vec();
        crate::gdi::opaque(&mut page);
        page
    }

    impl Scene {
        fn show(&self) -> Image {
            let (width, height) = self.size;
            let bgra = self.page[..(width * height * 4) as usize].to_vec();
            Image {
                width,
                height,
                bgra,
            }
        }

        pub fn next(&mut self, screen: &mut Image) -> Vec<Rect> {
            let now = Instant::now();
            std::thread::sleep(self.next.saturating_duration_since(now));
            let _foreign = Foreign::start();
            // Кадры, которые не успели снять, пропадают, как на настоящем экране.
            while self.next <= Instant::now() {
                self.next += Duration::from_micros(16_667);
                self.step += 1;
            }
            let (width, height) = self.size;
            let (n, line) = (self.step, width as usize * 4);
            let rect = |x, y, width, height| Rect {
                x,
                y,
                width,
                height,
            };
            let fill = |screen: &mut Image, r: Rect, point: &dyn Fn(usize, usize) -> [u8; 3]| {
                for y in 0..r.height as usize {
                    for x in 0..r.width as usize {
                        let at = (y + r.y as usize) * line + (x + r.x as usize) * 4;
                        screen.bgra[at..at + 3].copy_from_slice(&point(x, y));
                    }
                }
            };
            match *self.kind.lock().unwrap() {
                Kind::Still => Vec::new(),
                Kind::Typing if n % 6 == 0 => {
                    let r = rect(300 + (n / 6 % 60) as i32 * 9, 300, 9, 15);
                    fill(screen, r, &|x, y| [(x * 25 + y * 9) as u8; 3]);
                    vec![r]
                }
                Kind::Typing => Vec::new(),
                Kind::Scroll => {
                    let from = n * 40 % (PAGE - height as usize) * line;
                    screen
                        .bgra
                        .copy_from_slice(&self.page[from..][..height as usize * line]);
                    vec![rect(0, 0, width, height)]
                }
                Kind::Clip => {
                    let r = rect(
                        width as i32 / 6,
                        height as i32 / 5,
                        width / 3 * 2,
                        height / 3 * 2,
                    );
                    let from = &self.page;
                    fill(screen, r, &|x, y| {
                        // Плавный ход крупных пятен и немного мелочи, как в снятом видео.
                        let (a, b) = (x + n * 6, y + n * 3);
                        let grain = from[b % 1000 * line + a * 4 % line] >> 4;
                        let wave = |v: usize| (v % 512).abs_diff(256) as u8 / 2;
                        [
                            wave(a) + grain,
                            wave(b + a / 3) + grain,
                            wave(a + b) + grain,
                        ]
                    });
                    vec![r]
                }
                Kind::Specks => {
                    let r = |i: usize| rect((i % 15 * 64) as i32, (i / 15 * 64) as i32, 20, 20);
                    let all: Vec<_> = (0..135).step_by(2).map(r).collect();
                    for r in &all {
                        fill(screen, *r, &|x, y| {
                            [(x * 5 + n * 9) as u8, (y * 5) as u8, 90]
                        });
                    }
                    all
                }
            }
        }
    }

    /// Вывод модуля; кадры подтверждает `Browser`.
    #[derive(Clone, Default)]
    struct Tap(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Tap {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[derive(Default)]
    struct Seen {
        hellos: Vec<Value>,
        frames: Vec<(u8, u16)>,
        videos: Vec<(bool, Vec<Rect>)>,
        /// Записи `video` вместе с кадром: сколько байт.
        video_bytes: usize,
        tile_bytes: usize,
        whole: usize,
    }

    /// Читает поток по правилам docs/screen.md 4.3 и рисует его, если попросили.
    struct Browser {
        tap: Tap,
        lines: Vec<u8>,
        rest: Vec<u8>,
        seen: Seen,
        number: u32,
        /// После `hello` уже был ключевой.
        began: bool,
        /// Плиток или видео осталось в этом кадре.
        left: (u16, u8),
        picture: Option<(Image, Decoder)>,
        due: VecDeque<(Instant, u32)>,
        delay: Duration,
    }

    impl Browser {
        fn read(&mut self) {
            self.lines.append(&mut self.tap.0.lock().unwrap());
            while let Some(end) = self.lines.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = self.lines.drain(..=end).collect();
                let v: Value = serde_json::from_slice(&line).unwrap();
                if v["t"] == "data" {
                    use base64::{engine::general_purpose::STANDARD, Engine};
                    let part = STANDARD.decode(v["b64"].as_str().unwrap()).unwrap();
                    // Порознь у посредника без TCP_NODELAY они разошлись бы на 40 мс.
                    let lone = self.rest.is_empty() && part[4] == 2 && {
                        let len = u32::from_le_bytes(part[..4].try_into().unwrap());
                        part.len() == 4 + len as usize
                    };
                    assert!(!lone, "`frame` ушёл отдельно от содержимого");
                    self.rest.extend(part);
                }
            }
            let mut at = 0;
            while let Some(len) = self.rest[at..].first_chunk::<4>() {
                let len = u32::from_le_bytes(*len) as usize;
                assert!(len <= wire::MAX_OUT);
                if self.rest.len() < at + 4 + len {
                    break;
                }
                let record = self.rest[at + 4..at + 4 + len].to_vec();
                at += 4 + len;
                self.record(record[0], &record[1..]);
            }
            self.rest.drain(..at);
        }

        fn record(&mut self, kind: u8, b: &[u8]) {
            let u16_at = |i: usize| u16::from_le_bytes([b[i], b[i + 1]]);
            let rect = |i: usize| Rect {
                x: u16_at(i).into(),
                y: u16_at(i + 2).into(),
                width: u16_at(i + 4).into(),
                height: u16_at(i + 6).into(),
            };
            if (2..=4).contains(&kind) {
                let number = u32::from_le_bytes(b[..4].try_into().unwrap());
                assert_eq!(number, self.number + u32::from(kind == 2));
                self.number = number;
            }
            match kind {
                1 => {
                    assert_eq!(self.left, (0, 0));
                    self.began = false;
                    self.seen.hellos.push(serde_json::from_slice(b).unwrap());
                }
                2 => {
                    assert_eq!(self.left, (0, 0), "прошлый кадр неполон");
                    let (flags, tiles) = (b[12], u16_at(13));
                    assert!(flags & 2 == 0 || tiles == 0);
                    assert!(flags & 2 != 0 || tiles > 0);
                    self.seen.frames.push((flags, tiles));
                    self.seen.whole += usize::from(flags & 1);
                    self.left = (tiles, flags & 2);
                    self.seen.tile_bytes += b.len();
                }
                3 => {
                    self.left.0 -= 1;
                    self.seen.tile_bytes += b.len();
                    if let Some((picture, _)) = &mut self.picture {
                        let r = rect(4);
                        paste(picture, r, &jpeg::tests::decode(&b[12..]), (0, 0));
                    }
                }
                4 => {
                    assert_eq!(self.left, (0, 2));
                    self.left = (0, 0);
                    let key = b[4] == 1;
                    let count = usize::from(u16_at(5));
                    assert!((1..=64).contains(&count));
                    let areas: Vec<_> = (0..count).map(|i| rect(7 + i * 8)).collect();
                    let h264 = &b[7 + count * 8..];
                    self.began |= key;
                    assert!(self.began, "начало не с ключевого");
                    assert_eq!(h264[..4], [0, 0, 0, 1]);
                    assert_eq!(h264[4] & 31, if key { 7 } else { 1 });
                    if let Some((picture, decoder)) = &mut self.picture {
                        let frame = decoder.frame(h264);
                        for r in &areas {
                            paste(picture, *r, &frame, (r.x, r.y));
                        }
                    }
                    self.seen.video_bytes += b.len();
                    self.seen.videos.push((key, areas));
                }
                _ => {}
            }
            if (2..=4).contains(&kind) && self.left == (0, 0) {
                self.due
                    .push_back((Instant::now() + self.delay, self.number));
            }
        }
    }

    fn paste(to: &mut Image, r: Rect, from: &Image, (x, y): (i32, i32)) {
        assert!(r.x as u32 + r.width <= to.width && r.y as u32 + r.height <= to.height);
        for i in 0..r.height as usize {
            let a = ((r.y as usize + i) * to.width as usize + r.x as usize) * 4;
            let b = ((y as usize + i) * from.width as usize + x as usize) * 4;
            let len = r.width as usize * 4;
            to.bgra[a..a + len].copy_from_slice(&from.bgra[b..b + len]);
        }
    }

    struct Stage<'a> {
        writer: Writer<'a>,
        browser: Browser,
        kind: Arc<Mutex<Kind>>,
    }

    fn shared((width, height): (u32, u32)) -> Shared {
        let display = Display {
            number: 1,
            rect: Rect {
                x: 0,
                y: 0,
                width,
                height,
            },
            scale: 100,
            primary: true,
        };
        let shared = Shared::new(false, vec![display.clone()], display, 1920);
        let mut s = shared.lock();
        (s.viewer, s.arrivals, s.desk) = (1, 1, Desktop::Normal);
        drop(s);
        shared
    }

    impl<'a> Stage<'a> {
        fn new(shared: &'a Shared, coders: Option<video::Open>, draw: bool) -> Self {
            let rect = shared.lock().selected.rect;
            let (width, height) = (rect.width, rect.height);
            let (tap, kind) = (Tap::default(), Arc::new(Mutex::new(Kind::Still)));
            let mut writer = Writer::new(shared, Out::new(tap.clone()), coders);
            let scene = Scene {
                kind: kind.clone(),
                size: (width, height),
                page: page(width),
                step: 0,
                next: Instant::now(),
            };
            writer.better = None;
            // Привет и первый кадр: вместо снимка экрана владельца придуманный.
            writer.step().unwrap();
            writer.picture = Some(writer.fresh(scene.show()));
            writer.source = Some(Source::Scene(scene));
            let blank = || Image {
                width,
                height,
                bgra: vec![0; (width * height * 4) as usize],
            };
            let browser = Browser {
                tap,
                lines: Vec::new(),
                rest: Vec::new(),
                seen: Seen::default(),
                number: 0,
                began: false,
                left: (0, 0),
                picture: draw.then(|| (blank(), Decoder::new(width, height))),
                due: VecDeque::new(),
                delay: Duration::ZERO,
            };
            Self {
                writer,
                browser,
                kind,
            }
        }

        /// Показывает `kind` столько времени и отдаёт, что за это время пришло.
        fn play(&mut self, kind: Kind, time: Duration) -> Seen {
            *self.kind.lock().unwrap() = kind;
            let until = Instant::now() + time;
            while Instant::now() < until {
                self.turn();
            }
            std::mem::take(&mut self.browser.seen)
        }

        fn turn(&mut self) {
            assert!(self.writer.step().unwrap());
            let foreign = Foreign::start();
            self.browser.read();
            drop(foreign);
            let now = Instant::now();
            while let Some((_, number)) = self.browser.due.pop_front_if(|(at, _)| *at <= now) {
                assert!(self.writer.shared.lock().flow.ack(number, now));
            }
        }

        fn until(&mut self, mut done: impl FnMut(&Self) -> bool) {
            let until = Instant::now() + Duration::from_secs(15);
            while !done(self) {
                assert!(Instant::now() < until, "не дождались");
                self.turn();
            }
        }

        /// Отличие от экрана в самой плохой клетке.
        fn worst(&self) -> f64 {
            let (seen, _) = self.browser.picture.as_ref().unwrap();
            let screen = &self.writer.picture.as_ref().unwrap().screen;
            let line = seen.width as usize * 4;
            let mut sums = vec![[0.0; 2]; line.div_ceil(256) * seen.height.div_ceil(64) as usize];
            for (i, (a, b)) in seen.bgra.iter().zip(&screen.bgra).enumerate() {
                let cell = &mut sums[i / line / 64 * line.div_ceil(256) + i % line / 256];
                cell[0] += f64::from(a.abs_diff(*b));
                cell[1] += 1.0;
            }
            sums.iter().map(|[sum, n]| sum / n).fold(0.0, f64::max)
        }

        /// Среднее отличие показанного браузером от экрана.
        fn difference(&self) -> f64 {
            let (seen, _) = self.browser.picture.as_ref().unwrap();
            let screen = &self.writer.picture.as_ref().unwrap().screen;
            let all = seen.bgra.iter().zip(&screen.bgra);
            let sum: u64 = all.map(|(a, b)| u64::from(a.abs_diff(*b))).sum();
            sum as f64 / screen.bgra.len() as f64
        }
    }

    const SECOND: Duration = Duration::from_secs(1);

    /// Настоящий кодер, придуманный экран, браузер с настоящим декодером.
    fn whole_way(coders: video::Open) {
        let shared = shared(SMALL);
        let (width, height) = SMALL;
        let mut s = Stage::new(&shared, Some(coders), true);
        let first = s.play(Kind::Typing, SECOND);
        assert_eq!(first.hellos[0]["codec"], "h264");
        assert_eq!(first.hellos[0]["avc"], "avc1.42E020");
        // Мелкое видео не вызывает, кодера ещё нет.
        assert!(first.videos.is_empty() && first.whole == 1 && first.frames.len() > 5);
        assert!(!s.writer.video.as_ref().unwrap().busy());

        *s.kind.lock().unwrap() = Kind::Scroll;
        s.until(|s| s.browser.seen.videos.len() > 20);
        let seen = std::mem::take(&mut s.browser.seen);
        assert!(seen.videos[0].0 && !seen.videos[1..].iter().any(|v| v.0));
        assert!(seen.hellos.is_empty());
        assert!(s.difference() < 25.0, "в движении {}", s.difference());

        // Ролик рядом с текстом: чёткое досылается между кадрами видео.
        s.play(Kind::Clip, SECOND);
        let clip = s.play(Kind::Clip, SECOND);
        assert!(clip.videos.len() > 8 && clip.frames.iter().any(|f| f.0 == 0));
        assert!(clip
            .videos
            .iter()
            .all(|v| v.1.iter().all(|r| r.width < width)));

        // Покой: всё становится чётким, потом тишина.
        s.play(Kind::Still, SECOND * 3);
        assert!(s.difference() < 1.5, "в покое {}", s.difference());
        assert!(s.play(Kind::Still, SECOND).frames.is_empty());
        let sharp = s.worst();

        // Просьба о ключевом на неподвижном экране: картинка целиком, с тем же цветом.
        shared.lock().video = Some(true);
        s.until(|s| !s.browser.seen.videos.is_empty());
        let (key, areas) = &s.browser.seen.videos[0];
        assert!(*key && areas.iter().map(|r| r.width * r.height).sum::<u32>() == width * height);
        let screen = s.writer.picture.as_ref().unwrap().screen.bgra.clone();
        let (seen, _) = s.browser.picture.as_ref().unwrap();
        for c in 0..3 {
            // Сдвиг цвета был бы виден на стыке видео и плиток.
            let mean = |b: &[u8]| {
                b.iter()
                    .skip(c)
                    .step_by(4)
                    .map(|v| f64::from(*v))
                    .sum::<f64>()
            };
            let shift = (mean(&seen.bgra) - mean(&screen)) / f64::from(width * height);
            assert!(shift.abs() < 1.0, "цвет {c} сдвинут на {shift}");
        }
        // Сразу вторая: не раньше чем через секунду, но не теряется.
        s.browser.seen = Seen::default();
        shared.lock().video = Some(true);
        assert!(s.play(Kind::Still, SECOND / 2).videos.is_empty());
        assert_eq!(s.play(Kind::Still, SECOND).videos.len(), 1);

        // Много мест сразу: одна общая область.
        let specks = s.play(Kind::Specks, SECOND);
        assert!(specks.videos.iter().any(|v| v.1.len() == 1));
        // Она закрыла видео и чёткие места между ними: они снова становятся чёткими.
        s.play(Kind::Still, SECOND * 3);
        assert!(s.difference() < 1.5, "после мелочи {}", s.difference());
        assert!(
            s.worst() < sharp * 1.3,
            "клетка {} против {sharp}",
            s.worst()
        );

        // Вкладка скрыта надолго: кодер отпущен, потом видео начинается с ключевого.
        shared.lock().paused = true;
        s.writer.used_at = Instant::now().checked_sub(RELEASE).unwrap();
        let scene = s.writer.source.take();
        s.turn();
        assert!(!s.writer.video.as_ref().unwrap().busy());
        (shared.lock().paused, s.writer.source, s.writer.better) = (false, scene, None);
        *s.kind.lock().unwrap() = Kind::Scroll;
        s.browser.seen = Seen::default();
        s.until(|s| !s.browser.seen.videos.is_empty());
        assert!(s.browser.seen.videos[0].0);

        // Видео не показывается: `hello`, кадр целиком плитками, видео больше нет.
        shared.lock().video = Some(false);
        let seen = s.play(Kind::Still, SECOND);
        assert!(seen.hellos.len() == 1 && seen.hellos[0]["codec"] == "jpeg");
        assert!(seen.hellos[0]["avc"].is_null() && seen.whole == 1);
        let seen = s.play(Kind::Scroll, SECOND);
        assert!(seen.videos.is_empty() && seen.frames.len() > 5);
    }

    #[test]
    fn best_coder_all_the_way() {
        whole_way(h264::open);
    }

    #[test]
    fn software_coder_all_the_way() {
        whole_way(h264::tests::software);
    }

    /// Сбой кодера посреди прокрутки и конец кодеров: картинка не пропадает ни разу.
    #[test]
    fn broken_coders_end_with_jpeg() {
        use fake::Act::*;
        let _one = fake::plan(&[Refuse, BreaksAfter(8), HangsAfter(8), Refuse]);
        let shared = shared(SMALL);
        let mut s = Stage::new(&shared, Some(fake::open), false);
        *s.kind.lock().unwrap() = Kind::Scroll;
        s.until(|s| s.browser.seen.hellos.len() == 2 && s.browser.seen.whole == 2);
        let seen = std::mem::take(&mut s.browser.seen);
        assert_eq!(seen.hellos[0]["codec"], "h264");
        assert_eq!(seen.hellos[1]["codec"], "jpeg");
        // По пять кадров от двух кодеров, каждый начал с ключевого.
        let keys: Vec<_> = seen.videos.iter().map(|v| v.0).collect();
        let five = [true, false, false, false, false];
        assert_eq!(keys, [five, five].concat());
        let after = s.play(Kind::Scroll, SECOND);
        assert!(after.videos.is_empty() && after.frames.len() > 5);
    }

    #[test]
    fn higher_level_is_announced() {
        let _one = fake::plan(&[fake::Act::Higher]);
        let shared = shared(SMALL);
        let mut s = Stage::new(&shared, Some(fake::open), false);
        *s.kind.lock().unwrap() = Kind::Scroll;
        s.until(|s| s.browser.seen.videos.len() > 2);
        let seen = &s.browser.seen;
        let levels: Vec<_> = seen.hellos.iter().map(|h| h["avc"].clone()).collect();
        assert_eq!(levels, ["avc1.42E020", "avc1.42E033"]);
        assert!(seen.whole == 2 && seen.videos[0].0);
        assert_eq!(fake::OPENED.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// Сколько стоит кадр прокрутки: перевод и сам кодер.
    #[test]
    #[ignore = "замер"]
    fn coder_cost() {
        let page = page(1920);
        let mut image = Image {
            width: 1920,
            height: 1080,
            bgra: page[..1920 * 1080 * 4].to_vec(),
        };
        let mut n = crate::convert::Nv12::new(1920, 1080);
        for (open, name) in [
            (h264::open as video::Open, "лучший"),
            (h264::tests::software, "программный"),
        ] {
            let mut v = Video::new(open, 1920, 1080).unwrap();
            while v.offer(Instant::now(), 6_000_000) != Offer::Ready {
                std::thread::sleep(FRAME);
            }
            v.pace.fps = 30.0;
            let (mut convert, mut both, before) = (Duration::ZERO, Duration::ZERO, own());
            let mut sizes = Vec::new();
            for i in 0..90 {
                let from = i * 40 % 3000 * 1920 * 4;
                let len = image.bgra.len();
                image.bgra.copy_from_slice(&page[from..from + len]);
                let t = Instant::now();
                n.forget();
                n.update(&image);
                convert += t.elapsed();
                v.picture.forget();
                sizes.push(v.encode(&image, t, 6_000_000).unwrap().bytes.len() / 1024);
                both += t.elapsed();
            }
            let used = own().saturating_sub(before + convert) / 90;
            let (convert, both) = (convert / 90, both / 90 - convert / 90);
            let first = sizes.remove(0);
            sizes.sort_unstable();
            println!(
                "{name}: перевод {convert:.1?}, с кодером {both:.1?}, процессор {used:.1?}, \
                 ключевой {first} КБ, прочие {} КБ, наибольший {}",
                sizes[44], sizes[88]
            );
        }
    }

    /// Поток целиком на придуманном экране.
    #[test]
    #[ignore = "полминуты нагрузки"]
    fn measure() {
        let all: [(&str, Option<video::Open>); 3] = [
            ("JPEG", None),
            ("лучший", Some(h264::open)),
            ("программный", Some(h264::tests::software)),
        ];
        for (name, coders) in all {
            for kind in [Kind::Typing, Kind::Scroll, Kind::Clip, Kind::Still] {
                let shared = shared(FULL);
                let mut s = Stage::new(&shared, coders, false);
                s.browser.delay = Duration::from_millis(20);
                s.play(Kind::Scroll, Duration::from_millis(1500));
                s.play(kind, SECOND);
                let (begin, before) = (Instant::now(), own());
                let seen = s.play(kind, SECOND * 2);
                let time = begin.elapsed().as_secs_f64();
                let used = own().saturating_sub(before).as_secs_f64() / time * 100.0;
                let bytes = seen.video_bytes + seen.tile_bytes;
                println!(
                    "{name:12} {kind:?}: {:.0} к/с (видео {:.0}), {} КБ на кадр, {:.1} Мбит/с, ядро {used:.0} %, битрейт {:.1}, частота {:.0}",
                    seen.frames.len() as f64 / time,
                    seen.videos.len() as f64 / time,
                    bytes / seen.frames.len().max(1) / 1024,
                    bytes as f64 * 8.0 / time / 1e6,
                    f64::from(shared.lock().flow.rate.now()) / 1e6,
                    s.writer.video.as_ref().map_or(0.0, |v| v.pace.fps),
                );
            }
        }
    }

    #[test]
    fn wait_is_rounded_up() {
        let ms = [0, 1, 999, 1000, 1001, 33_000].map(|us| whole_ms(Duration::from_micros(us)));
        assert_eq!(ms, [0, 1, 1, 1, 2, 33]);
    }

    /// Шаги до первого кадра с DXGI; `false`: не дождались.
    fn dxgi_works(w: &mut Writer) -> bool {
        let until = Instant::now() + Duration::from_secs(5);
        while Instant::now() < until {
            w.shared.lock().flow.forget();
            w.step().unwrap();
            if matches!(w.source, Some(Source::Dxgi(_))) {
                return true;
            }
        }
        false
    }

    /// На экране личное: записи никуда не пишутся.
    #[test]
    fn dxgi_returns() {
        let _one = crate::dxgi::ONE.lock().unwrap_or_else(|e| e.into_inner());
        desktop::prepare().unwrap();
        let all = capture::displays().unwrap();
        let shared = Shared::new(false, all.clone(), primary(&all), 1920);
        let viewer = |id| {
            let mut s = shared.lock();
            s.viewer = id;
            s.arrivals += 1;
        };
        let mut w = Writer::new(&shared, Out::new(std::io::sink()), None);
        viewer(1);
        if !dxgi_works(&mut w) {
            eprintln!("DXGI сейчас недоступен, возврат к нему не проверен");
            return;
        }
        // Пауза и блокировка дольше 10 секунд.
        for locked in [false, true] {
            let hide = |on: bool| {
                let mut s = shared.lock();
                s.paused = on && !locked;
                s.desk = match on && locked {
                    true => Desktop::Locked,
                    false => Desktop::Normal,
                };
            };
            hide(true);
            w.used_at = Instant::now().checked_sub(RELEASE).unwrap();
            w.step().unwrap();
            assert!(w.source.is_none());
            hide(false);
            assert!(dxgi_works(&mut w), "блокировка: {locked}");
        }
        // Вкладка ушла, пришла другая.
        viewer(0);
        w.step().unwrap();
        assert!(w.source.is_none() && w.picture.is_none());
        viewer(2);
        assert!(dxgi_works(&mut w));
        // Сбой снимка.
        w.park();
        assert!(dxgi_works(&mut w));

        // Где DXGI невозможен, его больше не пробуют.
        let gdi = Grabber::new(w.display.rect).unwrap();
        (w.source, w.better) = (Some(Source::Gdi(gdi)), None);
        w.release();
        for _ in 0..10 {
            shared.lock().flow.forget();
            w.step().unwrap();
            assert!(!matches!(w.source, Some(Source::Dxgi(_))));
        }
    }
}
