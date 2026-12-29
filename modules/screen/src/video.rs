//! Видео живого потока: какой кодер работает, когда он нужен, с какой частотой. Кодер живёт в
//! своём потоке: чужой драйвер может зависнуть, а сеанс из-за этого вставать не должен.

use crate::{
    avc::{self, Frame, Tidy},
    convert::Nv12,
    types::{Image, Rect},
    wire,
};
use std::{
    sync::mpsc::{channel, Receiver, Sender, TryRecvError},
    time::{Duration, Instant},
};

/// Частота, на которую настроены кодеры, она же наибольшая.
pub const FPS: u32 = 60;
/// Программный кодер тратит процессор, а не видеокарту.
const SOFT_FPS: f64 = 30.0;
const LEAST_FPS: f64 = 15.0;
/// Доля одного ядра, выше которой частота снижается.
const LOAD: f64 = 0.5;
/// Кодер создаётся и проверяется: на холодную драйвер грузится до секунды и дольше.
const START: Duration = Duration::from_secs(5);
/// Столько кодеров подряд зависло при создании: дело не в них, а в самой Media Foundation.
const HANGS: usize = 3;
/// Столько раз подряд кодер создавали без успеха.
const TRIES: usize = 10;
/// Работающий кодер молчит столько: считаем зависшим.
const SILENT: Duration = Duration::from_secs(1);
/// Ключевой кадр по просьбе браузера не чаще.
const KEY_EVERY: Duration = Duration::from_secs(1);
/// Вместе с областями должен войти в одну запись.
const MAX_FRAME: usize = wire::MAX_OUT - 1024;
/// Больше областей в записи не называем.
const MAX_AREAS: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Setup {
    /// Чётные.
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub level: u8,
    /// Бит в секунду при частоте `fps`.
    pub rate: u32,
}

/// Кадр на входе — кадр на выходе, без ожидания следующих.
pub trait Coder {
    fn encode(&mut self, nv12: &[u8], key: bool, rate: u32) -> Result<Vec<u8>, String>;
    fn hardware(&self) -> bool;
}

/// Кодер с этим номером; `None`: кодеры кончились.
pub type Open = fn(usize, &Setup) -> Option<Result<Box<dyn Coder>, String>>;

struct Job {
    nv12: Vec<u8>,
    key: bool,
    rate: u32,
}

/// Картинка возвращается, чтобы не выделять память на каждый кадр.
struct Reply {
    nv12: Vec<u8>,
    frame: Result<Frame, String>,
}

struct Ready {
    hardware: bool,
    level: u8,
}

struct Worker {
    /// Итог пробы; `None`: кодеры кончились.
    started: Receiver<Option<Result<Ready, String>>>,
    jobs: Sender<Job>,
    replies: Receiver<Reply>,
}

impl Worker {
    fn start(open: Open, index: usize, setup: Setup) -> Self {
        let (tell, started) = channel();
        let (jobs, todo) = channel::<Job>();
        let (done, replies) = channel();
        // Не создался поток: каналы закроются, и это увидят как отказ кодера.
        let _ = std::thread::Builder::new().spawn(move || {
            let mut coder = match open(index, &setup) {
                Some(Ok(c)) => c,
                other => {
                    let _ = tell.send(other.map(|r| Err(r.err().unwrap_or_default())));
                    return;
                }
            };
            let mut tidy = Tidy::new(setup.width, setup.height);
            let result = trial(&mut *coder, &mut tidy, &setup).map(|()| Ready {
                hardware: coder.hardware(),
                level: tidy.level,
            });
            let fit = result.is_ok();
            if tell.send(Some(result)).is_err() || !fit {
                return;
            }
            for job in todo {
                let frame = encode(&mut *coder, &mut tidy, &job.nv12, job.key, job.rate);
                let nv12 = job.nv12;
                if done.send(Reply { nv12, frame }).is_err() {
                    return;
                }
            }
        });
        Self {
            started,
            jobs,
            replies,
        }
    }
}

fn encode(
    coder: &mut dyn Coder,
    tidy: &mut Tidy,
    nv12: &[u8],
    key: bool,
    rate: u32,
) -> Result<Frame, String> {
    let frame = tidy.frame(&coder.encode(nv12, key, rate)?)?;
    // Без него браузеру не с чего начать.
    if key && !frame.key {
        return Err("ключевой кадр по просьбе не выдан".into());
    }
    Ok(frame)
}

