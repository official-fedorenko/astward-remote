//! Когда можно снимать следующий кадр. Устаревшие кадры не выбрасываются, а не создаются:
//! выброшенный уже занял бы канал.

use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

/// Частота плиток. У видео своя (`video.rs`).
pub const FPS: u32 = 20;
/// Меньше окна сервера в 256 КиБ: он возвращает его порциями.
const IN_FLIGHT: usize = 192 * 1024;
/// Без подтверждения столько времени: вкладка не рисует, снимать незачем.
const SILENT: Duration = Duration::from_secs(3);

struct Sent {
    number: u32,
    bytes: usize,
    at: Instant,
    video: bool,
}

#[derive(Default)]
pub struct Flow {
    waiting: VecDeque<Sent>,
    last: u32,
    round: Option<Duration>,
    /// Последний кадр был видео с этой частотой.
    video: Option<f64>,
    pub rate: Rate,
}

impl Flow {
    /// Номер следующего кадра. Нумерация одна на весь сеанс, в том числе при смене вкладки.
    /// `video`: частота, если это кадр видео.
    pub fn begin(&mut self, now: Instant, video: Option<f64>) -> u32 {
        self.last = self.last.wrapping_add(1);
        self.video = video;
        self.waiting.push_back(Sent {
            number: self.last,
            bytes: 0,
            at: now,
            video: video.is_some(),
        });
        self.last
    }

    pub fn add(&mut self, bytes: usize) {
        if let Some(s) = self.waiting.back_mut() {
            s.bytes += bytes;
            if s.video {
                self.rate.sent += bytes;
            }
        }
    }

    /// `false`: такого кадра ещё не было.
    pub fn ack(&mut self, number: u32, now: Instant) -> bool {
        if number > self.last {
            return false;
        }
        while let Some(s) = self.waiting.front().filter(|s| s.number <= number) {
            // Круг меряем по самому кадру, а не по тем, что подтверждены заодно.
            if s.number == number {
                let new = now.saturating_duration_since(s.at);
                self.round = Some(self.round.map_or(new, |old| (old * 7 + new) / 8));
                if s.video {
                    self.rate.round(new, now);
                }
            }
            self.waiting.pop_front();
        }
        true
    }

    pub fn forget(&mut self) {
        self.waiting.clear();
        self.round = None;
        self.rate.restart();
    }

    pub fn idle(&self) -> bool {
        self.waiting.is_empty()
    }

    pub fn open(&self) -> bool {
        let bytes: usize = self.waiting.iter().map(|s| s.bytes).sum();
        self.waiting.is_empty() || self.waiting.len() < self.limit() && bytes < IN_FLIGHT
    }

    /// Сколько уже молчит вкладка сверх допустимого.
    pub fn silent(&self, now: Instant) -> bool {
        let first = self.waiting.front();
        first.is_some_and(|s| now.saturating_duration_since(s.at) > SILENT)
    }

    fn limit(&self) -> usize {
        let round = self.round.unwrap_or_default().as_secs_f64();
        let fps = self.video.unwrap_or(FPS.into());
        // Видео браузер рисует и подтверждает раз за кадр своего экрана: до 16 мс разброса.
        let spare = 1 + usize::from(self.video.is_some());
        ((round * fps).ceil() as usize + spare).clamp(2, 6)
    }
}

/// Поток, рассчитанный на 1920×1080, бит в секунду.
const RATE: [f64; 3] = [1e6, 6e6, 16e6];
const WINDOW: Duration = Duration::from_millis(500);
/// Наименьший круг помнится от одного до двух таких сроков: сеть могла смениться.
const MEMORY: Duration = Duration::from_secs(10);

/// Битрейт видео по кругу подтверждений: круг растёт, когда поток не помещается в сеть и
/// копится по дороге.
pub struct Rate {
    now: f64,
    least: f64,
    most: f64,
    /// С этого битрейта сеть перестала справляться: возле него рост осторожный.
    limit: f64,
    /// Наименьший круг за прошлый срок и за этот; начало этого.
    base: [Duration; 2],
    base_at: Option<Instant>,
    /// Замер: начало, сумма кругов, их число, байт видео.
    window: Option<Instant>,
    sum: Duration,
    count: u32,
    sent: usize,
    /// После снижения ждём, пока уйдёт накопленное.
    settle: bool,
}

impl Default for Rate {
    fn default() -> Self {
        let mut r = Self {
            now: 0.0,
            least: 0.0,
            most: 0.0,
            limit: f64::MAX,
            base: [Duration::MAX; 2],
            base_at: None,
            window: None,
            sum: Duration::ZERO,
            count: 0,
            sent: 0,
            settle: false,
        };
        r.resize(1920, 1080);
        r
    }
}

impl Rate {
    pub fn now(&self) -> u32 {
        self.now as u32
    }

    /// Начинает заново для картинки другого размера. Мелкой нужно больше на точку.
    pub fn resize(&mut self, width: u32, height: u32) {
        let part = f64::from(width) * f64::from(height) / f64::from(1920 * 1080);
        [self.least, self.now, self.most] = RATE.map(|r| r * part.clamp(0.25, 2.0));
        self.restart();
    }

    /// Другая вкладка: прежний битрейт для неё ничего не значит, но это лучшее, что известно.
    fn restart(&mut self) {
        (self.base, self.base_at) = ([Duration::MAX; 2], None);
        self.begin(None);
        (self.settle, self.limit) = (false, f64::MAX);
    }

    fn begin(&mut self, at: Option<Instant>) {
        (self.window, self.sum, self.count, self.sent) = (at, Duration::ZERO, 0, 0);
    }

