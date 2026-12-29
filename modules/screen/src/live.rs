//! Живой поток: этот поток разбирает вход, второй снимает и пишет. Пишет только он: кадр и
//! его плитки идут подряд, а запись может надолго встать, пока сеть занята.

use crate::{
    badge::Badge,
    capture, cursor, desktop,
    dxgi::{Duplicate, Refused},
    flow::{Flow, FPS},
    gdi::Grabber,
    geometry,
    input::Injector,
    jpeg, stopped_by_user,
    tiles::{differ, Cells, Shrinker, SHARP_BESIDE, SHARP_CELLS},
    types::{Desktop, Display, Image, Rect},
    wire::{self, Parser, Record},
};
use homectl_module_sdk::{json, Done, Fail, Input, Inputs, Out, Task, Value};
use std::{
    sync::{Arc, Condvar, Mutex, MutexGuard},
    time::{Duration, Instant},
};
use windows::{
    core::w,
    Win32::{
        Foundation::{CloseHandle, HANDLE, WAIT_ABANDONED, WAIT_OBJECT_0},
        System::Threading::{
            CreateEventW, CreateMutexW, ReleaseMutex, ResetEvent, SetEvent, WaitForSingleObject,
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

pub fn run(task: &Task, inputs: Inputs, out: &Out, control: bool) -> Result<Done, Fail> {
    let (display, max_side) = arguments(&task.args)?;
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
    let shared = Arc::new(Shared {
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
            quit: false,
            ended: false,
            failed: None,
        }),
        changed: Condvar::new(),
    });
    let (theirs, to) = (shared.clone(), out.clone());
    std::thread::spawn(move || {
        let failed = Writer::new(&theirs, to).run().err();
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
        parser: Parser::default(),
        control,
        active: Instant::now(),
    };
    let result = reader.run();
    // Клавиши, полоска и очередь отпускаются сразу: запись итога может ждать сеть.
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

fn arguments(args: &Value) -> Result<(Option<u64>, u32), Fail> {
    let int = |name: &str| match args.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v.as_u64().map(Some).ok_or_else(|| Fail::bad_args(name)),
    };
    // Пока кодек один, список браузера ни на что не влияет.
    if !matches!(
        args.get("codecs"),
        None | Some(Value::Null | Value::String(_))
    ) {
        return Err(Fail::bad_args("codecs"));
    }
    let side = int("max_side")?.unwrap_or(1920);
    if !wire::side_ok(side) {
        return Err(Fail::bad_args("max_side: от 200 до 4096"));
    }
    Ok((int("display")?, side as u32))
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
    quit: bool,
    ended: bool,
    failed: Option<Fail>,
}

impl Shared {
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
    badge: Option<(Rect, Badge)>,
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
                        self.viewer(id);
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
        let place = (s.viewer != 0).then_some(s.selected.rect);
        drop(s);
        if moved {
            self.injector.release_all();
        }
        self.mark(place);
        Ok(())
    }

    /// Полоска: есть, пока есть вкладка, и на том мониторе, который видно.
    fn mark(&mut self, place: Option<Rect>) {
        if self.badge.as_ref().map(|b| b.0) != place {
            self.badge = None;
            self.badge = place.map(|r| (r, Badge::show(self.control, r)));
        }
    }

    fn viewer(&mut self, id: u64) {
        self.parser.clear();
        self.injector.release_all();
        self.active = Instant::now();
        let place = self.shared.lock().selected.rect;
        // До первого кадра: незаметно смотреть нельзя.
        self.mark((id != 0).then_some(place));
        let mut s = self.shared.lock();
        s.viewer = id;
        s.arrivals += 1;
        s.paused = false;
        self.shared.changed.notify_all();
    }

    fn records(&mut self, bytes: &[u8]) -> Result<(), Fail> {
        // Прежняя вкладка могла не дописать запись.
        if self.shared.lock().viewer == 0 {
            return Ok(());
        }
        for r in self.parser.push(bytes)? {
            if !matches!(r, Record::Ack(_)) {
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
            Record::Select { display, max_side } => {
                let known = s.displays.iter().find(|d| d.number == u32::from(display));
                let Some(d) = known.cloned() else {
                    return Ok(());
                };
                let place = d.rect;
                s.selected = d;
                s.max_side = max_side;
                drop(s);
                self.injector.release_all();
                self.mark(Some(place));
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
    fn new(shared: &'a Shared, out: Out) -> Self {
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
        loop {
            let mut s = self.shared.lock();
            if s.quit {
                return Ok(());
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
                continue;
            }
            if s.viewer == 0 {
                drop(self.shared.changed.wait(s));
                continue;
            }
            if self.layout != s.layout {
                drop(s);
                self.greet()?;
                continue;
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
            drop(s);

            if self.state != Some(state) || now >= self.state_at + REMIND {
                (self.state, self.state_at) = (Some(state), now);
                self.send(&wire::state(state))?;
            }
            if !visible {
                if now >= self.used_at + RELEASE {
                    self.source = None;
                }
                self.sleep(now + POLL);
                continue;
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
                continue;
            }
            self.frame(rest)?;
        }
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

    fn release(&mut self) {
        (self.source, self.picture) = (None, None);
    }

    /// `hello` и всё, что вкладка должна узнать заново.
    fn greet(&mut self) -> Result<(), Fail> {
        let s = self.shared.lock();
        self.layout = s.layout;
        if self.display.rect != s.selected.rect {
            self.release();
            (self.better, self.refusals) = (Some(Instant::now()), 0);
        }
        self.display = s.selected.clone();
        self.max_side = s.max_side;
        let (width, height) = self.size();
        let hello = json!({
            "v": 1, "control": s.control, "display": self.display.number, "codec": "jpeg",
            "width": width, "height": height, "displays": geometry::display_json(&s.displays),
        });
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
                self.source = None;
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
        let changed = p.cells.take_changed(now);
        let sharp = match (changed.is_empty(), rest) {
            (true, false) => Vec::new(),
            (true, true) => p.cells.take_rested(now, SHARP_CELLS),
            (false, _) => p.cells.take_rested(now, SHARP_BESIDE),
        };
        let gdi = matches!(self.source, Some(Source::Gdi(_)));
        if changed.is_empty() && sharp.is_empty() {
            // GDI не ждёт изменений сам, а каждый снимок стоит процессора.
            if gdi {
                let quiet = now > self.changed_at + Duration::from_secs(1);
                self.next_frame = begin + FRAME * if quiet { 2 } else { 1 };
            }
            return Ok(());
        }
        // От прошлого срока, а не от начала: система будит с опозданием до 16 мс.
        self.next_frame = (self.next_frame + FRAME).max(begin);
        if !changed.is_empty() {
            self.changed_at = now;
        }
        let image = match p.shrinker {
            Some(_) => &p.small,
            None => &p.screen,
        };
        let rough = changed.iter().map(|r| (r, QUALITY));
        let tiles = rough
            .chain(sharp.iter().map(|r| (r, SHARP)))
            .map(|(r, quality)| Ok((*r, squeeze(image, *r, quality)?)))
            .collect::<Result<Vec<_>, Fail>>()?;
        let flags = if p.whole { wire::WHOLE } else { 0 };
        p.whole = false;
        let size = (image.width, image.height);
        let number = self.shared.lock().flow.begin(begin);
        let ms = begin.duration_since(self.started).as_millis() as u32;
        self.packet(wire::frame(number, ms, size, flags, tiles.len()))?;
        for (r, jpeg) in &tiles {
            // Новой вкладке остаток старого кадра не нужен, она начнёт с целого.
            if self.shared.lock().arrivals != self.arrivals {
                break;
            }
            let tile = wire::tile(number, *r, jpeg);
            self.packet(tile)?;
        }
        Ok(())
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
                match d.next(left.as_millis() as u32, &mut p.screen) {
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
