//! Создание задачи и ожидание итога.

use crate::{
    http::{Client, Lost, Reply, Request, Retry},
    note,
    show::{clean, field},
    Failure, Output, Res, EXIT_DENIED, EXIT_FAILED, EXIT_UNFINISHED,
};
use serde_json::{json, Value};
use std::{thread::sleep, time::Duration};

#[derive(Debug, Default)]
pub struct TaskOptions {
    pub timeout_ms: Option<u64>,
    pub system: bool,
    pub no_wait: bool,
    /// Вывод команды идёт в терминал без очистки.
    pub raw: bool,
}

/// Модуль, действие и его аргументы.
pub type What<'a> = (&'a str, &'a str, Value);

/// Имя без учёта регистра, иначе номер.
fn find_machine(list: &Value, wanted: &str) -> Res<i64> {
    let all = list["machines"].as_array().map_or(&[][..], Vec::as_slice);
    let same = |m: &&Value| {
        let name = m["name"].as_str().unwrap_or_default();
        name.to_lowercase() == wanted.to_lowercase()
    };
    let named: Vec<&Value> = all.iter().filter(same).collect();
    let id: Option<i64> = wanted.parse().ok();
    let found = match named[..] {
        [one] => Some(one),
        [] => all.iter().find(|m| id.is_some() && m["id"].as_i64() == id),
        _ => {
            let ids: Vec<String> = named.iter().map(|m| m["id"].to_string()).collect();
            let ids = ids.join(", ");
            let text = format!("машин «{wanted}» несколько, укажите номер: {ids}");
            return Err(Failure::new("bad_machine", text));
        }
    };
    found
        .and_then(|m| m["id"].as_i64())
        .ok_or_else(|| Failure::new("bad_machine", format!("машины «{wanted}» нет")))
}

pub fn start(
    api: &mut Client,
    machine: &str,
    (module, action, args): What,
    input: Option<Value>,
    options: &TaskOptions,
) -> Res<u64> {
    let machine = find_machine(&api.get("/machines")?, machine)?;
    let mut body = json!({"machine": machine, "module": module, "action": action, "args": args,
                          "run_as": if options.system { "system" } else { "user" }});
    if let Some(ms) = options.timeout_ms {
        body["timeout_ms"] = ms.into();
    }
    if let Some(input) = input {
        body["input"] = input;
    }
    // По этому номеру сервер узнаёт повтор и не создаёт вторую задачу.
    let mut unique = [0u8; 16];
    getrandom::fill(&mut unique)
        .map_err(|e| Failure::new("random", format!("нет случайных чисел: {e}")))?;
    let unique: String = unique.iter().map(|b| format!("{b:02x}")).collect();
    body["request_id"] = unique.into();
    let reply = create(api, body.to_string().as_bytes())?;
    if !reply.ok() {
        return Err(reply.failure());
    }
    reply.json()["id"]
        .as_u64()
        .ok_or_else(|| Failure::new("bad_reply", "сервер не назвал номер задачи"))
}

fn create(api: &mut Client, body: &[u8]) -> Res<Reply> {
    let mut retry = Retry::new();
    // Дошла ли до сервера хоть одна из попыток.
    let mut maybe_created = false;
    loop {
        let reason = match api.send(&Request {
            kind: Some("application/json"),
            body,
            ..Request::new("POST", "/tasks")
        }) {
            Ok(r) if r.temporary() => {
                maybe_created = true;
                r.failure()
            }
            Ok(r) => return Ok(r),
            Err(e) => {
                maybe_created |= matches!(e, Lost::Unknown(_));
                e.into()
            }
        };
        retry.pause(reason).map_err(|mut e| {
            if maybe_created {
                e.message += ". Создана ли задача, неизвестно: проверьте в панели";
            }
            e
        })?;
    }
}

pub fn started(id: u64) -> Output {
    Output::new(json!({ "id": id }), format!("{id}\n"))
}

pub fn is_final(state: &str) -> bool {
    matches!(
        state,
        "ok" | "error" | "cancelled" | "timeout" | "lost" | "expired" | "denied"
    )
}

/// Ждёт конечного состояния, сколько потребуется: сроки задачи и подтверждения держит сервер.
pub fn wait(api: &mut Client, id: u64) -> Res<Value> {
    let path = format!("/tasks/{id}");
    let mut pause = Duration::from_millis(50);
    let mut asked = false;
    loop {
        let t = api.get_patiently(&path).map_err(|mut e| {
            if e.code == "network" {
                e.message += &format!(". Задача осталась на сервере: homectl task --wait {id}");
            }
            e
        })?;
        let state = field(&t, "state");
        if is_final(&state) {
            return Ok(t);
        }
        match state.as_str() {
            "pending_approval" if !asked => {
                asked = true;
                note(&format!("Задача {id} ждёт подтверждения в панели..."));
            }
            "awaiting_input" => {
                let text = format!("задача {id} ждёт файл: homectl put --resume {id} ФАЙЛ");
                return Err(Failure::new("awaiting_input", text));
            }
            "pending_approval" | "queued" | "sent" | "running" => {}
            _ => {
                let text = format!("незнакомое состояние задачи: {state}");
                return Err(Failure::new("bad_reply", text));
            }
        }
        // Ответ содержит весь накопленный вывод: большой незачем спрашивать часто.
        let output = |n: &str| t[n].as_str().map_or(0, str::len);
        let slowest = if output("stdout") + output("stderr") > 64 * 1024 {
            Duration::from_secs(5)
        } else {
            Duration::from_secs(1)
        };
        sleep(pause.min(slowest));
        pause = (pause * 3 / 2).min(slowest);
    }
}

