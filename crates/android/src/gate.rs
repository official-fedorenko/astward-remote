//! Просьбы к Java: она выполняет то, что из Rust не сделать (docs/android.md, раздел 3).
//!
//! Java сама приходит за работой (`take`) и возвращает ответ (`put`). Поэтому вызывать её
//! методы через JNI не нужно, а весь обмен проверяется обычными тестами.

use homectl_module_sdk::{json, Fail, Value};
use serde::Deserialize;
use std::{
    collections::{HashMap, VecDeque},
    sync::{Condvar, Mutex, MutexGuard},
    time::{Duration, Instant},
};

#[derive(Default)]
pub struct Gate {
    state: Mutex<State>,
    changed: Condvar,
}

#[derive(Default)]
struct State {
    queue: VecDeque<(u64, String)>,
    /// Ждущие ответа; `None`, пока его нет.
    calls: HashMap<u64, Option<Result<Reply, Fail>>>,
    last: u64,
}

#[derive(Debug, Default, PartialEq)]
pub struct Reply {
    pub value: Value,
    /// Картинка.
    pub blob: Vec<u8>,
}

#[derive(Deserialize)]
struct Answer {
    #[serde(default)]
    ok: Value,
    fail: Option<Refusal>,
}

#[derive(Deserialize)]
struct Refusal {
    code: String,
    #[serde(default)]
    message: String,
}

impl Gate {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn wait<'a>(&self, s: MutexGuard<'a, State>, until: Instant) -> Option<MutexGuard<'a, State>> {
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return None;
        }
        let r = self.changed.wait_timeout(s, left);
        Some(r.unwrap_or_else(|e| e.into_inner()).0)
    }

    /// Просит и ждёт ответа не дольше `limit`.
    pub fn call(&self, what: &str, args: &Value, limit: Duration) -> Result<Reply, Fail> {
        let until = Instant::now() + limit;
        let mut s = self.lock();
        s.last += 1;
        let id = s.last;
        let text = json!({"id": id, "do": what, "args": args}).to_string();
        s.queue.push_back((id, text));
        s.calls.insert(id, None);
        self.changed.notify_all();
        loop {
            if let Some(Some(_)) = s.calls.get(&id) {
                return s.calls.remove(&id).flatten().unwrap_or_else(|| Err(late()));
            }
            s = match self.wait(s, until) {
                Some(s) => s,
                None => {
                    let mut s = self.lock();
                    // Ответ мог прийти в последний миг.
                    let answer = s.calls.remove(&id).flatten();
                    s.queue.retain(|(i, _)| *i != id);
                    return answer.unwrap_or_else(|| Err(late()));
                }
            };
        }
    }

    /// Следующая просьба для Java: `{"id","do","args"}`.
    pub fn take(&self, limit: Duration) -> Option<String> {
        let until = Instant::now() + limit;
        let mut s = self.lock();
        loop {
            if let Some((_, text)) = s.queue.pop_front() {
                return Some(text);
            }
            s = self.wait(s, until)?;
        }
    }

    /// Ответ Java: `{"ok":…}` или `{"fail":{"code","message"}}`.
    pub fn put(&self, id: u64, json: &[u8], blob: Vec<u8>) {
        let result = match serde_json::from_slice(json) {
            Ok(Answer { fail: Some(f), .. }) => Err(Fail::new(&f.code, f.message)),
            Ok(Answer { ok, .. }) => Ok(Reply { value: ok, blob }),
            Err(_) => Err(Fail::internal("Телефон ответил неразборчиво")),
        };
        let mut s = self.lock();
        // Опоздавший ответ уже никому не нужен.
        if let Some(call) = s.calls.get_mut(&id) {
            *call = Some(result);
            self.changed.notify_all();
        }
    }
}

fn late() -> Fail {
    let text = "Телефон не ответил вовремя: возможно, система усыпила приложение";
    Fail::new("timeout", text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    const LONG: Duration = Duration::from_secs(10);

    #[test]
    fn answers_find_their_questions() {
        let gate = Arc::new(Gate::default());
        let java = gate.clone();
        let worker = std::thread::spawn(move || {
            let mut asked: Vec<Value> = (0..3)
                .map(|_| serde_json::from_str(&java.take(LONG).unwrap()).unwrap())
                .collect();
            // В другом порядке, чем спросили.
            asked.reverse();
            for a in asked {
                let id = a["id"].as_u64().unwrap();
                let n = a["args"]["n"].as_u64().unwrap();
                let reply = match n {
                    0 => json!({"fail": {"code": "no_privilege", "message": "нет"}}),
                    1 => json!("мусор"),
                    _ => json!({"ok": {"n": n}}),
                };
                java.put(id, reply.to_string().as_bytes(), vec![7; n as usize]);
            }
        });
        let asking: Vec<_> = (0..3)
            .map(|n| {
                let g = gate.clone();
                std::thread::spawn(move || g.call("x", &json!({ "n": n }), LONG))
            })
            .collect();
        let all: Vec<_> = asking.into_iter().map(|t| t.join().unwrap()).collect();
        worker.join().unwrap();
        assert_eq!(all[0].as_ref().unwrap_err().code, "no_privilege");
        assert_eq!(all[1].as_ref().unwrap_err().code, "internal");
        let last = all[2].as_ref().unwrap();
        assert_eq!((&last.value["n"], last.blob.len()), (&json!(2), 2));
        assert!(gate.lock().calls.is_empty());
    }

    #[test]
    fn nobody_answers() {
        let gate = Gate::default();
        let short = Duration::from_millis(10);
        let e = gate.call("x", &Value::Null, short).unwrap_err();
        assert_eq!(e.code, "timeout");
        // Просроченная просьба не выполняется потом.
        assert!(gate.take(short).is_none());
        gate.put(1, b"{}", Vec::new());
        assert!(gate.lock().calls.is_empty());
    }
}
