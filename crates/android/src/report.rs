//! Отчёт: пережило ли приложение ночь (docs/android.md, раздел 5).
//!
//! Событие это строка JSON в `report.jsonl`. Заполненный файл становится `report.old`.

use homectl_agent::{log, state::write_file};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

const FILE: &str = "report.jsonl";
const OLD: &str = "report.old";
/// Когда процесс последний раз был жив. Отдельно, чтобы не писать событие каждую минуту.
const ALIVE: &str = "alive";
/// Файлов два, вместе они не больше 1 МиБ.
const MAX_FILE: u64 = 512 * 1024;
const MAX_LINE: usize = 1024;
/// Событий в памяти; лишние выбрасываются с начала.
const MAX_EVENTS: usize = 20_000;
const DAY: u64 = 24 * 3600;
/// Обрыв сразу после провала: связь умерла, пока телефон спал, и новым обрывом не считается.
const AFTERMATH: u64 = 30;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Event {
    /// Секунды Unix.
    pub t: u64,
    #[serde(flatten)]
    pub what: What,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "e", rename_all = "snake_case")]
pub enum What {
    Start {
        /// Когда прежний процесс последний раз был жив; 0: неизвестно.
        #[serde(default)]
        last: u64,
        /// С тех пор телефон перезагружался.
        #[serde(default)]
        reboot: bool,
    },
    /// Остановил владелец.
    Stop,
    Online,
    Offline {
        #[serde(default)]
        why: String,
    },
    Battery {
        pct: u8,
        #[serde(default)]
        charging: bool,
        #[serde(default)]
        temp: Option<f64>,
    },
    /// Столько секунд система не давала процессу работать.
    Gap {
        s: u64,
    },
}

pub struct Report {
    dir: PathBuf,
    size: u64,
    /// Процесс убили посреди записи: следующая строка начнётся с новой.
    torn: bool,
    events: Vec<Event>,
}