    fn round(&mut self, round: Duration, now: Instant) {
        let since = |t: Option<Instant>| t.map(|t| now.saturating_duration_since(t));
        if since(self.base_at).is_none_or(|t| t > MEMORY) {
            self.base = [self.base[1], Duration::MAX];
            self.base_at = Some(now);
        }
        self.base[1] = self.base[1].min(round);
        self.sum += round;
        self.count += 1;
        let Some(time) = since(self.window) else {
            self.begin(Some(now));
            return;
        };
        if time < WINDOW {
            return;
        }
        let base = self.base[0].min(self.base[1]);
        let queue = (self.sum / self.count).saturating_sub(base);
        let used = self.sent as f64 * 8.0 / time.as_secs_f64();
        if queue > Duration::from_millis(60) + base / 4 {
            if !self.settle {
                self.limit = self.now;
                self.now = (self.now * 0.7).max(self.least);
            }
            self.settle = !self.settle;
        } else {
            self.settle = false;
            // Непроверенный битрейт не растёт: кодеру могло хватать меньшего, а в забитой надолго
            // сети большой круг кажется обычным.
            if queue < Duration::from_millis(35) && used > self.now * 0.7 {
                let near = self.now * 1.15 > self.limit;
                let step = if near { 1.03 } else { 1.15 };
                self.now = (self.now * step).min(self.most);
                if self.now > self.limit * 1.1 {
                    self.limit = f64::MAX;
                }
            }
        }
        self.begin(Some(now));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    #[test]
    fn stops_without_ack() {
        let now = Instant::now();
        let mut f = Flow::default();
        assert!(f.open() && f.idle());
        assert_eq!((f.begin(now, None), f.open()), (1, true));
        assert_eq!((f.begin(now, None), f.open()), (2, false));
        assert!(!f.silent(now + 3000 * MS) && f.silent(now + 3001 * MS));
        assert!(!f.ack(3, now));
        assert!(f.ack(2, now + 30 * MS));
        assert!(f.open() && f.idle() && !f.silent(now + 9000 * MS));
        // Повтор и старый номер безвредны.
        assert!(f.ack(1, now) && f.ack(2, now));
    }

    #[test]
    fn long_round_allows_more() {
        let mut now = Instant::now();
        let mut f = Flow::default();
        for _ in 0..60 {
            let n = f.begin(now, None);
            now += 120 * MS;
            f.ack(n, now);
        }
        for left in [3, 2, 1, 0] {
            f.begin(now, None);
            assert_eq!(f.open(), left > 0);
        }
        f.forget();
        assert_eq!(f.limit(), 2);
    }

    #[test]
    fn bytes_in_flight() {
        let now = Instant::now();
        let mut f = Flow::default();
        f.begin(now, None);
        f.add(IN_FLIGHT - 1);
        assert!(f.open());
        f.add(1);
        assert!(!f.open());
        f.ack(1, now);
        assert!(f.open());
    }

    /// Сеть с такой пропускной способностью (бит/с) и кругом: к чему придёт битрейт и
    /// сколько в конце стоит очередь.
    fn network(
        f: &mut Flow,
        now: &mut Instant,
        speed: f64,
        trip: Duration,
        seconds: u32,
    ) -> (f64, Duration) {
        let fps = 30.0;
        let mut free = *now;
        let mut due = VecDeque::new();
        let mut worst = Duration::ZERO;
        for i in 0..seconds * 30 {
            *now += Duration::from_secs_f64(1.0 / fps);
            while due.front().is_some_and(|(_, at)| *at <= *now) {
                let (number, at) = due.pop_front().unwrap();
                f.ack(number, at);
            }
            if !f.open() {
                continue;
            }
            let number = f.begin(*now, Some(fps));
            let bytes = f64::from(f.rate.now()) / fps / 8.0;
            f.add(bytes as usize);
            free = free.max(*now) + Duration::from_secs_f64(bytes * 8.0 / speed);
            due.push_back((number, free + trip));
            if i > seconds * 20 {
                worst = worst.max(free - *now);
            }
        }
        (f64::from(f.rate.now()), worst)
    }

    #[test]
    fn rate_follows_network() {
        let mut now = Instant::now();
        let mut f = Flow::default();
        let (rate, _) = network(&mut f, &mut now, 100e6, 20 * MS, 20);
        assert_eq!(rate, RATE[2]);
        // Сеть стала хуже.
        let (rate, queue) = network(&mut f, &mut now, 3e6, 40 * MS, 40);
        assert!((1.5e6..4e6).contains(&rate), "{rate}");
        assert!(queue < 250 * MS, "{queue:?}");
        let (rate, _) = network(&mut f, &mut now, 0.5e6, 40 * MS, 40);
        assert_eq!(rate, RATE[0]);
        // Далёкая, но быстрая: сам по себе большой круг не мешает.
        let (rate, _) = network(&mut Flow::default(), &mut now, 50e6, 200 * MS, 40);
        assert!(rate > RATE[2] / 2.0, "{rate}");
    }

    #[test]
    fn rate_grows_only_when_used() {
        let mut now = Instant::now();
        let mut f = Flow::default();
        for _ in 0..300 {
            let n = f.begin(now, Some(30.0));
            f.add(500);
            now += 33 * MS;
            f.ack(n, now);
        }
        assert_eq!(f64::from(f.rate.now()), RATE[1]);
        f.rate.resize(640, 360);
        assert_eq!(f64::from(f.rate.now()), RATE[1] / 4.0);
    }
}