/// Система перечисляет и кодеры, для которых нет видеокарты, а некоторые создаются, но не
/// работают. Годен тот, кто сразу выдал обычный кадр и ключевой по просьбе.
fn trial(coder: &mut dyn Coder, tidy: &mut Tidy, setup: &Setup) -> Result<(), String> {
    let grey = vec![128; setup.width as usize * setup.height as usize * 3 / 2];
    for key in [true, false, true] {
        let frame = encode(coder, tidy, &grey, key, setup.rate)?;
        if frame.key != key {
            return Err("ключевой кадр без просьбы".into());
        }
    }
    Ok(())
}

enum State {
    Idle,
    /// Кодер создаётся; до этого времени он не опоздал.
    Starting(Worker, Instant),
    Working(Worker),
    /// Ни один не подошёл, или видео не показывает браузер.
    Over,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Offer {
    /// Кодер ещё создаётся или меняется: пока плитками.
    Wait,
    Ready,
    /// Видео больше не будет.
    Over,
}

pub struct Video {
    open: Open,
    /// Номер кодера. Назад не возвращается: отказавший откажет снова.
    index: usize,
    state: State,
    /// Созданий подряд без успеха; из них зависших.
    tries: usize,
    hangs: usize,
    setup: Setup,
    pub picture: Nv12,
    pub pace: Pace,
    /// Следующий кадр видео должен быть ключевым.
    need_key: bool,
    /// Браузер просил ключевой и ещё не получил.
    asked: bool,
    /// Этим кадром просьбу и исполняем.
    granted: bool,
    /// Когда ключевой послан или хотя бы пробовали.
    key_at: Option<Instant>,
    /// Когда послан последний кадр видео.
    sent_at: Option<Instant>,
    hardware: bool,
}

impl Video {
    /// `None`: картинка больше, чем умеют кодеры.
    pub fn new(open: Open, width: u32, height: u32) -> Option<Self> {
        let picture = Nv12::new(width, height);
        Some(Self {
            open,
            index: 0,
            state: State::Idle,
            tries: 0,
            hangs: 0,
            setup: setup(&picture)?,
            picture,
            pace: Pace::new(FPS.into()),
            need_key: true,
            asked: false,
            granted: false,
            key_at: None,
            sent_at: None,
            hardware: false,
        })
    }

    /// Новая картинка: другой размер или другая вкладка. `false`: такой размер не по силам.
    pub fn reset(&mut self, width: u32, height: u32) -> bool {
        let picture = Nv12::new(width, height);
        let Some(setup) = setup(&picture) else {
            return false;
        };
        let same = (setup.width, setup.height) == (self.setup.width, self.setup.height);
        if !same {
            self.setup = setup;
            self.close();
        }
        self.picture = picture;
        (self.need_key, self.asked, self.granted) = (true, false, false);
        true
    }

    pub fn over(&self) -> bool {
        matches!(self.state, State::Over)
    }

    /// Держит ли кодер.
    #[cfg(test)]
    pub fn busy(&self) -> bool {
        matches!(self.state, State::Starting(..) | State::Working(_))
    }

    /// Уровень H.264 для строки кодека.
    pub fn level(&self) -> u8 {
        self.setup.level
    }

    /// Отпускает кодер; потом он создастся снова.
    pub fn close(&mut self) {
        // Успел создаться, но не понадобился: это не неудача.
        if let State::Starting(worker, _) = &self.state {
            if let Ok(Some(Ok(_))) = worker.started.try_recv() {
                (self.tries, self.hangs) = (0, 0);
            }
        }
        if !self.over() {
            self.state = State::Idle;
        }
        self.need_key = true;
        self.sent_at = None;
    }

    /// Видео больше не нужно до конца сеанса.
    pub fn finish(&mut self) {
        self.state = State::Over;
        self.picture.bytes = Vec::new();
    }

    pub fn ask_key(&mut self) {
        self.asked = true;
    }

    /// Пора ли исполнить просьбу о ключевом кадре. Если с ним не выйдет, просьба остаётся.
    pub fn take_asked(&mut self, now: Instant) -> bool {
        let early = self.key_at.is_some_and(|t| now < t + KEY_EVERY);
        self.granted = self.asked && !early;
        if self.granted {
            (self.need_key, self.key_at) = (true, Some(now));
        }
        self.granted
    }

