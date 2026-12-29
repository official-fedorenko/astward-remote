//! Разбор `steps`. Ошибки называют номер шага и поле, но не повторяют ничего из присланного:
//! там бывают пароли, а ошибку сохраняют сервер и агент.

use crate::{geometry::View, keys, types::Button};
use homectl_module_sdk::{Fail, Value};

const MAX_BYTES: usize = 12 * 1024;
const MAX_STEPS: usize = 50;
const MAX_TEXT: usize = 2000;
const MAX_WINDOW: usize = 200;
/// Все ожидания вместе, мс.
const MAX_WAIT: u64 = 30_000;
/// Пауза между отправками ввода, мс: только в ней виден ввод хозяина.
pub const GAP: u64 = 50;
/// Знаков за одну отправку.
const PORTION: usize = 40;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Until {
    Change,
    Still,
}

impl Until {
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "change" => Some(Self::Change),
            "still" => Some(Self::Still),
            _ => None,
        }
    }
}

/// Точки уже на общем столе.
type Point = (i32, i32);

// Без `Debug`: он показал бы текст.
#[derive(PartialEq)]
pub enum Step {
    Move(Point),
    Click {
        at: Point,
        button: Button,
        count: u32,
        hold: Vec<u16>,
    },
    Drag {
        from: Point,
        to: Point,
        button: Button,
        ms: u64,
    },
    Scroll {
        at: Point,
        dx: i32,
        dy: i32,
    },
    Key {
        keys: Vec<u16>,
        count: u32,
    },
    Text {
        text: String,
        hide: bool,
    },
    Wait {
        ms: u64,
        until: Option<(Until, Option<View>)>,
    },
    /// В нижнем регистре.
    Expect(String),
}

/// `settle_ms` входит в общий предел ожиданий.
pub fn parse(text: &str, view: Option<&View>, settle_ms: u64) -> Result<Vec<Step>, Fail> {
    if text.len() > MAX_BYTES {
        return Err(Fail::bad_args("steps: больше 12 КиБ"));
    }
    let Ok(Value::Array(all)) = serde_json::from_str(text) else {
        return Err(Fail::bad_args("steps: нужен массив JSON"));
    };
    if !(1..=MAX_STEPS).contains(&all.len()) {
        return Err(Fail::bad_args("steps: от 1 до 50 шагов"));
    }
    let mut steps = Vec::new();
    for (number, value) in (1..).zip(all) {
        steps.push(Fields { number, value }.step(view)?);
    }
    let texts = steps.iter().map(|s| match s {
        Step::Text { text, .. } => text.chars().count(),
        _ => 0,
    });
    if texts.sum::<usize>() > MAX_TEXT {
        return Err(Fail::bad_args("steps: весь текст до 2000 знаков"));
    }
    let waits = steps.iter().map(|s| match s {
        Step::Wait { ms, .. } | Step::Drag { ms, .. } => *ms,
        Step::Key { count, .. } => u64::from(*count) * GAP,
        Step::Scroll { dx, dy, .. } => u64::from(dx.abs().max(dy.abs()).unsigned_abs()) * GAP,
        Step::Text { text, .. } => portions(text).len() as u64 * GAP,
        _ => 0,
    });
    if waits.sum::<u64>() + settle_ms > MAX_WAIT {
        return Err(Fail::bad_args(
            "steps: все ожидания, повторы и текст вместе до 30 с",
        ));
    }
    Ok(steps)
}

/// Делит текст на отправки. Переводы строк и табуляции всегда в конце: после них окно вправе
/// смениться.
pub fn portions(text: &str) -> Vec<&str> {
    let moves = |c| c == '\n' || c == '\t';
    let (mut all, mut from, mut len, mut last) = (Vec::new(), 0, 0, ' ');
    for (at, c) in text.char_indices() {
        if len == PORTION || (moves(last) && !moves(c)) {
            all.push(&text[from..at]);
            (from, len) = (at, 0);
        }
        (len, last) = (len + 1, c);
    }
    if len > 0 {
        all.push(&text[from..]);
    }
    all
}

struct Fields {
    number: usize,
    value: Value,
}

impl Fields {
    fn bad(&self, what: &str) -> Fail {
        Fail::bad_args(format!("шаг {}: {what}", self.number))
    }

    fn take(&mut self, name: &str) -> Option<Value> {
        self.value.as_object_mut()?.remove(name)
    }

