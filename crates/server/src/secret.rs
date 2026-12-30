//! Скрытые аргументы: на диск попадает только скрытый вид, настоящие живут в памяти, пока задача
//! не ушла машине или не закончилась. Правила: docs/screen.md, раздел 6.

use crate::{
    api::ApiError,
    assistants, modules,
    util::{lock, random, sha256},
};
use axum::http::StatusCode;
use homectl_manifest::Action;
use rusqlite::Connection;
use serde_json::{Map, Value};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    io,
    sync::Mutex,
};

const HIDDEN: &str = "•••";
/// Много коротких чисел в скрытом виде длиннее настоящего.
const MAX_VIEW: usize = 60 * 1024;

pub fn refused(why: &str) -> ApiError {
    ApiError::new(
        StatusCode::CONFLICT,
        "secret_args",
        format!("скрытые аргументы не хранятся на диске: {why}"),
    )
}

/// Настоящие аргументы одной задачи.
#[derive(Clone)]
pub struct Held {
    pub args: Value,
    /// Имена скрытых.
    pub names: Vec<String>,
}

pub struct Secrets {
    key: [u8; 32],
    held: Mutex<HashMap<i64, Held>>,
}

impl Secrets {
    pub fn new() -> io::Result<Self> {
        Ok(Self {
            key: random()?,
            held: Mutex::default(),
        })
    }

    /// Отпечаток запроса со скрытым: без ключа по нему подобрали бы пароль. После перезапуска
    /// ключ другой, и повтор не совпадёт.
    pub fn mark(&self, request: &str) -> Vec<u8> {
        sha256(&[&self.key, request.as_bytes()].concat())
    }

    /// Вызывать в потоке базы сразу после записи задач, пока их не увидел никто другой.
    pub fn put(&self, tasks: Vec<(i64, Held)>) {
        lock(&self.held).extend(tasks);
    }

    pub fn get(&self, task: i64) -> Option<Held> {
        lock(&self.held).get(&task).cloned()
    }

    pub fn count(&self) -> usize {
        lock(&self.held).len()
    }

    pub fn forget(&self, task: i64) {
        lock(&self.held).remove(&task);
    }
}

/// Что скрывать у одного действия.
#[derive(Default)]
pub struct Rule {
    /// Скрытые аргументы и видимые поля внутри них.
    secret: BTreeMap<String, BTreeSet<String>>,
    /// Остальные объявленные. Необъявленный скрывается тоже: опечатка в имени не должна
    /// раскрыть пароль.
    open: BTreeSet<String>,
    /// Действие никому не известно: скрыть всё.
    all: bool,
}

impl Rule {
    /// По нескольким описаниям одного действия: в сомнении скрываем.
    fn of(actions: &[Action]) -> Self {
        let mut rule = Self::default();
        for (i, action) in actions.iter().enumerate() {
            let mut open = BTreeSet::new();
            for arg in &action.args {
                if !arg.secret {
                    open.insert(arg.name.clone());
                    continue;
                }
                let show: BTreeSet<String> = arg.show.iter().cloned().collect();
                rule.secret
                    .entry(arg.name.clone())
                    .and_modify(|old| old.retain(|f| show.contains(f)))
                    .or_insert(show);
            }
            if i == 0 {
                rule.open = open;
            } else {
                rule.open.retain(|name| open.contains(name));
            }
        }
        rule.open.retain(|name| !rule.secret.contains_key(name));
        rule
    }

    /// Скрытый вид и имена скрытых аргументов. `None`: скрывать нечего.
    pub fn hide(&self, args: &Value) -> Option<(Value, Vec<String>)> {
        let args = args
            .as_object()
            .filter(|_| self.all || !self.secret.is_empty())?;
        let mut names = Vec::new();
        let mut view = Map::new();
        for (name, value) in args {
            let value = if self.open.contains(name) {
                value.clone()
            } else {
                names.push(name.clone());
                let show = self.secret.get(name).filter(|show| !show.is_empty());
                show.and_then(|show| inside(value, show))
                    .unwrap_or_else(|| HIDDEN.into())
            };
            view.insert(name.clone(), value);
        }
        (!names.is_empty()).then_some((Value::Object(view), names))
    }
}

