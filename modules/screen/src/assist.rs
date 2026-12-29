//! Действия нейросети: `info`, `look`, `act`, `wait` (docs/screen.md, 2).

use crate::{
    badge, capture, desktop,
    geometry::{display_json, View, MAX_SIDE},
    input::Injector,
    jpeg,
    steps::{self, Step, Until},
    types::{Button, Desktop, Display, Image, Rect},
};
use homectl_module_sdk::{json, Done, Fail, Inputs, Out, Task, Value, MAX_DATA};
use std::{
    thread,
    time::{Duration, Instant},
};
use windows::Win32::{
    Foundation::POINT,
    System::SystemInformation::GetTickCount,
    UI::{
        Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO},
        WindowsAndMessaging::{GetCursorPos, GetForegroundWindow, GetWindowTextW},
    },
};

const SIDE: u32 = 1568;
const QUALITY: u8 = 80;
/// Столько `act` работает самое большее.
const ACT_LIMIT: Duration = Duration::from_secs(50);
const POLL: Duration = Duration::from_millis(100);
const STILL: Duration = Duration::from_millis(500);
/// Мигающий курсор ввода изменением не считается.
const NOISE: usize = 96;
/// Чужой ввод настолько новее нашего, мс.
const OWNER_AFTER: i32 = 30;
/// Знаков за одну отправку: между ними проверяется, не пора ли остановиться.
const TEXT_PART: usize = 40;

/// Остановка на этих кодах — итог `act`, а не ошибка задачи.
const STOPS: [&str; 8] = [
    "wrong_window",
    "not_met",
    "user_active",
    "stopped_by_user",
    "elevated_window",
    "screen_locked",
    "secure_desktop",
    "view_changed",
];

pub fn info() -> Result<Done, Fail> {
    let state = match desktop::state() {
        Desktop::Normal => "normal",
        Desktop::Locked => "locked",
        Desktop::Secure => "secure_desktop",
    };
    let displays = display_json(&capture::displays()?);
    Ok(Done::result(json!({"state": state, "displays": displays})))
}

pub fn look(task: &Task, inputs: &Inputs, out: &Out) -> Result<Done, Fail> {
    let args = Args(&task.args);
    let side = args.int("max_side", 200, MAX_SIDE.into())?;
    let display = args.int("display", 1, u32::MAX.into())?;
    let view = args.view()?;
    let png = match args.string("format")? {
        None | Some("jpeg") => false,
        Some("png") => true,
        Some(_) => return Err(Fail::bad_args("format: jpeg или png")),
    };
    if view.is_some() && display.is_some() {
        return Err(Fail::bad_args("display: монитор уже назван в view"));
    }
    ready()?;
    let all = capture::displays()?;
    let view = match view {
        Some(view) => {
            view.check(&all)?;
            side.map_or(view, |s| view.scaled(s as u32))
        }
        None => View::whole(choose(&all, display)?, side.map_or(SIDE, |s| s as u32)),
    };
    Watch::start(inputs, &view, Duration::MAX)?;
    let mut result = report(&view);
    shoot(&view, png, inputs, out, &mut result)?;
    Ok(Done::result(result))
}

pub fn wait(task: &Task, inputs: &Inputs, out: &Out) -> Result<Done, Fail> {
    let args = Args(&task.args);
    let until = args.string("until")?.and_then(Until::parse);
    let until = until.ok_or_else(|| Fail::bad_args("until: change или still"))?;
    let limit = args.int("limit_ms", 100, 50_000)?.unwrap_or(10_000);
    let view = args.view()?;
    ready()?;
    let all = capture::displays()?;
    let view = match view {
        Some(view) => {
            view.check(&all)?;
            view
        }
        None => View::whole(choose(&all, None)?, SIDE),
    };
    let mut watch = Watch::start(inputs, &view, Duration::MAX)?;
    let met = watch.wait_for(until, view.region(), Duration::from_millis(limit))?;
    view.check(&capture::displays()?)?;
    let mut result = report(&view);
    shoot(&view, false, inputs, out, &mut result)?;
    result["met"] = met.into();
    Ok(Done::result(result))
}