    /// Крупное ли изменение: видео или плитки. Пока браузер ждёт ключевой кадр, прочие кадры
    /// видео он не покажет.
    pub fn wants(&self, now: Instant, changed: &[Rect]) -> bool {
        let area: u64 = changed.iter().map(area).sum();
        let all = u64::from(self.setup.width) * u64::from(self.setup.height);
        let lately = |t: Instant| now < t + Duration::from_millis(500);
        let may = !self.over() && (!self.asked || self.granted);
        may && large(area, all, self.sent_at.is_some_and(lately))
    }

    /// Есть ли кодер. Создаёт его и переходит к следующему, никогда не ждёт.
    pub fn offer(&mut self, now: Instant, rate: u32) -> Offer {
        loop {
            match &self.state {
                State::Over => return Offer::Over,
                State::Working(_) => return Offer::Ready,
                State::Idle if self.tries >= TRIES || self.hangs >= HANGS => self.finish(),
                State::Idle => {
                    self.tries += 1;
                    self.setup.rate = rate;
                    let worker = Worker::start(self.open, self.index, self.setup);
                    self.state = State::Starting(worker, now + START);
                }
                State::Starting(worker, until) => match worker.started.try_recv() {
                    Ok(Some(Ok(ready))) => {
                        let State::Starting(worker, _) =
                            std::mem::replace(&mut self.state, State::Idle)
                        else {
                            continue;
                        };
                        self.state = State::Working(worker);
                        (self.tries, self.hangs) = (0, 0);
                        self.hardware = ready.hardware;
                        self.setup.level = self.setup.level.max(ready.level);
                        self.pace = Pace::new(match ready.hardware {
                            true => FPS.into(),
                            false => SOFT_FPS,
                        });
                        self.need_key = true;
                    }
                    Ok(None) => self.finish(),
                    Err(TryRecvError::Empty) if now < *until => return Offer::Wait,
                    Err(TryRecvError::Empty) => {
                        self.hangs += 1;
                        self.next();
                    }
                    Ok(Some(Err(_))) | Err(TryRecvError::Disconnected) => self.next(),
                },
            }
        }
    }

    fn next(&mut self) {
        self.index += 1;
        self.close();
    }

    /// Кадр видео из `image`. `None`: кодер отказал, кадр надо послать плитками.
    /// `rate`: сколько бит в секунду сейчас выдержит сеть.
    pub fn encode(&mut self, image: &Image, now: Instant, rate: u32) -> Option<Frame> {
        let State::Working(worker) = &self.state else {
            return None;
        };
        self.picture.update(image);
        // Кодер делит поток на кадры по своей частоте, а настоящая может быть ниже.
        let per_frame = f64::from(rate) * f64::from(FPS) / self.pace.fps;
        let job = Job {
            nv12: std::mem::take(&mut self.picture.bytes),
            key: self.need_key,
            rate: per_frame as u32,
        };
        let sent = worker.jobs.send(job).ok();
        let reply = sent.and_then(|()| worker.replies.recv_timeout(SILENT).ok());
        let frame = reply.and_then(|r| {
            self.picture.bytes = r.nv12;
            r.frame.ok()
        });
        let Some(frame) = frame else {
            self.next();
            return None;
        };
        if frame.bytes.len() > MAX_FRAME {
            // Программный кодер предела не соблюдает. Кадр пропал, дальше только с ключевого.
            self.need_key = true;
            return None;
        }
        if frame.key {
            self.key_at = Some(now);
            (self.asked, self.granted) = (false, false);
        }
        self.need_key = false;
        self.sent_at = Some(now);
        Some(frame)
    }
}

fn setup(picture: &Nv12) -> Option<Setup> {
    let (width, height) = (picture.width, picture.height);
    Some(Setup {
        width,
        height,
        fps: FPS,
        level: avc::level(width, height, FPS).or_else(|| avc::level(width, height, 30))?,
        rate: 0,
    })
}

fn area(r: &Rect) -> u64 {
    u64::from(r.width) * u64::from(r.height)
}

/// Порог в долях картинки. Начатое движение остаётся видео и при меньших изменениях: иначе
/// ролик с тихими местами прыгал бы между чётким и мягким.
fn large(changed: u64, all: u64, lately: bool) -> bool {
    changed * if lately { 24 } else { 12 } >= all
}

/// Области для записи `video`.
pub fn areas(changed: Vec<Rect>) -> Vec<Rect> {
    let Some(first) = changed.first().filter(|_| changed.len() > MAX_AREAS) else {
        return changed;
    };
    let all = changed.iter().fold(*first, |a, b| {
        let (x, y) = (a.x.min(b.x), a.y.min(b.y));
        let right = (a.x + a.width as i32).max(b.x + b.width as i32);
        let bottom = (a.y + a.height as i32).max(b.y + b.height as i32);
        Rect {
            x,
            y,
            width: right.abs_diff(x),
            height: bottom.abs_diff(y),
        }
    });
    vec![all]
}

/// Частота кадров видео по тому, сколько процессора она стоит на самом деле.
pub struct Pace {
    pub fps: f64,
    most: f64,
    /// Начало замера и процессорное время тогда.
    from: Option<(Instant, Duration)>,
    last: Option<Instant>,
}

impl Pace {
    fn new(most: f64) -> Self {
        Self {
            // Полная частота только после замера: на слабом процессоре она заняла бы его целиком.
            fps: most.min(SOFT_FPS),
            most,
            from: None,
            last: None,
        }
    }

