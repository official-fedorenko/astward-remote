//! Модуль `screen` телефона: снимок и живой экран (docs/android.md, раздел 5, и docs/screen.md,
//! раздел 4). Картинку и касания делает Java через «Специальные возможности».

use crate::{
    gate::{Gate, Reply},
    lock,
    touch::{Hand, Op},
};
use homectl_module_sdk::{json, Done, Fail, Input, Inputs, Out, Task, Value};
use screen::{
    types::Rect,
    wire::{self, Parser, Record},
};
use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Condvar, Mutex, MutexGuard,
    },
    time::{Duration, Instant},
};

/// Чаще трёх раз в секунду Android снимать экран не даёт.
const PACE: Duration = Duration::from_millis(340);
const SHOT: Duration = Duration::from_secs(5);
const QUICK: Duration = Duration::from_secs(3);
const POLL: Duration = Duration::from_millis(250);
/// Реже агент счёл бы задачу зависшей.
const SIGN: Duration = Duration::from_secs(60);
/// Неподтверждённых кадров в пути.
const IN_FLIGHT: usize = 2;
/// Столько неудачных снимков подряд ещё не конец: телефон мог быть занят.
const MAX_MISSES: u32 = 5;
/// Поток записей к браузеру.
const LIVE: u8 = 4;
const RESULT: u8 = 3;

/// Живой сеанс на телефоне один: новый вытесняет прежний.
#[derive(Default)]
pub struct Screen {
    turn: AtomicU64,
}

impl Screen {
    pub fn run(
        &self,
        gate: &Arc<Gate>,
        task: Task,
        inputs: Inputs,
        out: &Out,
    ) -> Result<Done, Fail> {
        match task.action.as_str() {
            "info" => Ok(Done::result(gate.call("screen", &json!({}), QUICK)?.value)),
            "look" => look(gate, &task.args, out),
            "view" | "control" => self.live(gate, &task, inputs, out),
            other => Err(Fail::unknown_action(other)),
        }
    }

    fn live(&self, gate: &Arc<Gate>, task: &Task, inputs: Inputs, out: &Out) -> Result<Done, Fail> {
        let max_side = side(&task.args, 1920)?;
        let control = task.action == "control";
        // До показа: отсутствие разрешения должно быть видно сразу, а не после пустого экрана.
        gate.call("ready", &json!({}), QUICK)?;
        let turn = self.turn.fetch_add(1, Ordering::Relaxed) + 1;
        let shared = Arc::new(Shared {
            gate: gate.clone(),
            control,
            session: turn,
            state: Mutex::new(State {
                max_side,
                ..State::default()
            }),
            changed: Condvar::new(),
        });
        let (camera, to) = (shared.clone(), out.clone());
        spawn("screen", move || camera.finish(camera.film(&to)))?;
        if control {
            let hands = shared.clone();
            spawn("touch", move || hands.obey())?;
        }
        let result = self.listen(&shared, &inputs, turn);
        let mut s = shared.lock();
        s.quit = true;
        shared.changed.notify_all();
        // Поток картинки может стоять на записи: его отпустит закрытие задачи.
        let until = Instant::now() + Duration::from_secs(1);
        while !s.ended && Instant::now() < until {
            s = shared.wait(s, POLL);
        }
        result
    }

    fn listen(&self, shared: &Shared, inputs: &Inputs, turn: u64) -> Result<Done, Fail> {
        let mut parser = Parser::default();
        let (started, mut active) = (Instant::now(), Instant::now());
        let limit = if shared.control { 30 } else { 4 * 60 };
        loop {
            if self.turn.load(Ordering::Relaxed) != turn {
                return Err(Fail::new("replaced", "экран открыли в другом месте"));
            }
            if active.elapsed() > Duration::from_secs(limit * 60) {
                return Err(Fail::new("idle", format!("{limit} минут без действий")));
            }
            if let Some(f) = shared.lock().failed.take() {
                return Err(f);
            }
            match inputs.recv_timeout(POLL) {
                Some(Input::Cancel) => return Ok(Done::code(0)),
                Some(Input::Event { name, data }) if name == "viewer" => {
                    let Some(id) = data["id"].as_u64() else {
                        continue;
                    };
                    parser.clear();
                    active = Instant::now();
                    shared.viewer(id);
                }
                // Прежняя вкладка могла не дописать запись.
                Some(Input::Data(bytes)) if shared.lock().viewer != 0 => {
                    for r in parser.push(&bytes)? {
                        if !matches!(r, Record::Ack(_) | Record::Video(_)) {
                            active = Instant::now();
                        }
                        shared.record(r, started.elapsed().as_millis() as u64)?;
                    }
                }
                _ => {}
            }
        }
    }
}

