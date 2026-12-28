//! Модуль `processes`. Командная строка не показывается: в ней бывают пароли,
//! а `list` считается безопасным действием.

#[cfg_attr(windows, path = "windows.rs")]
#[cfg_attr(not(windows), path = "linux.rs")]
mod os;

use homectl_module_sdk::{json, run, Done, Fail, Inputs, Out, Task, Value, MAX_RESULT};

/// Большой результат в потоке 3 не длиннее 1 МиБ; запас на обрамление списка.
const MAX_LIST: usize = 1024 * 1024 - 1024;

struct Process {
    pid: u32,
    ppid: u32,
    name: String,
    memory: u64,
    cpu_ms: u64,
    /// Секунды Unix. Вместе с pid однозначно определяет процесс.
    started: u64,
    user: Option<String>,
}

fn main() {
    run(handle)
}

fn handle(task: Task, _input: Inputs, out: &Out) -> Result<Done, Fail> {
    match task.action.as_str() {
        "list" => {
            let result = table(os::list()?, MAX_LIST);
            let text = result.to_string();
            if text.len() <= MAX_RESULT {
                return Ok(Done::result(result));
            }
            // Без `artifact` сервер сам положит содержимое потока в `result`.
            out.data(3, text.as_bytes())?;
            out.eof(3)?;
            Ok(Done::code(0))
        }
        "kill" => kill(&task.args),
        other => Err(Fail::unknown_action(other)),
    }
}

fn table(all: Vec<Process>, max: usize) -> Value {
    let (mut rows, mut size, mut truncated) = (Vec::new(), 0, false);
    for p in all {
        let row = json!({"pid": p.pid, "ppid": p.ppid, "name": p.name, "memory": p.memory,
                         "cpu_ms": p.cpu_ms, "started": p.started, "user": p.user});
        size += row.to_string().len() + 1;
        if size > max {
            truncated = true;
            break;
        }
        rows.push(row);
    }
    let count = rows.len();
    json!({"processes": rows, "count": count, "truncated": truncated})
}

fn kill(args: &Value) -> Result<Done, Fail> {
    // В kill(2) отрицательный pid означает группу, а -1 все процессы.
    let pid = args["pid"]
        .as_u64()
        .and_then(|p| u32::try_from(p).ok())
        .filter(|&p| p <= i32::MAX as u32)
        .ok_or_else(|| Fail::bad_args("pid"))?;
    // Обязательно: подтверждение приходит через минуты, а pid за это время мог смениться.
    let started = args["started"]
        .as_u64()
        .ok_or_else(|| Fail::bad_args("нужен started из списка процессов"))?;
    let force = match &args["force"] {
        Value::Null => false,
        v => v.as_bool().ok_or_else(|| Fail::bad_args("force"))?,
    };
    if pid <= os::LAST_SYSTEM_PID {
        return Err(Fail::bad_args("системный процесс не завершается"));
    }
    if pid == std::process::id() || Some(pid) == os::parent() {
        return Err(Fail::bad_args("это сам агент"));
    }
    let exited = os::kill(pid, started, force)?;
    Ok(Done::result(json!({"pid": pid, "exited": exited})))
}

/// Часы и округление могут дать соседнюю секунду.
fn same_start(expected: u64, actual: u64) -> Result<(), Fail> {
    if expected.abs_diff(actual) > 1 {
        return Err(Fail::bad_args("под этим pid уже другой процесс"));
    }
    Ok(())
}

fn not_found(pid: u32) -> Fail {
    Fail::bad_args(format!("процесса {pid} нет"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dangerous_pids_are_refused() {
        for pid in [
            json!(0),
            json!(1),
            json!(-1),
            json!("5"),
            json!(null),
            json!(1.5),
            json!(4294967295u64),
            json!(4294967296u64),
            json!(std::process::id()),
            json!(os::parent().unwrap()),
        ] {
            let e = kill(&json!({"pid": pid, "started": 1})).unwrap_err();
            assert_eq!(e.code, "bad_args", "{pid}");
            assert!(
                !e.message.contains("другой"),
                "{pid}: отказ до проверки времени"
            );
        }
    }

    #[test]
    fn own_process_is_described() {
        let me = std::process::id();
        let all = os::list().unwrap();
        let p = all.iter().find(|p| p.pid == me).unwrap();
        assert_eq!(Some(p.ppid), os::parent());
        assert!(p.name.starts_with("processes"), "{}", p.name);
        assert!(p.memory > 100_000);
        assert!(p.user.as_ref().is_some_and(|u| !u.is_empty()));
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap();
        assert!(now.as_secs().abs_diff(p.started) < 60, "{}", p.started);
    }

    #[test]
    fn long_list_is_cut_between_rows() {
        let all = |n| {
            (0..n)
                .map(|pid| Process {
                    pid,
                    ppid: 0,
                    name: "имя \"в кавычках\"".into(),
                    memory: 1,
                    cpu_ms: 1,
                    started: 1,
                    user: None,
                })
                .collect::<Vec<_>>()
        };
        let v = table(all(20_000), MAX_LIST);
        assert!(v.to_string().len() <= 1024 * 1024);
        assert_eq!(v["truncated"], true);
        let rows = v["processes"].as_array().unwrap();
        assert!(rows.len() > 5000 && v["count"] == rows.len());
        assert_eq!(table(all(3), MAX_LIST)["truncated"], false);
    }

    #[test]
    fn start_time_guards_reuse() {
        assert!(same_start(5, 6).is_ok());
        assert!(same_start(5, 9).is_err());
    }
}