pub fn act(task: &Task, inputs: &Inputs, out: &Out) -> Result<Done, Fail> {
    let args = Args(&task.args);
    let settle = args.int("settle_ms", 0, 5000)?.unwrap_or(300);
    let picture = args.bool("look")?.unwrap_or(true);
    let given = args.view()?;
    let text = args.string("steps")?;
    let text = text.ok_or_else(|| Fail::bad_args("нужно steps"))?;
    let steps = steps::parse(text, given.as_ref(), settle)?;
    ready()?;
    let all = capture::displays()?;
    let view = match given {
        Some(view) => view,
        None => View::whole(choose(&all, None)?, SIDE),
    };
    view.check(&all)?;

    let mut hand = Hand {
        watch: Watch::start(inputs, &view, ACT_LIMIT)?,
        injector: Injector::new(),
        view: given,
        sent: ticks(),
        cursor: None,
    };
    let mut done = 0;
    let mut end = Ok(());
    for step in &steps {
        end = hand.perform(step);
        if end.is_err() {
            break;
        }
        done += 1;
    }
    // Остановились посередине щелчка: ничего не оставляем нажатым, в том числе на снимке.
    hand.injector.release_all();
    let mut stopped = Stopped::from(end, done + 1)?;
    if stopped.is_none() {
        stopped = Stopped::from(hand.watch.sleep(Duration::from_millis(settle)), done)?;
    }
    // После этих остановок смотреть нельзя или не на что.
    let blind = [
        "stopped_by_user",
        "screen_locked",
        "secure_desktop",
        "view_changed",
    ];
    let mut result = if stopped.as_ref().is_some_and(|s| blind.contains(&&*s.code)) {
        json!({"view": view.to_string(), "window": null, "cursor": null})
    } else {
        let mut result = report(&view);
        if picture {
            let shot = view
                .check(&capture::displays()?)
                .and_then(|()| shoot(&view, false, inputs, out, &mut result));
            // Шаги уже выполнены: ошибка снимка не должна этого скрыть.
            match shot {
                Err(e) if e.code == "black_screen" => {
                    stopped = stopped.or(Some(Stopped {
                        step: done,
                        code: e.code,
                    }));
                }
                shot => stopped = stopped.or(Stopped::from(shot, done)?),
            }
        }
        result
    };
    result["done"] = done.into();
    result["total"] = steps.len().into();
    result["stopped"] = stopped.map_or(Value::Null, |s| json!({"step": s.step, "code": s.code}));
    Ok(Done::result(result))
}

struct Stopped {
    step: usize,
    code: String,
}

impl Stopped {
    /// Ошибка не из `STOPS` остаётся ошибкой задачи.
    fn from(end: Result<(), Fail>, step: usize) -> Result<Option<Self>, Fail> {
        match end {
            Ok(()) => Ok(None),
            Err(e) if STOPS.contains(&&*e.code) => Ok(Some(Self { step, code: e.code })),
            Err(e) => Err(e),
        }
    }
}

/// Аргументы задачи. Ошибки называют поле, но не повторяют значение.
struct Args<'a>(&'a Value);

impl<'a> Args<'a> {
    fn get(&self, name: &str) -> Option<&'a Value> {
        self.0.get(name).filter(|v| !v.is_null())
    }

    fn string(&self, name: &str) -> Result<Option<&'a str>, Fail> {
        let text = |v: &'a Value| v.as_str().ok_or_else(|| Fail::bad_args(name));
        self.get(name).map(text).transpose()
    }

    fn bool(&self, name: &str) -> Result<Option<bool>, Fail> {
        let flag = |v: &Value| v.as_bool().ok_or_else(|| Fail::bad_args(name));
        self.get(name).map(flag).transpose()
    }

    fn int(&self, name: &str, min: u64, max: u64) -> Result<Option<u64>, Fail> {
        let int = |v: &Value| {
            let n = v.as_u64().filter(|n| (min..=max).contains(n));
            n.ok_or_else(|| Fail::bad_args(format!("{name}: нужно целое от {min} до {max}")))
        };
        self.get(name).map(int).transpose()
    }

    /// `view`, сужённая до `area`.
    fn view(&self) -> Result<Option<View>, Fail> {
        let view = self.string("view")?.map(View::parse).transpose()?;
        match (view, self.string("area")?) {
            (Some(view), Some(area)) => Ok(Some(view.zoom(area)?.scaled(SIDE))),
            (None, Some(_)) => Err(Fail::bad_args("area: нужен view")),
            (view, None) => Ok(view),
        }
    }
}