fn spawn(name: &str, f: impl FnOnce() + Send + 'static) -> Result<(), Fail> {
    let b = std::thread::Builder::new().name(name.into());
    b.spawn(f).map(drop).map_err(Fail::from)
}

fn side(args: &Value, default: u64) -> Result<u32, Fail> {
    let side = match args.get("max_side") {
        None | Some(Value::Null) => Some(default),
        Some(v) => v.as_u64(),
    };
    side.filter(|s| wire::side_ok(*s))
        .map(|s| s as u32)
        .ok_or_else(|| Fail::bad_args("max_side: от 200 до 4096"))
}

fn look(gate: &Gate, args: &Value, out: &Out) -> Result<Done, Fail> {
    let ask = json!({"max_side": side(args, 1568)?, "session": 0, "whole": true});
    let until = Instant::now() + SHOT;
    let reply = loop {
        match gate.call("shot", &ask, SHOT) {
            // Только что снимал живой показ.
            Err(f) if f.code == "soon" && Instant::now() < until => std::thread::sleep(PACE),
            r => break r?,
        }
    };
    let shot = Shot::read(reply)?;
    let size = shot.jpeg.len();
    let about = json!({"stream": RESULT, "name": "screen.jpg", "size": size});
    out.event("artifact", about)?;
    out.data(RESULT, &shot.jpeg)?;
    out.eof(RESULT)?;
    Ok(Done::result(json!({
        "width": shot.size.0, "height": shot.size.1,
        "screen_width": shot.real.0, "screen_height": shot.real.1,
    })))
}

struct Shot {
    /// Настоящий экран и картинка, которую видит браузер.
    real: (u32, u32),
    size: (u32, u32),
    /// Что изменилось после прошлого снимка этого сеанса.
    place: Option<Rect>,
    jpeg: Vec<u8>,
}

impl Shot {
    fn read(r: Reply) -> Result<Self, Fail> {
        let v = &r.value;
        let list = |name: &str| -> Option<Vec<u32>> {
            let all = v[name].as_array()?.iter();
            all.map(|n| n.as_u64()?.try_into().ok()).collect()
        };
        let pair = |name: &str| match list(name)?[..] {
            [w, h] if (1..=16384).contains(&w) && (1..=16384).contains(&h) => Some((w, h)),
            _ => None,
        };
        let read = || {
            let (real, size) = (pair("real")?, pair("size")?);
            let place = match v["place"].is_null() {
                true => None,
                false => {
                    let [x, y, width, height] = list("place")?[..] else {
                        return None;
                    };
                    let fits = size.0.max(size.1) <= 4096
                        && width > 0
                        && height > 0
                        && x.checked_add(width)? <= size.0
                        && y.checked_add(height)? <= size.1;
                    Some(fits.then_some(Rect {
                        x: x as i32,
                        y: y as i32,
                        width,
                        height,
                    })?)
                }
            };
            Some((real, size, place))
        };
        let (real, size, place) =
            read().ok_or_else(|| Fail::internal("непонятный снимок экрана"))?;
        // Вид, номер и место записи тоже входят в её предел.
        if r.blob.len() + 64 > wire::MAX_OUT || (place.is_some() && r.blob.is_empty()) {
            return Err(Fail::internal("неподходящий размер снимка экрана"));
        }
        Ok(Self {
            real,
            size,
            place,
            jpeg: r.blob,
        })
    }
}