    fn string(&mut self, name: &str) -> Result<Option<String>, Fail> {
        match self.take(name) {
            None => Ok(None),
            Some(Value::String(s)) => Ok(Some(s)),
            Some(_) => Err(self.bad(&format!("{name}: нужна строка"))),
        }
    }

    fn int(&mut self, name: &str, default: Option<i64>, min: i64, max: i64) -> Result<i64, Fail> {
        let n = match self.take(name) {
            None => default,
            Some(v) => v.as_i64().filter(|n| (min..=max).contains(n)),
        };
        n.ok_or_else(|| self.bad(&format!("{name}: нужно целое от {min} до {max}")))
    }

    fn point(&mut self, view: Option<&View>, x: &str, y: &str) -> Result<Point, Fail> {
        let view = view.ok_or_else(|| self.bad("для координат нужен view"))?;
        let a = self.int(x, None, 0, i64::from(view.width) - 1)?;
        let b = self.int(y, None, 0, i64::from(view.height) - 1)?;
        view.point(a as u32, b as u32)
            .ok_or_else(|| self.bad("точка вне картинки"))
    }

    fn button(&mut self) -> Result<Button, Fail> {
        match self.string("button")?.as_deref() {
            None | Some("left") => Ok(Button::Left),
            Some("right") => Ok(Button::Right),
            Some("middle") => Ok(Button::Middle),
            Some(_) => Err(self.bad("button: left, right или middle")),
        }
    }