fn inside(value: &Value, show: &BTreeSet<String>) -> Option<Value> {
    let mut value: Value = serde_json::from_str(value.as_str()?).ok()?;
    cover(&mut value, show);
    let text = value.to_string();
    (text.len() <= MAX_VIEW).then(|| text.into())
}

fn cover(value: &mut Value, show: &BTreeSet<String>) {
    match value {
        Value::Array(list) => list.iter_mut().for_each(|v| cover(v, show)),
        Value::Object(map) => {
            for (name, v) in map {
                // Видимо только простое значение: внутри вложенного действуют свои имена.
                let seen = show.contains(name) && !(name == "keys" && typed(v));
                if !seen || v.is_array() || v.is_object() {
                    cover(v, show);
                }
            }
        }
        Value::String(_) | Value::Number(_) => *value = HIDDEN.into(),
        Value::Bool(_) | Value::Null => {}
    }
}

/// Печатает ли сочетание клавиш знак: так пароль набрали бы по буквам. Непонятное считается
/// печатным, иначе текст оказался бы виден в самом названии клавиши.
fn typed(keys: &Value) -> bool {
    const NAMED: [&str; 18] = [
        "shift",
        "enter",
        "esc",
        "tab",
        "backspace",
        "delete",
        "insert",
        "home",
        "end",
        "pageup",
        "pagedown",
        "up",
        "down",
        "left",
        "right",
        "menu",
        "printscreen",
        "capslock",
    ];
    let Some(keys) = keys.as_str() else {
        return true;
    };
    let (mut held, mut signs) = (false, 0);
    for key in keys.to_lowercase().split('+').map(str::trim) {
        let number = key.strip_prefix('f').and_then(|n| n.parse().ok());
        if ["ctrl", "alt", "win"].contains(&key) {
            held = true;
        } else if key == "space" || key.chars().count() == 1 {
            signs += 1;
        } else if !NAMED.contains(&key) && !number.is_some_and(|n: u8| (1..=24).contains(&n)) {
            return true;
        }
    }
    signs > usize::from(held)
}

/// Модуль `screen` сервер знает и без манифеста.
const SCREEN: &str = r#"[
    {"name":"info"},{"name":"look"},{"name":"wait"},{"name":"view"},{"name":"control"},
    {"name":"act","args":[
        {"name":"steps","type":"string","secret":true,
         "show":["do","x","y","to_x","to_y","dx","dy","button","hold","count","keys","ms","until",
                 "area","window","hide"]},
        {"name":"view","type":"string"},{"name":"look","type":"bool"},
        {"name":"settle_ms","type":"int"}]}]"#;

/// Код подключения скрыт, что бы ни говорил манифест машины.
const ASSISTANT: &str = r#"[
    {"name":"connect","args":[
        {"name":"url","type":"string"},{"name":"code","type":"string","secret":true}]}]"#;

fn built_in(module: &str, action: &str) -> Option<Action> {
    let text = match module {
        "screen" => SCREEN,
        assistants::MODULE => ASSISTANT,
        _ => return None,
    };
    let all: Vec<Action> = serde_json::from_str(text).ok()?;
    all.into_iter().find(|a| a.name == action)
}