fn choose(all: &[Display], number: Option<u64>) -> Result<&Display, Fail> {
    let first = all
        .first()
        .ok_or_else(|| Fail::new("no_display", "мониторов нет"))?;
    match number {
        None => Ok(all.iter().find(|d| d.primary).unwrap_or(first)),
        Some(n) => all
            .iter()
            .find(|d| u64::from(d.number) == n)
            .ok_or_else(|| Fail::new("no_display", "монитора с таким номером нет")),
    }
}

/// Экран доступен, и хозяин его не закрыл.
fn ready() -> Result<(), Fail> {
    if desktop::stopped() {
        return Err(crate::stopped_by_user());
    }
    match desktop::state() {
        Desktop::Normal => Ok(()),
        Desktop::Locked => Err(Fail::new("screen_locked", "экран заблокирован")),
        Desktop::Secure => Err(Fail::new(
            "secure_desktop",
            "открыт запрос прав администратора",
        )),
    }
}

fn report(view: &View) -> Value {
    let (title, handle) = foreground();
    let window = handle.then(|| {
        let title: String = title.chars().take(200).collect();
        json!({"title": title, "elevated": desktop::elevated_window()})
    });
    let cursor = cursor().and_then(|(x, y)| view.image_point(x, y));
    let cursor = cursor.map(|(x, y)| json!({"x": x, "y": y}));
    json!({"view": view.to_string(), "window": window, "cursor": cursor})
}

/// Снимок в поток 3; размер картинки добавляется в `result`.
fn shoot(view: &View, png: bool, i: &Inputs, out: &Out, result: &mut Value) -> Result<(), Fail> {
    let grab = |area| {
        // Экран мог закрыться уже после проверки: тогда виноват не захват.
        capture::grab(area).map_err(|e| ready().err().unwrap_or(e))
    };
    let image = grab(view.region())?;
    // Чёрной бывает и часть обычного экрана, поэтому тогда смотрим на весь.
    if black(&image) && (view.is_whole() || black(&grab(view.monitor())?)) {
        return Err(Fail::new(
            "black_screen",
            "система отдала полностью чёрный экран: он выключен или закрыт от захвата",
        ));
    }
    let image = capture::shrink(image, view.width, view.height);
    let (data, name) = if png {
        (jpeg::png(&image)?, "screen.png")
    } else {
        (jpeg::jpeg(&image, QUALITY)?, "screen.jpg")
    };
    let artifact = json!({"stream": 3, "name": name, "size": data.len()});
    out.event("artifact", artifact)?;
    for part in data.chunks(MAX_DATA) {
        if i.cancelled() {
            return Err(Fail::internal("отменено"));
        }
        out.data(3, part)?;
    }
    out.eof(3)?;
    result["width"] = view.width.into();
    result["height"] = view.height.into();
    Ok(())
}

/// Следит за остановкой и держит полоску, пока идёт действие.
struct Watch<'a> {
    inputs: &'a Inputs,
    corner: (i32, i32),
    started: Instant,
    limit: Duration,
    touched: Instant,
}

impl<'a> Watch<'a> {
    fn start(inputs: &'a Inputs, view: &View, limit: Duration) -> Result<Self, Fail> {
        let Rect { x, y, .. } = view.monitor();
        badge::touch(x, y)?;
        Ok(Self {
            inputs,
            corner: (x, y),
            started: Instant::now(),
            limit,
            touched: Instant::now(),
        })
    }

    fn check(&mut self) -> Result<(), Fail> {
        if self.inputs.cancelled() {
            return Err(Fail::internal("отменено"));
        }
        ready()?;
        if self.started.elapsed() > self.limit {
            return Err(Fail::new("not_met", "вышло время действия"));
        }
        if self.touched.elapsed() > Duration::from_secs(5) {
            badge::touch(self.corner.0, self.corner.1)?;
            self.touched = Instant::now();
        }
        Ok(())
    }