    fn step(mut self, view: Option<&View>) -> Result<Step, Fail> {
        let kind = self.string("do")?;
        let step = match kind.as_deref() {
            Some("move") => Step::Move(self.point(view, "x", "y")?),
            Some("click") => Step::Click {
                at: self.point(view, "x", "y")?,
                button: self.button()?,
                count: self.int("count", Some(1), 1, 3)? as u32,
                hold: match self.string("hold")? {
                    None => Vec::new(),
                    Some(s) => keys::hold(&s).map_err(|why| self.bad(&format!("hold: {why}")))?,
                },
            },
            Some("drag") => Step::Drag {
                from: self.point(view, "x", "y")?,
                to: self.point(view, "to_x", "to_y")?,
                button: self.button()?,
                ms: self.int("ms", Some(300), 50, 5000)? as u64,
            },
            Some("scroll") => {
                let at = self.point(view, "x", "y")?;
                let dx = self.int("dx", Some(0), -50, 50)? as i32;
                let dy = self.int("dy", Some(0), -50, 50)? as i32;
                if (dx, dy) == (0, 0) {
                    return Err(self.bad("нужно dx или dy"));
                }
                Step::Scroll { at, dx, dy }
            }
            Some("key") => {
                let text = self.string("keys")?.ok_or_else(|| self.bad("нужно keys"))?;
                Step::Key {
                    keys: keys::chord(&text).map_err(|why| self.bad(&format!("keys: {why}")))?,
                    count: self.int("count", Some(1), 1, 50)? as u32,
                }
            }
            Some("text") => {
                let text = self.string("text")?.ok_or_else(|| self.bad("нужно text"))?;
                if text
                    .chars()
                    .any(|c| c.is_control() && c != '\n' && c != '\t')
                {
                    return Err(self.bad("text: управляющие знаки, кроме \\n и \\t, нельзя"));
                }
                let hide = match self.take("hide") {
                    None => false,
                    Some(Value::Bool(hide)) => hide,
                    Some(_) => return Err(self.bad("hide: true или false")),
                };
                Step::Text { text, hide }
            }
            Some("wait") => {
                let ms = self.int("ms", None, 0, 10_000)? as u64;
                let until = match self.string("until")? {
                    None => None,
                    Some(s) => {
                        Some(Until::parse(&s).ok_or_else(|| self.bad("until: change или still"))?)
                    }
                };
                let area = match (self.string("area")?, view) {
                    (None, _) => None,
                    (Some(_), None) => return Err(self.bad("для area нужен view")),
                    (Some(_), _) if until.is_none() => {
                        return Err(self.bad("area бывает только вместе с until"))
                    }
                    (Some(s), Some(view)) => Some(view.zoom(&s).map_err(|e| self.bad(&e.message))?),
                };
                Step::Wait {
                    ms,
                    until: until.map(|u| (u, area)),
                }
            }
            Some("expect") => {
                let text = self.string("window")?.unwrap_or_default();
                if !(1..=MAX_WINDOW).contains(&text.chars().count()) {
                    return Err(self.bad("window: от 1 до 200 знаков"));
                }
                Step::Expect(text.to_lowercase())
            }
            _ => return Err(self.bad("незнакомое действие в поле do")),
        };
        if self.value.as_object().is_none_or(|left| !left.is_empty()) {
            return Err(self.bad("лишнее поле"));
        }
        Ok(step)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use homectl_module_sdk::json;

    fn view() -> View {
        View::parse("1:2:-1000,-500,1000,500:0,0,1000,500:500,250").unwrap()
    }

    fn one(step: Value) -> Result<Step, Fail> {
        parse(&json!([step]).to_string(), Some(&view()), 0).map(|mut all| all.remove(0))
    }

    #[test]
    fn all_kinds() {
        let left = Button::Left;
        let at = (-999, -499);
        for (value, want) in [
            (json!({"do": "move", "x": 0, "y": 0}), Step::Move(at)),
            (
                json!({"do": "click", "x": 499, "y": 249, "button": "right", "count": 3, "hold": "ctrl+alt"}),
                Step::Click {
                    at: (-1, -1),
                    button: Button::Right,
                    count: 3,
                    hold: vec![0x11, 0x12],
                },
            ),
            (
                json!({"do": "drag", "x": 0, "y": 0, "to_x": 1, "to_y": 2}),
                Step::Drag {
                    from: at,
                    to: (-997, -495),
                    button: left,
                    ms: 300,
                },
            ),
            (
                json!({"do": "scroll", "x": 0, "y": 0, "dy": -50}),
                Step::Scroll { at, dx: 0, dy: -50 },
            ),
            (
                json!({"do": "key", "keys": "ctrl+a", "count": 50}),
                Step::Key {
                    keys: vec![0x11, 0x41],
                    count: 50,
                },
            ),
            (
                json!({"do": "text", "text": "а\n\t😀", "hide": true}),
                Step::Text {
                    text: "а\n\t😀".into(),
                    hide: true,
                },
            ),
            (
                json!({"do": "wait", "ms": 10000}),
                Step::Wait {
                    ms: 10_000,
                    until: None,
                },
            ),
            (
                json!({"do": "wait", "ms": 1, "until": "still", "area": "0,0,10,10"}),
                Step::Wait {
                    ms: 1,
                    until: Some((Until::Still, Some(view().zoom("0,0,10,10").unwrap()))),
                },
            ),
            (
                json!({"do": "expect", "window": "БлокНот"}),
                Step::Expect("блокнот".into()),
            ),
        ] {
            assert!(one(value.clone()).is_ok_and(|s| s == want), "{value}");
        }
    }

    #[test]
    fn refusals_name_the_step_but_not_the_content() {
        let secret = "МЕТКА-пароль";
        for bad in [
            json!(1),
            json!(secret),
            json!({}),
            json!({"do": secret}),
            json!({"do": 5}),
            json!({"do": "move", "x": 0}),
            json!({"do": "move", "x": 500, "y": 0}),
            json!({"do": "move", "x": 0, "y": 250}),
            json!({"do": "move", "x": -1, "y": 0}),
            json!({"do": "move", "x": 1.5, "y": 0}),
            json!({"do": "move", "x": secret, "y": 0}),
            json!({"do": "move", "x": 0, "y": 0, secret: 1}),
            json!({"do": "click", "x": 0, "y": 0, "button": secret}),
            json!({"do": "click", "x": 0, "y": 0, "count": 0}),
            json!({"do": "click", "x": 0, "y": 0, "count": 4}),
            json!({"do": "click", "x": 0, "y": 0, "hold": secret}),
            json!({"do": "drag", "x": 0, "y": 0, "to_x": 0, "to_y": 0, "ms": 49}),
            json!({"do": "drag", "x": 0, "y": 0, "to_x": 0, "to_y": 0, "ms": 5001}),
            json!({"do": "drag", "x": 0, "y": 0, "to_x": 500, "to_y": 0}),
            json!({"do": "scroll", "x": 0, "y": 0}),
            json!({"do": "scroll", "x": 0, "y": 0, "dx": 51}),
            json!({"do": "scroll", "x": 0, "y": 0, "dy": -51}),
            json!({"do": "key"}),
            json!({"do": "key", "keys": secret}),
            json!({"do": "key", "keys": "p"}),
            json!({"do": "key", "keys": "enter", "count": 51}),
            json!({"do": "text"}),
            json!({"do": "text", "text": 12345678}),
            json!({"do": "text", "text": format!("{secret}\r")}),
            json!({"do": "text", "text": format!("{secret}\u{1b}")}),
            json!({"do": "text", "text": secret, "hide": secret}),
            json!({"do": "text", "text": secret, "ms": 1}),
            json!({"do": "wait"}),
            json!({"do": "wait", "ms": 10001}),
            json!({"do": "wait", "ms": 1, "until": secret}),
            json!({"do": "wait", "ms": 1, "area": "0,0,1,1"}),
            json!({"do": "wait", "ms": 1, "until": "still", "area": secret}),
            json!({"do": "expect"}),
            json!({"do": "expect", "window": ""}),
            json!({"do": "expect", "window": secret.repeat(20)}),
        ] {
            let steps = json!([{"do": "wait", "ms": 0}, bad]).to_string();
            let Err(fail) = parse(&steps, Some(&view()), 0) else {
                panic!("принято: {bad}")
            };
            assert_eq!(fail.code, "bad_args");
            assert!(fail.message.starts_with("шаг 2: "), "{}", fail.message);
            for part in ["МЕТКА", "пароль", "12345678"] {
                assert!(!fail.message.contains(part), "{}", fail.message);
            }
        }
        for bad in [secret, "{}", "[]", r#"[{"do":"text","text":"МЕТКА"#] {
            let fail = parse(bad, None, 0).err().unwrap();
            assert!(!fail.message.contains("МЕТКА"), "{}", fail.message);
        }
    }

    #[test]
    fn limits_of_the_whole_list() {
        let check = |steps: Vec<Value>, settle| {
            parse(&Value::from(steps).to_string(), Some(&view()), settle).is_ok()
        };
        let wait = |ms: u64| json!({"do": "wait", "ms": ms});
        assert!(check(vec![wait(0); 50], 0) && !check(vec![wait(0); 51], 0));
        assert!(check(vec![wait(9000); 3], 3000) && !check(vec![wait(9000); 3], 3001));
        let text = |n: usize| json!({"do": "text", "text": "ж".repeat(n)});
        assert!(check(vec![text(1000), text(1000)], 0));
        assert!(!check(vec![text(1000), text(1001)], 0));
        // Ровно 12 КиБ и на байт больше.
        let pad = |len: usize| format!("{:<len$}", r#"[{"do":"wait","ms":0}]"#);
        assert!(parse(&pad(MAX_BYTES), None, 0).is_ok());
        assert!(parse(&pad(MAX_BYTES + 1), None, 0).is_err());
    }

    #[test]
    fn repeats_count_as_waiting() {
        let ok = |step: Value, n: usize, settle| {
            parse(
                &Value::from(vec![step; n]).to_string(),
                Some(&view()),
                settle,
            )
            .is_ok()
        };
        let keys = json!({"do": "key", "keys": "down", "count": 50});
        assert!(ok(keys.clone(), 12, 0) && !ok(keys, 12, 1));
        let scroll = json!({"do": "scroll", "x": 0, "y": 0, "dx": 3, "dy": -50});
        assert!(ok(scroll.clone(), 12, 0) && !ok(scroll, 12, 1));
        let lines = json!({"do": "text", "text": "a\n".repeat(600)});
        assert!(ok(lines.clone(), 1, 0) && !ok(lines, 1, 1));
    }

    #[test]
    fn text_portions() {
        assert_eq!(portions("ab\n\n\tc\nd"), ["ab\n\n\t", "c\n", "d"]);
        assert_eq!(portions("\n"), ["\n"]);
        assert!(portions("").is_empty());
        let long = "ж😀".repeat(50);
        let sizes: Vec<_> = portions(&long).iter().map(|p| p.chars().count()).collect();
        assert_eq!((portions(&long).concat(), sizes), (long, vec![40, 40, 20]));
    }

    #[test]
    fn view_is_needed_only_for_coordinates() {
        let parse = |v: Value| parse(&json!([v]).to_string(), None, 0).is_ok();
        assert!(parse(json!({"do": "key", "keys": "enter"})));
        assert!(parse(json!({"do": "wait", "ms": 5, "until": "change"})));
        assert!(!parse(json!({"do": "move", "x": 0, "y": 0})));
        assert!(!parse(
            json!({"do": "wait", "ms": 5, "until": "change", "area": "0,0,1,1"})
        ));
    }
}