/// Правило по манифесту машины. Нет его или он без подписи: решают и остальные известные
/// манифесты модуля вместе со вшитым правилом, иначе машина могла бы отменить скрытие.
/// Незнакомое действие модуля, у которого бывает скрытое, скрывается целиком: опечатка
/// в имени не должна раскрыть пароль.
pub fn rule(
    c: &Connection,
    machine: Option<i64>,
    module: &str,
    action: &str,
) -> rusqlite::Result<Rule> {
    let own = match machine {
        Some(machine) => modules::described(c, machine, module, action)?,
        None => None,
    };
    let mut known = Vec::new();
    match own {
        Some((action, true)) if module != assistants::MODULE => return Ok(Rule::of(&[action])),
        Some((action, true)) => known.push(action),
        Some((action, false)) => known.push(action),
        None => {}
    }
    let screen = module == "screen";
    let (others, secret) = modules::described_anywhere(c, module, action, !screen)?;
    known.extend(others);
    known.extend(built_in(module, action));
    let mut rule = Rule::of(&known);
    rule.all = known.is_empty() && (secret || screen);
    Ok(rule)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn act() -> Rule {
        Rule::of(&[built_in("screen", "act").unwrap()])
    }

    fn steps(rule: &Rule, text: &str) -> String {
        let (view, names) = rule.hide(&json!({ "steps": text })).unwrap();
        assert_eq!(names, ["steps"]);
        view["steps"].as_str().unwrap().to_owned()
    }

    #[test]
    fn only_listed_fields_are_seen() {
        let r = act();
        let seen = steps(
            &r,
            r#"[{"do":"text","text":"pw","hide":true},{"do":"key","keys":"enter","count":2},
                {"do":"text","tekst":"pw"},{"do":{"x":1,"deep":["pw",7]}},"pw",7,null]"#,
        );
        assert_eq!(
            serde_json::from_str::<Value>(&seen).unwrap(),
            json!([{"do": "text", "text": HIDDEN, "hide": true},
                   {"do": "key", "keys": "enter", "count": 2},
                   {"do": "text", "tekst": HIDDEN},
                   {"do": {"x": 1, "deep": [HIDDEN, HIDDEN]}}, HIDDEN, HIDDEN, null])
        );
        for whole in [
            "pw",
            "[{\"do\":\"text\",\"text\":\"pw\"",
            "123",
            &"[".repeat(200),
        ] {
            assert!(!steps(&r, whole).contains(['p', '1', '[']), "{whole}");
        }
        let many = format!("[{}1]", "1,".repeat(6000));
        assert_eq!(steps(&r, &many), HIDDEN, "вид длиннее предела");
        // Не строка, и имя с опечаткой.
        let odd = json!({"steps": ["pw"], "Steps": "pw", "view": "v", "look": false});
        let (view, names) = r.hide(&odd).unwrap();
        assert_eq!(names, ["Steps", "steps"]);
        assert_eq!(
            view,
            json!({"steps": HIDDEN, "Steps": HIDDEN, "view": "v", "look": false})
        );
        assert!(r.hide(&json!({"view": "v"})).is_none());
    }

    #[test]
    fn typed_keys_are_hidden() {
        let r = act();
        let seen = |keys: Value| {
            let text = steps(&r, &json!([{"do": "key", "keys": keys}]).to_string());
            !text.contains(HIDDEN)
        };
        for keys in [
            "enter",
            "shift+tab",
            "F5",
            "f24",
            "ctrl+shift+s",
            "Alt + F4",
            "win+7",
            "ctrl+space",
            "win",
        ] {
            assert!(seen(keys.into()), "{keys}");
        }
        for keys in [
            "s",
            "S",
            "7",
            "ж",
            "shift+e",
            " e ",
            "space",
            "shift+space",
            "+",
            "shift++",
            "",
            "a+b",
            "pass",
            "ctrl+pass",
            "ctrl+p+a",
            "f25",
            "f1234",
        ] {
            assert!(!seen(keys.into()), "{keys}");
        }
        assert!(!seen(7.into()) && !seen(json!(["s"])));
    }

    #[test]
    fn doubt_hides() {
        let of = |args: Value| -> Action {
            serde_json::from_value(json!({"name": "a", "args": args})).unwrap()
        };
        let old = of(json!([{"name": "p", "type": "string"}, {"name": "q", "type": "string"}]));
        let arg = json!({"name": "p", "type": "string", "secret": true, "show": ["a", "b"]});
        let mid = of(json!([arg, {"name": "q", "type": "string"}]));
        let new = of(json!([{"name": "p", "type": "string", "secret": true, "show": ["b"]}]));
        let args = json!({"p": "{\"a\":1,\"b\":2}", "q": "z"});
        assert!(Rule::of(std::slice::from_ref(&old)).hide(&args).is_none());
        let two = Rule::of(&[old.clone(), mid.clone()]).hide(&args).unwrap();
        assert_eq!(two.0, args);
        let three = Rule::of(&[old, mid, new]).hide(&args).unwrap();
        assert_eq!(three.1, ["p", "q"]);
        assert_eq!(
            three.0,
            json!({"p": "{\"a\":\"•••\",\"b\":2}", "q": HIDDEN})
        );
    }

    #[test]
    fn mark_needs_the_key() {
        let (a, b) = (Secrets::new().unwrap(), Secrets::new().unwrap());
        assert_eq!(a.mark("x"), a.mark("x"));
        assert_ne!(a.mark("x"), b.mark("x"));
        assert_ne!(a.mark("x"), sha256(b"x"));
    }
}