/// Объясняет итог задачи, если он не `ok`.
pub fn check(t: &Value) -> Res<()> {
    let state = field(t, "state");
    let code = t["error"]["code"].as_str().map(clean);
    let (exit, text) = match state.as_str() {
        "ok" => return Ok(()),
        "denied" => (EXIT_DENIED, "владелец отклонил"),
        "expired" => match code.as_deref() {
            Some("not_approved") => (EXIT_DENIED, "подтверждения никто не дал"),
            Some("offline") => (EXIT_UNFINISHED, "машина не в сети"),
            _ => (EXIT_UNFINISHED, "срок вышел"),
        },
        "timeout" => (EXIT_UNFINISHED, "время вышло"),
        "cancelled" => (EXIT_UNFINISHED, "отменена"),
        "lost" => (
            EXIT_UNFINISHED,
            "связь с машиной оборвалась, чем кончилось, неизвестно",
        ),
        "error" => (EXIT_UNFINISHED, "ошибка"),
        _ => (EXIT_FAILED, "ещё не закончена"),
    };
    let code = code.unwrap_or(state);
    let mut message = format!("задача {}: {text}", field(t, "id"));
    if let Some(reason) = t["error"]["message"].as_str() {
        message += &format!(": {} ({code})", clean(reason));
    }
    Err(Failure {
        exit,
        code,
        message,
    })
}

/// Код удалённой команды в пределах, которые передаёт ОС.
fn exit_code(code: i64) -> i32 {
    let kept = if cfg!(windows) {
        code as i32
    } else {
        code as i32 & 255
    };
    // 256 превратилось бы в «успех».
    if code != 0 && kept == 0 {
        1
    } else {
        kept
    }
}

/// `run`: вывод команды идёт как есть, её код становится кодом `homectl`.
pub fn finish_run(t: Value, raw: bool) -> Output {
    let text = |name: &str| t[name].as_str().unwrap_or_default().to_owned();
    let mut out = Output::new(Value::Null, text("stdout"));
    out.errors = text("stderr");
    out.raw = raw;
    let mut notes = Vec::new();
    for name in ["stdout", "stderr"] {
        if t["truncated"][name] == true {
            notes.push(format!("[{name} обрезан сервером]"));
        }
    }
    out.exit = match check(&t) {
        Ok(()) => exit_code(t["exit_code"].as_i64().unwrap_or(0)),
        Err(e) => {
            notes.push(e.message);
            e.exit
        }
    };
    for n in notes {
        if !out.errors.is_empty() && !out.errors.ends_with('\n') {
            out.errors.push('\n');
        }
        out.errors += &format!("{n}\n");
    }
    out.json = t;
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn machine_by_name_or_id() {
        let list = json!({"machines": [
            {"id": 1, "name": "Ноутбук"}, {"id": 2, "name": "pc"}, {"id": 3, "name": "PC"},
            {"id": 4, "name": "1"},
        ]});
        assert_eq!(find_machine(&list, "ноутбук").unwrap(), 1);
        assert_eq!(find_machine(&list, "3").unwrap(), 3);
        assert_eq!(find_machine(&list, "1").unwrap(), 4, "имя важнее номера");
        let twice = find_machine(&list, "pc").unwrap_err();
        assert!(twice.message.contains("2, 3"));
        assert!(find_machine(&list, "нет").is_err());
        assert!(find_machine(&json!({}), "1").is_err());
    }

    #[test]
    fn outcomes() {
        let exit = |t: Value| check(&t).map_or_else(|e| e.exit, |()| 0);
        assert_eq!(exit(json!({"state": "ok"})), 0);
        assert_eq!(exit(json!({"state": "denied"})), 254);
        let expired = |code: &str| json!({"state": "expired", "error": {"code": code}});
        assert_eq!(exit(expired("not_approved")), 254);
        assert_eq!(exit(expired("offline")), 253);
        assert_eq!(exit(json!({"state": "expired"})), 253);
        assert_eq!(exit(json!({"state": "lost"})), 253);
        assert_eq!(exit(json!({"state": "running"})), 255);
        assert_eq!(exit(json!({})), 255);
        assert_eq!(exit_code(3), 3);
        assert_ne!(exit_code(256), 0);
    }
}
