//! Проверка аргументов: модуль не доверяет им (docs/plugins.md).

use crate::platform;
use homectl_module_sdk::{Fail, Value};
use std::{path::PathBuf, process::Command};

#[derive(Debug)]
pub struct Args {
    cmd: String,
    cwd: Option<PathBuf>,
    env: Vec<(String, String)>,
}

impl Args {
    pub fn parse(v: &Value) -> Result<Self, Fail> {
        let cmd = text(v, "cmd")?.ok_or_else(|| Fail::bad_args("нужен cmd"))?;
        let cmd = cmd.trim();
        if cmd.is_empty() {
            return Err(Fail::bad_args("пустой cmd"));
        }
        if !platform::MULTILINE && cmd.contains(['\n', '\r']) {
            // cmd.exe молча выполнил бы только первую строку.
            return Err(Fail::bad_args("cmd на Windows должен быть одной строкой"));
        }
        let cwd = match text(v, "cwd")? {
            Some(d) if !d.is_empty() => {
                let d = PathBuf::from(d);
                if !d.is_dir() {
                    return Err(Fail::bad_args("каталог cwd не найден"));
                }
                Some(d)
            }
            // Иначе команда выполнялась бы в каталоге модуля.
            _ => platform::home().filter(|d| d.is_dir()),
        };
        let mut env = Vec::new();
        match v.get("env") {
            None | Some(Value::Null) => {}
            Some(Value::Object(map)) => {
                for (k, v) in map {
                    let v = v.as_str().filter(|v| !v.contains('\0'));
                    let bad = k.is_empty() || k.contains(['=', '\0']);
                    match v {
                        Some(v) if !bad => env.push((k.clone(), v.to_owned())),
                        _ => return Err(Fail::bad_args("неверная переменная в env")),
                    }
                }
            }
            Some(_) => return Err(Fail::bad_args("env должен быть словарём строк")),
        }
        Ok(Self {
            cmd: cmd.to_owned(),
            cwd,
            env,
        })
    }

    pub fn command(&self) -> Command {
        let mut c = platform::shell(&self.cmd);
        c.envs(self.env.iter().map(|(k, v)| (k, v)));
        if let Some(d) = &self.cwd {
            c.current_dir(d);
        }
        c
    }
}

fn text<'a>(v: &'a Value, name: &str) -> Result<Option<&'a str>, Fail> {
    match v.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if !s.contains('\0') => Ok(Some(s)),
        Some(_) => Err(Fail::bad_args(format!("неверный {name}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use homectl_module_sdk::json;

    #[test]
    fn rejects_bad_args() {
        assert!(Args::parse(&json!({"cmd": "echo hi", "env": {"A": "1"}, "cwd": null})).is_ok());
        for bad in [
            json!(null),
            json!({}),
            json!({"cmd": " "}),
            json!({"cmd": 5}),
            json!({"cmd": "a\0b"}),
            json!({"cmd": "a", "cwd": "/no/such/dir"}),
            json!({"cmd": "a", "env": ["A=1"]}),
            json!({"cmd": "a", "env": {"A": 1}}),
            json!({"cmd": "a", "env": {"A=B": "1"}}),
        ] {
            let e = Args::parse(&bad).unwrap_err();
            assert_eq!(e.code, "bad_args", "{bad}");
        }
        let two_lines = Args::parse(&json!({"cmd": "echo a\necho b"}));
        assert_eq!(two_lines.is_ok(), platform::MULTILINE);
    }
}