#[derive(Default)]
struct State {
    /// 0: вкладки нет.
    viewer: u64,
    /// Растёт с каждой вкладкой.
    arrivals: u64,
    /// Растёт, когда нужен новый `hello`.
    layout: u64,
    max_side: u32,
    paused: bool,
    /// Отправленные и ещё не подтверждённые кадры.
    sent: VecDeque<u32>,
    /// Настоящий размер экрана; нулевой, пока снимка не было.
    real: (u32, u32),
    hand: Hand,
    quit: bool,
    ended: bool,
    failed: Option<Fail>,
}

struct Shared {
    gate: Arc<Gate>,
    control: bool,
    /// Номер сеанса: новый начинается раньше, чем закончился вытесненный.
    session: u64,
    state: Mutex<State>,
    changed: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        lock(&self.state)
    }

    fn wait<'a>(&self, s: MutexGuard<'a, State>, limit: Duration) -> MutexGuard<'a, State> {
        let r = self.changed.wait_timeout(s, limit);
        r.unwrap_or_else(|e| e.into_inner()).0
    }

    fn viewer(&self, id: u64) {
        let mut s = self.lock();
        s.viewer = id;
        s.arrivals += 1;
        s.paused = false;
        s.sent.clear();
        s.hand.clear();
        self.changed.notify_all();
    }

    fn record(&self, r: Record, ms: u64) -> Result<(), Fail> {
        let mut s = self.lock();
        match r {
            Record::Ack(number) => {
                let Some(at) = s.sent.iter().position(|n| *n == number) else {
                    return Err(Fail::bad_args("подтверждён кадр, которого не было"));
                };
                s.sent.drain(..=at);
            }
            Record::Pause(on) => s.paused = on,
            Record::Select { max_side, .. } => {
                s.max_side = max_side;
                s.layout += 1;
            }
            Record::Video(_) => {}
            // Без размера экрана касание некуда перевести.
            other if self.control && s.real != (0, 0) => {
                let real = s.real;
                s.hand.record(other, ms, real);
            }
            _ => {}
        }
        self.changed.notify_all();
        Ok(())
    }

    fn finish(&self, result: Result<(), Fail>) {
        // Вкладка ушла: телефон больше не показывает, что на него смотрят.
        self.watch(false);
        let mut s = self.lock();
        s.failed = result.err();
        s.ended = true;
        self.changed.notify_all();
    }

    fn watch(&self, on: bool) {
        let args = json!({"on": on, "control": self.control, "session": self.session});
        let _ = self.gate.call("watch", &args, QUICK);
    }

    /// Поток касаний: одно за другим, следующее отменило бы незаконченное.
    fn obey(&self) {
        let mut s = self.lock();
        loop {
            if s.quit || s.ended {
                return;
            }
            let Some(op) = s.hand.next() else {
                s = self.wait(s, SIGN);
                continue;
            };
            let real = s.real;
            drop(s);
            self.perform(&op, real);
            s = self.lock();
        }
    }

    fn perform(&self, op: &Op, real: (u32, u32)) {
        let (what, args, limit) = op.ask(real);
        // Отказ здесь не конец: если пропало разрешение, об этом скажет снимок экрана.
        if let Err(f) = self.gate.call(what, &args, limit) {
            homectl_agent::log!("{what}: {}", f.code);
        }
    }

    /// Поток картинки. Пишет к браузеру только он, поэтому записи не перемешиваются.
    fn film(&self, out: &Out) -> Result<(), Fail> {
        let (mut arrivals, mut layout, mut watched) = (0, 0, false);
        // Кадр целиком и перед ним `hello`; размер картинки, о котором браузер знает.
        let (mut fresh, mut known) = (true, (0, 0));
        let (mut number, mut misses) = (0u32, 0);
        let started = Instant::now();
        let mut next = started;
        let mut signed = started;
        loop {
            let s = self.lock();
            if s.quit {
                return Ok(());
            }
            let viewer = s.viewer;
            if s.arrivals != arrivals {
                arrivals = s.arrivals;
                drop(s);
                out.event("viewer", json!({ "id": viewer }))?;
                fresh = true;
                if watched != (viewer != 0) {
                    watched = viewer != 0;
                    self.watch(watched);
                }
                continue;
            }
            if s.layout != layout {
                layout = s.layout;
                fresh = true;
            }
            if viewer != 0 && !fresh && signed.elapsed() >= SIGN {
                drop(s);
                signed = Instant::now();
                out.data(LIVE, &wire::state(0))?;
                continue;
            }
            let now = Instant::now();
            if viewer == 0 || s.paused || s.sent.len() >= IN_FLIGHT || now < next {
                let pause = if now < next { next - now } else { POLL };
                drop(self.wait(s, pause));
                continue;
            }
            let ask = json!({"max_side": s.max_side, "session": self.session, "whole": fresh});
            drop(s);
            next = now + PACE;
            let shot = match self.gate.call("shot", &ask, SHOT) {
                Ok(r) => Shot::read(r)?,
                Err(f) if f.code == "soon" => {
                    next = Instant::now() + PACE / 3;
                    continue;
                }
                Err(f) if matches!(f.code.as_str(), "timeout" | "internal") => {
                    misses += 1;
                    // Снимок мог получиться, но опоздать: чем он отличался, уже не узнать.
                    fresh = true;
                    if misses >= MAX_MISSES {
                        return Err(f);
                    }
                    continue;
                }
                Err(f) => return Err(f),
            };
            misses = 0;
            let mut s = self.lock();
            s.real = shot.real;
            if s.arrivals != arrivals || s.layout != layout {
                // Пока снимали, пришла другая вкладка: ей нужен кадр целиком.
                continue;
            }
            let Some(place) = shot.place else {
                continue;
            };
            let whole = (place.width, place.height) == shot.size;
            if (fresh || known != shot.size) && !whole {
                // Java потеряла счёт: просим целиком.
                fresh = true;
                continue;
            }
            number += 1;
            s.sent.push_back(number);
            drop(s);
            let mut bytes = Vec::with_capacity(shot.jpeg.len() + 512);
            if fresh || known != shot.size {
                bytes.extend(wire::hello(&self.hello(&shot)));
                bytes.extend(wire::state(0));
            }
            (fresh, known) = (false, shot.size);
            let flags = if whole { wire::WHOLE } else { 0 };
            let ms = started.elapsed().as_millis() as u32;
            bytes.extend(wire::frame(number, ms, shot.size, flags, 1));
            bytes.extend(wire::tile(number, place, &shot.jpeg));
            signed = Instant::now();
            out.data(LIVE, &bytes)?;
        }
    }

    fn hello(&self, shot: &Shot) -> Value {
        json!({
            "v": 1, "control": self.control, "display": 1, "codec": "jpeg",
            "width": shot.size.0, "height": shot.size.1,
            "displays": [{"display": 1, "width": shot.real.0, "height": shot.real.1, "primary": true}],
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strange_shots_are_refused() {
        let read = |place: Value, size: usize| {
            Shot::read(Reply {
                value: json!({"real": [1080, 2400], "size": [864, 1920], "place": place}),
                blob: vec![0; size],
            })
        };
        let s = read(json!([0, 1900, 864, 20]), 5).unwrap();
        assert_eq!((s.real, s.size), ((1080, 2400), (864, 1920)));
        assert!(read(Value::Null, 0).unwrap().place.is_none());
        for bad in [
            json!([0, 1900, 864, 21]),
            json!([0, 0, 0, 1]),
            json!([4294967295u32, 0, 2, 1]),
            json!([-1, 0, 1, 1]),
            json!([1, 2, 3]),
            json!("x"),
        ] {
            assert!(read(bad.clone(), 5).is_err(), "{bad}");
        }
        assert!(read(json!([0, 0, 1, 1]), 0).is_err());
        assert!(read(json!([0, 0, 1, 1]), wire::MAX_OUT).is_err());
        assert!(Shot::read(Reply::default()).is_err());
    }

    #[test]
    fn side_has_limits() {
        assert_eq!(side(&json!({}), 1920).unwrap(), 1920);
        assert_eq!(side(&json!({"max_side": 200}), 1).unwrap(), 200);
        for bad in [json!(199), json!(4097), json!("1000"), json!(-1)] {
            assert!(side(&json!({ "max_side": bad }), 1920).is_err());
        }
    }
}
