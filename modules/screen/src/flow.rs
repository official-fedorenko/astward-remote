//! Когда можно снимать следующий кадр. Устаревшие кадры не выбрасываются, а не создаются:
//! выброшенный уже занял бы канал.

use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

pub const FPS: u32 = 20;
/// Меньше окна сервера в 256 КиБ: он возвращает его порциями.
const IN_FLIGHT: usize = 192 * 1024;
/// Без подтверждения столько времени: вкладка не рисует, снимать незачем.
const SILENT: Duration = Duration::from_secs(3);

struct Sent {
    number: u32,
    bytes: usize,
    at: Instant,
}

#[derive(Default)]
pub struct Flow {
    waiting: VecDeque<Sent>,
    last: u32,
    round: Option<Duration>,
}

impl Flow {
    /// Номер следующего кадра. Нумерация одна на весь сеанс, в том числе при смене вкладки.
    pub fn begin(&mut self, now: Instant) -> u32 {
        self.last = self.last.wrapping_add(1);
        self.waiting.push_back(Sent {
            number: self.last,
            bytes: 0,
            at: now,
        });
        self.last
    }

    pub fn add(&mut self, bytes: usize) {
        if let Some(s) = self.waiting.back_mut() {
            s.bytes += bytes;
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
            }
            self.waiting.pop_front();
        }
        true
    }

    pub fn forget(&mut self) {
        self.waiting.clear();
        self.round = None;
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
        ((round * f64::from(FPS)).ceil() as usize + 1).clamp(2, 6)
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
        assert_eq!((f.begin(now), f.open()), (1, true));
        assert_eq!((f.begin(now), f.open()), (2, false));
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
            let n = f.begin(now);
            now += 120 * MS;
            f.ack(n, now);
        }
        for left in [3, 2, 1, 0] {
            f.begin(now);
            assert_eq!(f.open(), left > 0);
        }
        f.forget();
        assert_eq!(f.limit(), 2);
    }

    #[test]
    fn bytes_in_flight() {
        let now = Instant::now();
        let mut f = Flow::default();
        f.begin(now);
        f.add(IN_FLIGHT - 1);
        assert!(f.open());
        f.add(1);
        assert!(!f.open());
        f.ack(1, now);
        assert!(f.open());
    }
}
