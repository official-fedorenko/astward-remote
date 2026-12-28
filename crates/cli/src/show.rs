//! Вывод для человека.

use serde_json::Value;

/// Управляющие символы из чужих строк могли бы управлять терминалом.
pub fn clean(s: &str) -> String {
    let hidden = |c: char| {
        c.is_control()
            || matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
    };
    s.chars()
        .map(|c| if hidden(c) { '\u{fffd}' } else { c })
        .collect()
}

/// Поле как текст: строка без кавычек, `null` пусто.
pub fn field(v: &Value, name: &str) -> String {
    match &v[name] {
        Value::Null => String::new(),
        Value::String(s) => clean(s),
        other => clean(&other.to_string()),
    }
}

/// JSON с отступами. serde_json экранирует не все управляющие символы.
fn pretty(v: &Value) -> String {
    let text = format!("{v:#}");
    text.lines().map(|l| clean(l) + "\n").collect()
}

pub fn size(n: u64) -> String {
    if n < 1024 {
        return format!("{n} Б");
    }
    let mut value = n as f64 / 1024.0;
    let mut unit = "КиБ";
    for next in ["МиБ", "ГиБ"] {
        if value >= 1024.0 {
            value /= 1024.0;
            unit = next;
        }
    }
    format!("{value:.1} {unit}")
}

/// Секунды Unix в `ГГГГ-ММ-ДД ЧЧ:ММ` по UTC.
fn time(at: u64) -> String {
    let (days, rest) = (at / 86_400, at % 86_400);
    // Алгоритм civil_from_days Говарда Хиннанта для дат после 1970 года.
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z % 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + u64::from(month <= 2);
    let (hour, minute) = (rest / 3600, rest % 3600 / 60);
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}")
}

fn when(v: &Value) -> String {
    // Дальше 9999 года формат теряет смысл.
    v.as_u64()
        .filter(|&t| t < 253_402_300_800)
        .map(time)
        .unwrap_or_default()
}

/// Столбцы по ширине содержимого.
fn table(list: &Value, head: &[&str], row: impl Fn(&Value) -> Vec<String>) -> String {
    let mut rows: Vec<Vec<String>> = vec![head.iter().map(|s| s.to_string()).collect()];
    rows.extend(list.as_array().into_iter().flatten().map(row));
    let widths: Vec<usize> = (0..head.len())
        .map(|i| {
            let cells = rows.iter().filter_map(|r| r.get(i));
            cells.map(|c| c.chars().count()).max().unwrap_or(0)
        })
        .collect();
    let mut out = String::new();
    for row in &rows {
        let cells = row.iter().zip(&widths).map(|(c, &w)| format!("{c:w$}"));
        out += cells.collect::<Vec<_>>().join("  ").trim_end();
        out.push('\n');
    }
    out
}

pub fn machines(v: &Value) -> String {
    let head = ["№", "ИМЯ", "СВЯЗЬ", "ОС", "АГЕНТ", "БЫЛА (UTC)"];
    table(&v["machines"], &head, |m| {
        let online = m["online"] == true;
        let seen = if online {
            String::new()
        } else {
            when(&m["last_seen"])
        };
        vec![
            field(m, "id"),
            field(m, "name"),
            if online { "есть" } else { "нет" }.into(),
            format!("{} {}", field(m, "os"), field(m, "arch")),
            field(m, "agent_version"),
            seen,
        ]
    })
}

pub fn result(module: &str, action: &str, t: &Value) -> String {
    let r = &t["result"];
    let mut text = match (module, action) {
        ("processes", "list") => {
            let head = ["PID", "ИМЯ", "ПАМЯТЬ", "ЦП, С", "ЗАПУЩЕН", "ПОЛЬЗОВАТЕЛЬ"];
            table(&r["processes"], &head, |p| {
                vec![
                    field(p, "pid"),
                    field(p, "name"),
                    size(p["memory"].as_u64().unwrap_or(0)),
                    (p["cpu_ms"].as_u64().unwrap_or(0) / 1000).to_string(),
                    // Как есть: это число нужно для processes.kill.
                    field(p, "started"),
                    field(p, "user"),
                ]
            })
        }
        ("files", "list") => {
            let head = ["ТИП", "РАЗМЕР", "ИЗМЕНЁН (UTC)", "ИМЯ"];
            table(&r["entries"], &head, |e| {
                let bytes = e["size"].as_u64().filter(|_| e["type"] == "file");
                vec![
                    field(e, "type"),
                    bytes.map(size).unwrap_or_default(),
                    when(&e["modified"]),
                    field(e, "name"),
                ]
            })
        }
        _ => return pretty(r),
    };
    if r["truncated"] == true {
        text += "список неполный";
        if let Some(e) = r["entries"].as_array().and_then(|e| e.last()) {
            text += &format!(", дальше: --after \"{}\"", field(e, "name"));
        }
        text.push('\n');
    }
    text
}

pub fn task(t: &Value) -> String {
    let mut out = format!(
        "задача {}: {}.{} на машине {}, {}\n",
        field(t, "id"),
        field(t, "module"),
        field(t, "action"),
        field(t, "machine"),
        field(t, "state"),
    );
    if !t["exit_code"].is_null() {
        out += &format!("код выхода: {}\n", field(t, "exit_code"));
    }
    if !t["error"].is_null() {
        let e = &t["error"];
        out += &format!("ошибка: {} ({})\n", field(e, "message"), field(e, "code"));
    }
    if !t["result"].is_null() {
        out += &pretty(&t["result"]);
    }
    for (name, title) in [("stdout", "вывод"), ("stderr", "ошибки")] {
        let text = t[name].as_str().unwrap_or_default();
        if !text.is_empty() {
            out += &format!("--- {title}\n");
            out.extend(text.lines().map(|l| clean(l) + "\n"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn hostile_strings() {
        assert_eq!(
            clean("a\x1b[2Jb\u{202e}\n"),
            "a\u{fffd}[2Jb\u{fffd}\u{fffd}"
        );
        let v = json!({"machines": [{"id": 1, "name": "x\x1b]0;y\x07", "last_seen": u64::MAX}]});
        assert!(!machines(&v).contains('\x1b'));
        let t = json!({"stdout": "\x1b[31m", "result": {"a": "\u{9b}31m"}});
        assert!(!task(&t).contains(['\x1b', '\u{9b}']));
    }

    #[test]
    fn dates_and_sizes() {
        assert_eq!(time(0), "1970-01-01 00:00");
        assert_eq!(time(951_782_340), "2000-02-28 23:59");
        assert_eq!(time(951_782_400), "2000-02-29 00:00");
        assert_eq!(time(1_798_761_599), "2026-12-31 23:59");
        assert_eq!(size(1023), "1023 Б");
        assert_eq!(size(1536), "1.5 КиБ");
        assert_eq!(size(3 << 20), "3.0 МиБ");
        assert_eq!(size(5 << 40), "5120.0 ГиБ");
    }
}