/// Чужой или испорченный файл не должен ни занять память, ни помешать запуску.
fn load(path: &Path) -> io::Result<(Vec<Event>, u64, bool)> {
    let mut bytes = Vec::new();
    let size = match File::open(path) {
        Ok(f) => {
            f.take(MAX_FILE * 2).read_to_end(&mut bytes)?;
            fs::metadata(path)?.len()
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => 0,
        Err(e) => return Err(e),
    };
    let lines = bytes.split(|&b| b == b'\n');
    let events = lines
        .filter(|l| l.len() <= MAX_LINE)
        .filter_map(|l| serde_json::from_slice(l).ok())
        .collect();
    let torn = bytes.last().is_some_and(|&b| b != b'\n');
    Ok((events, size, torn))
}

impl Report {
    pub fn open(dir: &Path) -> Self {
        let read = |name: &str| {
            load(&dir.join(name)).unwrap_or_else(|e| {
                log!("{name}: {e}");
                (Vec::new(), 0, false)
            })
        };
        let (mut events, _, _) = read(OLD);
        let (new, size, torn) = read(FILE);
        events.extend(new);
        let mut report = Self {
            dir: dir.into(),
            size,
            torn,
            events,
        };
        report.trim();
        report
    }

    fn trim(&mut self) {
        if self.events.len() > MAX_EVENTS {
            let extra = self.events.len() - MAX_EVENTS * 3 / 4;
            self.events.drain(..extra);
        }
    }

    pub fn events(&self) -> &[Event] {
        &self.events
    }

    pub fn add(&mut self, t: u64, what: What) {
        let e = Event { t, what };
        if let Err(err) = self.append(&e) {
            log!("отчёт не записан: {err}");
        }
        self.events.push(e);
        self.trim();
    }

    fn append(&mut self, e: &Event) -> io::Result<()> {
        let mut line = Vec::new();
        if std::mem::take(&mut self.torn) {
            line.push(b'\n');
        }
        serde_json::to_writer(&mut line, e)?;
        line.push(b'\n');
        let path = self.dir.join(FILE);
        if self.size + line.len() as u64 > MAX_FILE {
            fs::rename(&path, self.dir.join(OLD))?;
            self.size = 0;
        }
        let mut open = OpenOptions::new();
        open.create(true).append(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut open, 0o600);
        open.open(path)?.write_all(&line)?;
        self.size += line.len() as u64;
        Ok(())
    }

    /// Запуск агента. `up`: сколько секунд работает телефон.
    pub fn start(&mut self, now: u64, up: u64) {
        let last = self.last_alive();
        let reboot = last > 0 && now.saturating_sub(last) > up;
        self.add(now, What::Start { last, reboot });
    }

    /// Повторная остановка ничего не добавляет.
    pub fn stop(&mut self, now: u64) {
        if self.is_started() {
            self.add(now, What::Stop);
        }
    }

    /// Запущен и владельцем не остановлен.
    pub fn is_started(&self) -> bool {
        let mut marks = self.events.iter().rev();
        let last = marks.find(|e| matches!(e.what, What::Start { .. } | What::Stop));
        last.is_some_and(|e| e.what != What::Stop)
    }

    pub fn alive(&self, now: u64) {
        if let Err(e) = write_file(&self.dir, ALIVE, now.to_string().as_bytes(), false) {
            log!("{ALIVE}: {e}");
        }
    }

    pub fn last_alive(&self) -> u64 {
        let text = homectl_agent::state::read_small(&self.dir.join(ALIVE)).unwrap_or_default();
        let saved = text.trim().parse().unwrap_or(0);
        self.events.last().map_or(0, |e| e.t).max(saved)
    }
}

#[derive(Debug, Default, PartialEq, Serialize)]
pub struct Summary {
    /// Начало отчёта: сутки назад или первое событие.
    pub from: u64,
    pub now: u64,
    pub online_pct: f64,
    pub breaks: u32,
    pub longest_break_s: u64,
    /// Запуски, перед которыми владелец приложение не останавливал.
    pub restarts: u32,
    pub gaps: u32,
    pub gaps_s: u64,
    pub longest_gap_s: u64,
    pub battery_from: Option<u8>,
    pub battery_to: Option<u8>,
}

/// Ход по событиям: когда связь была, а когда оборвалась.
#[derive(Default)]
struct Walk {
    from: u64,
    online_s: u64,
    breaks: u32,
    longest: u64,
    up: Option<u64>,
    broken: Option<u64>,
    /// `up` начался после провала, и жива ли связь, ещё неизвестно.
    unsure: bool,
}

impl Walk {
    fn span(&self, start: u64, end: u64) -> u64 {
        end.saturating_sub(start.max(self.from))
    }

    fn connect(&mut self, t: u64) {
        if self.up.is_none() {
            self.mend(t);
            self.up = Some(t);
        }
        self.unsure = false;
    }

    /// Обрыв закончился: связь вернулась или владелец остановил приложение.
    fn mend(&mut self, t: u64) {
        if let Some(at) = self.broken.take() {
            if t > self.from {
                self.breaks += 1;
                self.longest = self.longest.max(self.span(at, t));
            }
        }
    }

    fn disconnect(&mut self, t: u64) {
        let Some(start) = self.up.take() else {
            return;
        };
        let unsure = std::mem::take(&mut self.unsure);
        if unsure && t.saturating_sub(start) < AFTERMATH {
            return;
        }
        self.mend(start);
        self.online_s += self.span(start, t);
        self.broken = Some(t);
    }
}

/// Сводка за сутки. `alive`: последний миг, когда процесс точно был жив (у живого это `now`).
pub fn summary(events: &[Event], now: u64, alive: u64) -> Summary {
    // Часы могли переводить: события из будущего ничего не значат.
    let events = || events.iter().filter(|e| e.t <= now);
    let Some(first) = events().map(|e| e.t).min() else {
        return Summary {
            from: now,
            now,
            ..Summary::default()
        };
    };
    let from = first.max(now.saturating_sub(DAY));
    let mut s = Summary {
        from,
        now,
        ..Summary::default()
    };
    let mut w = Walk {
        from,
        ..Walk::default()
    };
    // До первого запуска приложение не падало.
    let mut is_running = false;
    for e in events() {
        let recent = e.t >= from;
        match &e.what {
            What::Start { last, .. } => {
                w.disconnect((*last).min(e.t));
                if is_running && recent {
                    s.restarts += 1;
                }
                is_running = true;
            }
            What::Stop => {
                let was_up = w.up.is_some();
                w.disconnect(e.t);
                // Живую связь закрыл владелец, это не обрыв.
                w.broken = w.broken.filter(|t| !(was_up && *t == e.t));
                w.mend(e.t);
                is_running = false;
            }
            What::Online => w.connect(e.t),
            What::Offline { .. } => w.disconnect(e.t),
            What::Gap { s: len } => {
                if w.up.is_some() {
                    w.disconnect(e.t.saturating_sub(*len));
                    w.up = Some(e.t);
                    w.unsure = true;
                }
                if recent {
                    s.gaps += 1;
                    s.gaps_s = s.gaps_s.saturating_add(*len);
                    s.longest_gap_s = s.longest_gap_s.max(*len);
                }
            }
            What::Battery { pct, .. } if recent => {
                s.battery_from.get_or_insert(*pct);
                s.battery_to = Some(*pct);
            }
            What::Battery { .. } => {}
        }
    }
    let is_up = w.up.is_some();
    w.unsure = false;
    w.disconnect(alive.min(now));
    // Связь есть и сейчас: это не обрыв.
    if is_up && alive >= now {
        w.broken = None;
    }
    w.mend(now);
    s.breaks = w.breaks;
    s.longest_break_s = w.longest;
    let total = now.saturating_sub(from);
    if total > 0 {
        let share = (w.online_s as f64 / total as f64).min(1.0);
        s.online_pct = (share * 1000.0).round() / 10.0;
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    const T: u64 = 1_800_000_000;
    const HOUR: u64 = 3600;

    struct Temp(PathBuf);
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn temp(name: &str) -> Temp {
        let dir =
            std::env::temp_dir().join(format!("homectl-report-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Temp(dir)
    }

    fn at(list: &[(u64, What)]) -> Vec<Event> {
        let event = |(t, what): &(u64, What)| Event {
            t: T + t,
            what: what.clone(),
        };
        list.iter().map(event).collect()
    }

    fn start(last: u64) -> What {
        let last = if last == 0 { 0 } else { T + last };
        What::Start {
            last,
            reboot: false,
        }
    }

    fn off() -> What {
        What::Offline { why: "x".into() }
    }

    fn battery(pct: u8) -> What {
        What::Battery {
            pct,
            charging: false,
            temp: None,
        }
    }

    #[test]
    fn empty_report() {
        let s = summary(&[], T, T);
        assert_eq!((s.from, s.now, s.online_pct, s.breaks), (T, T, 0.0, 0));
        assert_eq!(s.battery_from, None);
    }

    #[test]
    fn quiet_night() {
        let e = at(&[
            (0, start(0)),
            (0, battery(90)),
            (0, What::Online),
            (5 * HOUR, battery(80)),
        ]);
        let s = summary(&e, T + 10 * HOUR, T + 10 * HOUR);
        assert_eq!((s.online_pct, s.breaks, s.restarts), (100.0, 0, 0));
        assert_eq!((s.battery_from, s.battery_to), (Some(90), Some(80)));
        assert_eq!(s.from, T);
    }

    #[test]
    fn breaks_are_counted_and_measured() {
        let e = at(&[
            (0, start(0)),
            (0, What::Online),
            (HOUR, off()),
            (HOUR + 60, What::Online),
            (2 * HOUR, off()),
            (2 * HOUR + 600, What::Online),
            (9 * HOUR, off()),
        ]);
        // Последний обрыв ещё идёт.
        let s = summary(&e, T + 10 * HOUR, T + 10 * HOUR);
        assert_eq!((s.breaks, s.longest_break_s), (3, HOUR));
        assert_eq!(s.online_pct, 88.2);
    }

    #[test]
    fn owner_stop_is_not_a_failure() {
        let e = at(&[
            (0, start(0)),
            (0, What::Online),
            (HOUR, What::Stop),
            (2 * HOUR, start(HOUR)),
            (2 * HOUR, What::Online),
        ]);
        let s = summary(&e, T + 4 * HOUR, T + 4 * HOUR);
        assert_eq!((s.restarts, s.breaks, s.online_pct), (0, 0, 75.0));
    }

    #[test]
    fn killed_process_counts_as_offline_since_it_was_last_alive() {
        let e = at(&[
            (0, start(0)),
            (0, What::Online),
            (6 * HOUR, start(2 * HOUR)),
            (6 * HOUR, What::Online),
        ]);
        let s = summary(&e, T + 8 * HOUR, T + 8 * HOUR);
        assert_eq!((s.restarts, s.breaks), (1, 1));
        assert_eq!((s.longest_break_s, s.online_pct), (4 * HOUR, 50.0));
        // Процесса нет и сейчас.
        let s = summary(&e[..2], T + 8 * HOUR, T + 2 * HOUR);
        assert_eq!((s.breaks, s.longest_break_s), (1, 6 * HOUR));
        assert_eq!((s.online_pct, s.restarts), (25.0, 0));
    }

    #[test]
    fn gap_breaks_the_link_once() {
        let gap = What::Gap { s: HOUR };
        let mut e = at(&[(0, start(0)), (0, What::Online), (2 * HOUR, gap)]);
        let s = summary(&e, T + 4 * HOUR, T + 4 * HOUR);
        assert_eq!((s.gaps, s.gaps_s, s.longest_gap_s), (1, HOUR, HOUR));
        assert_eq!((s.breaks, s.longest_break_s, s.online_pct), (1, HOUR, 75.0));
        // Проверка после провала показала, что связь умерла.
        e.extend(at(&[(2 * HOUR + 10, off()), (2 * HOUR + 60, What::Online)]));
        let s = summary(&e, T + 4 * HOUR, T + 4 * HOUR);
        assert_eq!((s.breaks, s.longest_break_s), (1, HOUR + 60));
    }

    #[test]
    fn only_the_last_day_counts() {
        let e = at(&[
            (0, start(0)),
            (1, battery(50)),
            (HOUR, start(HOUR)),
            (2 * HOUR, What::Online),
            (20 * HOUR, off()),
            (30 * HOUR, What::Online),
            (31 * HOUR, battery(40)),
        ]);
        let now = T + 48 * HOUR;
        let s = summary(&e, now, now);
        assert_eq!((s.from, s.restarts), (now - DAY, 0));
        // Обрыв начался раньше суток, считается только его часть.
        assert_eq!((s.breaks, s.longest_break_s), (1, 6 * HOUR));
        assert_eq!((s.online_pct, s.battery_from), (75.0, Some(40)));
    }

    #[test]
    fn clock_jumps_do_not_break_the_summary() {
        let e = at(&[
            (0, start(0)),
            (100 * HOUR, What::Online),
            (HOUR, off()),
            (2 * HOUR, What::Online),
            (HOUR, off()),
            (3 * HOUR, What::Gap { s: u64::MAX }),
            (3 * HOUR, start(200 * HOUR)),
        ]);
        let s = summary(&e, T + 4 * HOUR, T + 4 * HOUR);
        assert!((0.0..=100.0).contains(&s.online_pct), "{s:?}");
    }

    #[test]
    fn survives_restart_and_garbage() {
        let dir = temp("garbage");
        let mut r = Report::open(&dir.0);
        r.start(T, 5);
        r.add(T + 1, What::Online);
        r.alive(T + 500);
        drop(r);
        let path = dir.0.join(FILE);
        let mut bytes = fs::read(&path).unwrap();
        bytes.extend(b"{\"t\":1,\"e\":\"unknown\"}\n\xff\xfe\n[]\n{\"t\":-1,\"e\":\"stop\"}\n");
        bytes.extend([b'x'; MAX_LINE + 1]);
        bytes.extend(b"\n{\"t\":18000");
        fs::write(&path, bytes).unwrap();
        let mut r = Report::open(&dir.0);
        assert_eq!(r.events().len(), 2);
        assert_eq!(r.last_alive(), T + 500);
        // Оборванная строка не портит следующую.
        r.start(T + 1000, 9999);
        let r = Report::open(&dir.0);
        let started = |last, reboot| What::Start { last, reboot };
        assert_eq!(r.events()[0].what, started(0, false));
        assert_eq!(r.events()[2].what, started(T + 500, false));
        assert_eq!(summary(r.events(), T + 1000, T + 1000).restarts, 1);
    }

    #[test]
    fn reboot_is_noticed() {
        let dir = temp("reboot");
        let mut r = Report::open(&dir.0);
        r.start(T, 5);
        r.start(T + 1000, 60);
        let reboot = |e: &Event| matches!(e.what, What::Start { reboot: true, .. });
        assert!(!reboot(&r.events()[0]) && reboot(&r.events()[1]));
    }

    #[test]
    fn second_stop_adds_nothing() {
        let dir = temp("stop");
        let mut r = Report::open(&dir.0);
        r.stop(T);
        assert!(r.events().is_empty());
        r.start(T, 5);
        r.stop(T);
        r.stop(T);
        assert_eq!(r.events().len(), 2);
    }

    #[test]
    fn old_events_are_pushed_out() {
        let dir = temp("size");
        let mut r = Report::open(&dir.0);
        let why = "я".repeat(200);
        for i in 0..4000 {
            r.add(T + i, What::Offline { why: why.clone() });
        }
        let size = |n: &str| fs::metadata(dir.0.join(n)).map_or(0, |m| m.len());
        assert!(size(OLD) > 0);
        assert!(size(OLD) <= MAX_FILE && size(FILE) <= MAX_FILE);
        let r = Report::open(&dir.0);
        let (first, last) = (&r.events()[0], r.events().last().unwrap());
        assert!(first.t > T && last.t == T + 3999);
    }
}