    fn sleep(&mut self, time: Duration) -> Result<(), Fail> {
        let until = Instant::now() + time;
        loop {
            self.check()?;
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(());
            }
            thread::sleep(left.min(POLL));
        }
    }

    /// `false`: не дождались.
    fn wait_for(&mut self, until: Until, area: Rect, limit: Duration) -> Result<bool, Fail> {
        let end = Instant::now() + limit;
        let mut base = capture::grab(area)?;
        let mut since = Instant::now();
        loop {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(false);
            }
            self.sleep(left.min(POLL))?;
            let now = capture::grab(area)?;
            // Сравниваем с опорным кадром, а не с прошлым: иначе медленное изменение не заметить.
            let changed = differs(&base, &now);
            match until {
                Until::Change if changed => return Ok(true),
                Until::Still if changed => (base, since) = (now, Instant::now()),
                Until::Still if since.elapsed() >= STILL => return Ok(true),
                _ => {}
            }
        }
    }
}

struct Hand<'a> {
    watch: Watch<'a>,
    injector: Injector,
    view: Option<View>,
    /// Время нашей последней отправки, `GetTickCount`.
    sent: u32,
    /// Куда поставлен курсор.
    cursor: Option<(i32, i32)>,
}

impl Hand<'_> {
    fn perform(&mut self, step: &Step) -> Result<(), Fail> {
        self.watch.check()?;
        if let Some(view) = &self.view {
            view.check(&capture::displays()?)?;
        }
        match step {
            Step::Move(at) => self.go(*at),
            Step::Click {
                at,
                button,
                count,
                hold,
            } => {
                self.go(*at)?;
                self.keys(hold, true)?;
                for _ in 0..*count {
                    self.button(*button, true)?;
                    self.button(*button, false)?;
                }
                self.keys(hold, false)
            }
            Step::Drag {
                from,
                to,
                button,
                ms,
            } => {
                self.go(*from)?;
                self.button(*button, true)?;
                let started = Instant::now();
                loop {
                    let part = started.elapsed().as_secs_f64() * 1000.0 / *ms as f64;
                    let part = part.min(1.0);
                    let between = |a: i32, b: i32| a + (f64::from(b - a) * part).round() as i32;
                    self.go((between(from.0, to.0), between(from.1, to.1)))?;
                    if part >= 1.0 {
                        break;
                    }
                }
                self.button(*button, false)
            }
            Step::Scroll { at, dx, dy } => {
                self.go(*at)?;
                // По щелчку: многие программы из одного большого поворота делают один шаг.
                for n in 0..dx.abs().max(dy.abs()) {
                    let tick = |d: i32| if n < d.abs() { 120 * d.signum() } else { 0 };
                    self.send(|i| i.wheel(tick(*dx), tick(*dy)))?;
                    thread::sleep(Duration::from_millis(5));
                }
                Ok(())
            }
            Step::Key { keys, count } => {
                for _ in 0..*count {
                    self.keys(keys, true)?;
                    self.keys(keys, false)?;
                    thread::sleep(Duration::from_millis(5));
                }
                Ok(())
            }
            Step::Text(text) => {
                let all: Vec<char> = text.chars().collect();
                for part in all.chunks(TEXT_PART) {
                    let part: String = part.iter().collect();
                    self.send(|i| i.text(&part))?;
                    thread::sleep(Duration::from_millis(10));
                }
                Ok(())
            }
            Step::Wait { ms, until: None } => self.watch.sleep(Duration::from_millis(*ms)),
            Step::Wait {
                ms,
                until: Some((until, area)),
            } => {
                let region = match area.or(self.view) {
                    Some(view) => view.region(),
                    None => choose(&capture::displays()?, None)?.rect,
                };
                let limit = Duration::from_millis(*ms);
                if self.watch.wait_for(*until, region, limit)? {
                    return Ok(());
                }
                Err(Fail::new("not_met", "не дождались"))
            }
            Step::Expect(text) => {
                if foreground().0.to_lowercase().contains(text) {
                    return Ok(());
                }
                Err(Fail::new("wrong_window", "активно другое окно"))
            }
        }
    }

    /// Все проверки перед каждой отправкой.
    fn send(&mut self, f: impl FnOnce(&mut Injector) -> Result<(), Fail>) -> Result<(), Fail> {
        self.watch.check()?;
        let away = |(x, y): (i32, i32)| {
            cursor().is_some_and(|(a, b)| a.abs_diff(x) > 2 || b.abs_diff(y) > 2)
        };
        if last_input().wrapping_sub(self.sent) as i32 > OWNER_AFTER
            || self.cursor.is_some_and(away)
        {
            return Err(Fail::new("user_active", "за компьютером кто-то работает"));
        }
        if desktop::elevated_window() {
            return Err(elevated());
        }
        let sent = f(&mut self.injector);
        self.sent = ticks();
        sent
    }

    fn go(&mut self, (x, y): (i32, i32)) -> Result<(), Fail> {
        self.send(|i| i.move_to(x, y))?;
        self.cursor = Some((x, y));
        // Раньше система отдаёт прежнее место; под нагрузкой ждём дольше.
        for _ in 0..10 {
            thread::sleep(Duration::from_millis(15));
            if cursor().is_none_or(|(a, b)| a.abs_diff(x) <= 2 && b.abs_diff(y) <= 2) {
                break;
            }
        }
        Ok(())
    }

    fn button(&mut self, button: Button, down: bool) -> Result<(), Fail> {
        if down && self.cursor.is_some_and(|(x, y)| desktop::elevated_at(x, y)) {
            return Err(elevated());
        }
        self.send(|i| i.button(button, down))?;
        thread::sleep(Duration::from_millis(20));
        Ok(())
    }

    fn keys(&mut self, keys: &[u16], down: bool) -> Result<(), Fail> {
        if keys.is_empty() {
            return Ok(());
        }
        self.send(|i| {
            if down {
                keys.iter().try_for_each(|vk| i.key(*vk, true))
            } else {
                keys.iter().rev().try_for_each(|vk| i.key(*vk, false))
            }
        })
    }
}