    pub fn interval(&self) -> Duration {
        Duration::from_secs_f64(1.0 / self.fps)
    }

    /// Послан кадр видео; `used`: процессорное время программы с её начала.
    pub fn frame(&mut self, now: Instant, used: Duration) {
        // Замер с паузой внутри показал бы нагрузку меньше настоящей.
        let whole = self
            .last
            .is_some_and(|t| now < t + Duration::from_millis(150));
        self.last = Some(now);
        let Some((at, before)) = self.from.filter(|_| whole) else {
            self.from = Some((now, used));
            return;
        };
        let time = now.saturating_duration_since(at);
        if time < Duration::from_millis(500) {
            return;
        }
        self.from = Some((now, used));
        let load = used.saturating_sub(before).as_secs_f64() / time.as_secs_f64();
        let best = self.fps * (LOAD * 0.9) / load.max(0.01);
        if load > LOAD {
            self.fps = best.max(LEAST_FPS.min(self.most));
        } else if best > self.fps * 1.1 {
            self.fps = best.min(self.fps * 1.25).min(self.most);
        }
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::avc::tests::head;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Mutex, MutexGuard,
    };

    /// Что делает подставной кодер с таким номером.
    #[derive(Clone, Copy, PartialEq)]
    pub enum Act {
        Refuse,
        Hang,
        /// Создаётся, но молчит.
        Mute,
        NoKeys,
        Good,
        /// Второй после пробы кадр не помещается в запись.
        Huge,
        /// Уровень выше запрошенного.
        Higher,
        /// Отказывает после стольких кадров, считая три пробных.
        BreaksAfter(usize),
        HangsAfter(usize),
    }

    static PLAN: Mutex<Vec<Act>> = Mutex::new(Vec::new());
    pub static OPENED: AtomicUsize = AtomicUsize::new(0);
    static ONE: Mutex<()> = Mutex::new(());

    /// Подставные кодеры общие на программу, поэтому такие тесты идут по одному.
    pub fn plan(acts: &[Act]) -> MutexGuard<'static, ()> {
        let one = ONE.lock().unwrap_or_else(|e| e.into_inner());
        *PLAN.lock().unwrap() = acts.to_vec();
        OPENED.store(0, Ordering::SeqCst);
        one
    }

    struct Fake {
        act: Act,
        count: usize,
        setup: Setup,
    }

    fn hang() -> ! {
        loop {
            std::thread::sleep(Duration::from_secs(3600));
        }
    }

    pub fn open(index: usize, setup: &Setup) -> Option<Result<Box<dyn Coder>, String>> {
        OPENED.fetch_add(1, Ordering::SeqCst);
        let act = *PLAN.lock().unwrap().get(index)?;
        match act {
            Act::Refuse => Some(Err("нет видеокарты".into())),
            Act::Hang => hang(),
            act => Some(Ok(Box::new(Fake {
                act,
                count: 0,
                setup: *setup,
            }))),
        }
    }

    impl Coder for Fake {
        fn encode(&mut self, nv12: &[u8], key: bool, _: u32) -> Result<Vec<u8>, String> {
            assert_eq!(
                nv12.len() as u32,
                self.setup.width * self.setup.height * 3 / 2
            );
            self.count += 1;
            match self.act {
                Act::Mute => hang(),
                Act::BreaksAfter(n) if self.count > n => return Err("сбой".into()),
                Act::HangsAfter(n) if self.count > n => hang(),
                _ => {}
            }
            let first = self.count == 1 || key && self.act != Act::NoKeys;
            let slice = [
                0,
                0,
                1,
                if first { 0x65 } else { 0x61 },
                1,
                2,
                3,
                self.count as u8,
            ];
            let level = match self.act {
                Act::Higher => 51,
                _ => self.setup.level,
            };
            let mut out = match first {
                true => head(self.setup.width, self.setup.height, level),
                false => Vec::new(),
            };
            out.extend(slice);
            if self.act == Act::Huge && self.count == 5 {
                out.extend(vec![7; wire::MAX_OUT]);
            }
            Ok(out)
        }
        fn hardware(&self) -> bool {
            true
        }
    }