fn elevated() -> Fail {
    Fail::new("elevated_window", "окно программы с правами администратора")
}

fn differs(a: &Image, b: &Image) -> bool {
    let points = a
        .bgra
        .as_chunks::<4>()
        .0
        .iter()
        .zip(b.bgra.as_chunks::<4>().0);
    points
        .filter(|(a, b)| a[..3] != b[..3])
        .nth(NOISE)
        .is_some()
}

fn black(image: &Image) -> bool {
    image
        .bgra
        .as_chunks::<4>()
        .0
        .iter()
        .all(|p| p[..3] == [0; 3])
}

/// Заголовок активного окна и есть ли оно вообще.
fn foreground() -> (String, bool) {
    let mut buf = [0u16; 1024];
    // SAFETY: длина буфера передаётся вместе с ним.
    let (window, len) = unsafe {
        let window = GetForegroundWindow();
        (window, GetWindowTextW(window, &mut buf))
    };
    let title = String::from_utf16_lossy(&buf[..len.max(0) as usize]);
    (title, !window.is_invalid())
}

fn cursor() -> Option<(i32, i32)> {
    let mut p = POINT::default();
    // SAFETY: указатель на локальную переменную.
    unsafe { GetCursorPos(&mut p) }.ok()?;
    Some((p.x, p.y))
}

fn ticks() -> u32 {
    // SAFETY: без указателей.
    unsafe { GetTickCount() }
}

/// Время последнего ввода в сеансе, чьего угодно.
fn last_input() -> u32 {
    let mut info = LASTINPUTINFO {
        cbSize: size_of::<LASTINPUTINFO>() as u32,
        dwTime: 0,
    };
    // SAFETY: размер структуры указан.
    if unsafe { GetLastInputInfo(&mut info) }.as_bool() {
        info.dwTime
    } else {
        ticks()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(changed: usize) -> Image {
        let mut bgra = vec![0; 400 * 4];
        for p in bgra.as_chunks_mut::<4>().0.iter_mut().take(changed) {
            p[1] = 1;
        }
        Image {
            width: 20,
            height: 20,
            bgra,
        }
    }

    #[test]
    fn blinking_caret_is_not_a_change() {
        assert!(!differs(&image(0), &image(96)));
        assert!(differs(&image(0), &image(97)));
        assert!(black(&image(0)) && !black(&image(1)));
    }

    #[test]
    fn only_known_codes_become_a_stop() {
        let stop = Stopped::from(Err(Fail::new("wrong_window", "")), 3);
        assert!(stop.is_ok_and(|s| s.is_some_and(|s| s.step == 3 && s.code == "wrong_window")));
        assert!(Stopped::from(Err(Fail::internal("")), 1).is_err());
        assert!(Stopped::from(Ok(()), 1).is_ok_and(|s| s.is_none()));
    }
}