    fn image() -> Image {
        Image {
            width: 63,
            height: 40,
            bgra: vec![9; 63 * 40 * 4],
        }
    }

    fn ready(v: &mut Video) -> Offer {
        let begin = Instant::now();
        loop {
            // Время кодера, который не отвечает, в тесте идёт быстрее.
            let now = begin + begin.elapsed() * 20;
            match v.offer(now, 1_000_000) {
                Offer::Wait => std::thread::sleep(Duration::from_millis(2)),
                other => return other,
            }
        }
    }

    #[test]
    fn coders_in_turn() {
        use Act::*;
        let _one = plan(&[Refuse, Hang, Mute, NoKeys, Good]);
        let mut v = Video::new(open, 63, 40).unwrap();
        assert_eq!(ready(&mut v), Offer::Ready);
        assert_eq!((v.index, OPENED.load(Ordering::SeqCst)), (4, 5));
        let keys = [0; 3].map(|_| v.encode(&image(), Instant::now(), 1).unwrap().key);
        assert_eq!(keys, [true, false, false]);
        // Отпущенный кодер создаётся тот же, начинает с ключевого.
        v.close();
        assert_eq!(ready(&mut v), Offer::Ready);
        assert!(v.index == 4 && v.encode(&image(), Instant::now(), 1).unwrap().key);
    }

    #[test]
    fn failures_at_work() {
        use Act::*;
        let _one = plan(&[BreaksAfter(4), HangsAfter(4)]);
        let mut v = Video::new(open, 63, 40).unwrap();
        for _ in 0..2 {
            assert_eq!(ready(&mut v), Offer::Ready);
            assert!(v.encode(&image(), Instant::now(), 1).unwrap().key);
            let begin = Instant::now();
            assert!(v.encode(&image(), begin, 1).is_none());
            assert!(begin.elapsed() < SILENT * 2);
            // Без кодера отказ сразу.
            assert!(v.encode(&image(), begin, 1).is_none());
        }
        assert_eq!(ready(&mut v), Offer::Over);
        assert!(v.over() && !v.wants(Instant::now(), &[whole()]));
        v.close();
        assert!(v.over());
    }

    /// Зависла сама Media Foundation: каждый следующий кодер повиснет там же.
    #[test]
    fn hanging_library_ends_with_jpeg() {
        let _one = plan(&[Act::Hang; 20]);
        let mut v = Video::new(open, 63, 40).unwrap();
        assert_eq!(ready(&mut v), Offer::Over);
        assert_eq!(OPENED.load(Ordering::SeqCst), HANGS);
    }

    /// Поток не создаётся или сразу кончается: без ожидания и без конца пробовать нельзя.
    #[test]
    fn dead_threads_end_with_jpeg() {
        static TRIED: AtomicUsize = AtomicUsize::new(0);
        fn dies(_: usize, _: &Setup) -> Option<Result<Box<dyn Coder>, String>> {
            match TRIED.fetch_add(1, Ordering::SeqCst) {
                n if n < 50 => std::panic::resume_unwind(Box::new(())),
                _ => None,
            }
        }
        let mut v = Video::new(dies, 63, 40).unwrap();
        assert_eq!(ready(&mut v), Offer::Over);
        assert_eq!(TRIED.load(Ordering::SeqCst), TRIES);
    }

    /// Кодер каждый раз отпускают, не дождавшись его.
    #[test]
    fn unfinished_starts_are_counted() {
        let _one = plan(&[Act::Hang]);
        let mut v = Video::new(open, 63, 40).unwrap();
        for _ in 0..TRIES {
            assert_eq!(v.offer(Instant::now(), 1), Offer::Wait);
            v.close();
        }
        assert_eq!(v.offer(Instant::now(), 1), Offer::Over);
    }

    /// Кодер исправен, но каждый раз не успевает понадобиться.
    #[test]
    fn unused_good_coder_is_not_a_failure() {
        let _one = plan(&[Act::Good]);
        let mut v = Video::new(open, 63, 40).unwrap();
        for _ in 0..TRIES + 2 {
            assert_eq!(v.offer(Instant::now(), 1), Offer::Wait);
            std::thread::sleep(Duration::from_millis(50));
            v.close();
        }
    }

    #[test]
    fn huge_frame_is_dropped() {
        let _one = plan(&[Act::Huge]);
        let mut v = Video::new(open, 63, 40).unwrap();
        assert_eq!(ready(&mut v), Offer::Ready);
        let mut next = || v.encode(&image(), Instant::now(), 1).map(|f| f.key);
        let four = [next(), next(), next(), next()];
        assert_eq!(four, [Some(true), None, Some(true), Some(false)]);
        assert_eq!(v.index, 0);
    }

    fn whole() -> Rect {
        Rect {
            x: 0,
            y: 0,
            width: 63,
            height: 40,
        }
    }

    #[test]
    fn keys_on_request() {
        let _one = plan(&[Act::Good]);
        let mut v = Video::new(open, 63, 40).unwrap();
        let now = Instant::now();
        assert_eq!(ready(&mut v), Offer::Ready);
        assert!(!v.take_asked(now));
        assert!(v.encode(&image(), now, 1).unwrap().key);
        v.ask_key();
        // Рано: до ключевого только плитки.
        assert!(!v.take_asked(now + KEY_EVERY / 2) && !v.wants(now, &[whole()]));
        let later = now + KEY_EVERY;
        assert!(v.take_asked(later) && v.wants(later, &[whole()]));
        assert!(v.encode(&image(), later, 1).unwrap().key);
        assert!(!v.take_asked(later + KEY_EVERY));
        // Кодера в эту минуту нет: просьба не теряется.
        v.ask_key();
        v.close();
        let later = later + KEY_EVERY;
        assert!(v.take_asked(later) && v.encode(&image(), later, 1).is_none());
        assert!(!v.take_asked(later) && v.take_asked(later + KEY_EVERY));
        assert_eq!(ready(&mut v), Offer::Ready);
        // Другая вкладка того же размера: тот же кодер, снова ключевой.
        assert!(v.reset(63, 40));
        assert_eq!(v.offer(now, 1), Offer::Ready);
        assert!(v.encode(&image(), now, 1).unwrap().key);
        assert!(v.reset(30, 40));
        assert_eq!(v.offer(now, 1), Offer::Wait);
        assert!(!v.reset(5000, 5000));
    }

    #[test]
    fn video_or_tiles() {
        let all = 1920 * 1080;
        assert!(large(all, all, false) && large(all / 12, all, false));
        assert!(!large(all / 13, all, false) && large(all / 13, all, true));
        assert!(!large(4 * 64 * 64, all, true));
    }

    #[test]
    fn few_areas() {
        let r = |i: i32| Rect {
            x: 128 * (i % 10),
            y: 64 * (i / 10),
            width: 64,
            height: 64,
        };
        let some: Vec<_> = (0..64).map(r).collect();
        assert_eq!(areas(some.clone()), some);
        let one = areas((3..68).map(r).collect());
        let want = Rect {
            x: 0,
            y: 0,
            width: 1216,
            height: 448,
        };
        assert_eq!(one, [want]);
        assert!(areas(Vec::new()).is_empty());
    }

    /// Частота, к которой придёт программа, где кадр стоит столько миллисекунд процессора.
    fn settle(p: &mut Pace, cost: f64) -> f64 {
        let (mut now, mut used) = (Instant::now(), Duration::ZERO);
        for _ in 0..1500 {
            p.frame(now, used);
            now += p.interval();
            used += Duration::from_secs_f64(cost / 1000.0);
        }
        p.fps
    }

    #[test]
    fn pace_follows_load() {
        assert_eq!(settle(&mut Pace::new(60.0), 2.0), 60.0);
        let half = settle(&mut Pace::new(60.0), 12.0);
        assert!((34.0..42.0).contains(&half), "{half}");
        assert_eq!(settle(&mut Pace::new(30.0), 100.0), LEAST_FPS);
        // Стало легче: частота возвращается.
        let mut p = Pace::new(30.0);
        settle(&mut p, 100.0);
        (p.from, p.last) = (None, None);
        assert_eq!(settle(&mut p, 3.0), 30.0);
        // Редкие кадры ни о чём не говорят.
        let mut p = Pace::new(60.0);
        let now = Instant::now();
        for i in 0..20 {
            p.frame(
                now + Duration::from_secs(1) * i,
                Duration::from_secs(i.into()),
            );
        }
        assert_eq!(p.fps, SOFT_FPS);
    }
}
