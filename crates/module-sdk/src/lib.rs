//! Цикл stdin/stdout для модулей агента (docs/plugins.md).
//!
//! ```no_run
//! use homectl_module_sdk::{run, Done, Fail};
//! run(|task, _input, out| match task.action.as_str() {
//!     "hello" => {
//!         out.data(1, b"hi\n")?;
//!         Ok(Done::code(0))
//!     }
//!     other => Err(Fail::unknown_action(other)),
//! })
//! ```
//!
//! Вход читает отдельный поток; `out` можно клонировать и писать из любых потоков.
//! Закрытый stdin означает, что агента больше нет: это то же самое, что отмена.

pub mod line;
#[cfg(target_os = "linux")]
pub mod session;

pub use line::{MAX_DATA, MAX_LINE, MAX_RESULT};
pub use serde_json::{json, Value};

use line::{bad, data_line, decode_data, read_line};
use serde::Deserialize;
use std::{
    io::{self, BufRead, Write},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{sync_channel, Receiver, RecvTimeoutError, SyncSender},
        Arc, Mutex,
    },
    time::Duration,
};

/// Версия протокола модулей.
pub const API: u32 = 1;

#[derive(Debug, Clone, Deserialize)]
pub struct Task {
    pub api: u32,
    pub id: u64,
    pub action: String,
    #[serde(default)]
    pub args: Value,
    /// `user` или `system`.
    #[serde(default)]
    pub run_as: String,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Input {
    Data(Vec<u8>),
    Eof,
    Event {
        name: String,
        data: Value,
    },
    /// После неё сообщений нет.
    Cancel,
}

#[derive(Deserialize)]
#[serde(tag = "t", rename_all = "lowercase")]
enum Wire {
    Start(Task),
    Data {
        b64: String,
    },
    Eof,
    Event {
        name: String,
        #[serde(default)]
        data: Value,
    },
    Cancel,
}

/// Признак отмены; дешёвый, можно проверять в цикле и раздавать потокам.
#[derive(Clone, Default)]
pub struct CancelFlag(Arc<AtomicBool>);

impl CancelFlag {
    pub fn is_set(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
    fn set(&self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Вход модуля. Если его не читать, агент перестанет присылать данные.
pub struct Inputs {
    rx: Receiver<Input>,
    cancel: CancelFlag,
}

impl Inputs {
    /// Ждёт следующее сообщение. После отмены всегда `Cancel`.
    pub fn recv(&self) -> Input {
        self.rx.recv().unwrap_or(Input::Cancel)
    }

    /// `None`: за это время ничего не пришло.
    pub fn recv_timeout(&self, wait: Duration) -> Option<Input> {
        match self.rx.recv_timeout(wait) {
            Ok(i) => Some(i),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => Some(Input::Cancel),
        }
    }

    pub fn cancelled(&self) -> bool {
        self.cancel.is_set()
    }

    pub fn cancel_flag(&self) -> CancelFlag {
        self.cancel.clone()
    }
}

/// Успешное завершение.
#[derive(Debug, Clone, PartialEq)]
pub struct Done {
    pub exit_code: i32,
    /// До `MAX_RESULT` байт в JSON, иначе задача закончится ошибкой `internal`.
    pub result: Value,
}

impl Done {
    pub fn code(exit_code: i32) -> Self {
        Self {
            exit_code,
            result: Value::Null,
        }
    }
    pub fn result(result: Value) -> Self {
        Self {
            exit_code: 0,
            result,
        }
    }
}

/// Ошибка. Общие коды перечислены в protocol.md, раздел 7.
#[derive(Debug, Clone, PartialEq)]
pub struct Fail {
    pub code: String,
    pub message: String,
}

impl Fail {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }
    pub fn bad_args(message: impl Into<String>) -> Self {
        Self::new("bad_args", message)
    }
    pub fn internal(message: impl Into<String>) -> Self {
        Self::new("internal", message)
    }
    pub fn unknown_action(action: &str) -> Self {
        Self::new("unknown_action", action)
    }
}

impl From<io::Error> for Fail {
    fn from(e: io::Error) -> Self {
        Self::internal(e.to_string())
    }
}

/// Выход модуля. Запись блокируется, пока у агента нет окна.
#[derive(Clone)]
pub struct Out(Arc<Mutex<Box<dyn Write + Send>>>);

impl Out {
    pub fn new(w: impl Write + Send + 'static) -> Self {
        Self(Arc::new(Mutex::new(Box::new(w))))
    }

    /// Поток 1–255. Длинные данные сами делятся на строки, пустые не отправляются.
    pub fn data(&self, stream: u8, bytes: &[u8]) -> io::Result<()> {
        check_stream(stream)?;
        for part in bytes.chunks(MAX_DATA) {
            self.write(&data_line(Some(stream), part))?;
        }
        Ok(())
    }

    pub fn eof(&self, stream: u8) -> io::Result<()> {
        check_stream(stream)?;
        self.json(&json!({"t": "eof", "stream": stream}))
    }

    pub fn event(&self, name: &str, data: Value) -> io::Result<()> {
        self.json(&json!({"t": "event", "name": name, "data": data}))
    }

    fn done(&self, d: &Done) -> io::Result<()> {
        if serde_json::to_vec(&d.result)?.len() > MAX_RESULT {
            return self.fail(&Fail::internal("result больше 32 КиБ"));
        }
        self.json(&json!({"t": "done", "exit_code": d.exit_code, "result": d.result}))
    }

    fn fail(&self, f: &Fail) -> io::Result<()> {
        // Обрезка по символам: длинное сообщение не должно помешать доставить сам отказ.
        let message: String = f.message.chars().take(4096).collect();
        self.json(&json!({"t": "fail", "code": f.code, "message": message}))
    }

    fn json(&self, v: &Value) -> io::Result<()> {
        let mut line = serde_json::to_vec(v)?;
        if line.len() > MAX_LINE {
            return Err(bad("строка длиннее 64 КиБ"));
        }
        line.push(b'\n');
        self.write(&line)
    }

    fn write(&self, line: &[u8]) -> io::Result<()> {
        let mut w = self.0.lock().unwrap_or_else(|e| e.into_inner());
        w.write_all(line)?;
        w.flush()
    }
}

fn check_stream(stream: u8) -> io::Result<()> {
    if stream == 0 {
        return Err(bad("поток 0 только входной"));
    }
    Ok(())
}

/// Точка входа модуля: читает `start`, вызывает `f`, шлёт `done`/`fail` и завершает процесс.
pub fn run(f: impl FnOnce(Task, Inputs, &Out) -> Result<Done, Fail>) -> ! {
    keep_stdio_private();
    let out = Out::new(io::stdout());
    let ok = serve(io::BufReader::new(io::stdin()), &out, f);
    std::process::exit(if ok { 0 } else { 1 })
}

/// То же без процесса: для тестов модулей.
pub fn serve(
    mut input: impl BufRead + Send + 'static,
    out: &Out,
    f: impl FnOnce(Task, Inputs, &Out) -> Result<Done, Fail>,
) -> bool {
    let mut buf = Vec::new();
    let task = match next(&mut input, &mut buf) {
        Ok(Some(Wire::Start(t))) if t.api <= API => t,
        Ok(Some(Wire::Start(t))) => {
            let text = format!("api {} не поддерживается", t.api);
            return out.fail(&Fail::internal(text)).is_ok();
        }
        _ => {
            let _ = out.fail(&Fail::internal("первой строкой ожидался start"));
            return false;
        }
    };
    let cancel = CancelFlag::default();
    // Небольшая очередь: лишнее остаётся в канале, и агент это видит.
    let (tx, rx) = sync_channel(4);
    let flag = cancel.clone();
    std::thread::spawn(move || read_inputs(input, buf, tx, flag));
    match f(task, Inputs { rx, cancel }, out) {
        Ok(done) => out.done(&done),
        Err(fail) => out.fail(&fail),
    }
    .is_ok()
}

fn next(r: &mut impl BufRead, buf: &mut Vec<u8>) -> io::Result<Option<Wire>> {
    if !read_line(r, buf)? {
        return Ok(None);
    }
    Ok(Some(serde_json::from_slice(buf)?))
}

fn read_inputs(mut r: impl BufRead, mut buf: Vec<u8>, tx: SyncSender<Input>, cancel: CancelFlag) {
    loop {
        let item = match next(&mut r, &mut buf) {
            Ok(Some(Wire::Data { b64 })) => match decode_data(&b64) {
                Ok(bytes) => Input::Data(bytes),
                Err(_) => Input::Cancel,
            },
            Ok(Some(Wire::Eof)) => Input::Eof,
            Ok(Some(Wire::Event { name, data })) => Input::Event { name, data },
            // Обрыв, мусор и второй start: продолжать работу не с чем.
            Ok(Some(Wire::Cancel | Wire::Start(_))) | Ok(None) | Err(_) => Input::Cancel,
        };
        let last = item == Input::Cancel;
        if last {
            cancel.set();
        }
        // Приёмника может уже не быть, но признак отмены ещё нужен.
        let _ = tx.send(item);
        if last {
            return;
        }
    }
}

/// Иначе процессы, запущенные модулем, унаследуют каналы агента и будут держать их открытыми.
#[cfg(windows)]
fn keep_stdio_private() {
    use std::os::windows::io::AsRawHandle;
    #[link(name = "kernel32")]
    extern "system" {
        fn SetHandleInformation(h: *mut std::ffi::c_void, mask: u32, flags: u32) -> i32;
    }
    const HANDLE_FLAG_INHERIT: u32 = 1;
    for h in [
        io::stdin().as_raw_handle(),
        io::stdout().as_raw_handle(),
        io::stderr().as_raw_handle(),
    ] {
        // SAFETY: дескрипторы принадлежат процессу; ошибка безвредна.
        unsafe { SetHandleInformation(h, HANDLE_FLAG_INHERIT, 0) };
    }
}

#[cfg(not(windows))]
fn keep_stdio_private() {}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Default)]
    struct Sink(Arc<Mutex<Vec<u8>>>);
    impl Write for Sink {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn play(
        input: &str,
        f: impl FnOnce(Task, Inputs, &Out) -> Result<Done, Fail>,
    ) -> (bool, Vec<Value>) {
        let sink = Sink::default();
        let out = Out::new(sink.clone());
        let ok = serve(io::Cursor::new(input.as_bytes().to_vec()), &out, f);
        let bytes = sink.0.lock().unwrap().clone();
        let lines = String::from_utf8(bytes).unwrap();
        let parse = |l: &str| serde_json::from_str(l).unwrap();
        (ok, lines.lines().map(parse).collect())
    }

    const START: &str = r#"{"t":"start","api":1,"id":42,"action":"run","args":{"a":1},"run_as":"user","timeout_ms":null,"later":1}"#;

    #[test]
    fn full_dialogue() {
        let input = format!(
            "{START}\n{}\n{}\n{}\n",
            r#"{"t":"data","b64":"aGk="}"#,
            r#"{"t":"event","name":"resize","data":{"cols":80}}"#,
            r#"{"t":"eof"}"#
        );
        let (ok, lines) = play(&input, |task, inputs, out| {
            assert_eq!((task.id, task.args["a"].as_i64()), (42, Some(1)));
            assert_eq!(inputs.recv(), Input::Data(b"hi".to_vec()));
            assert!(matches!(inputs.recv(), Input::Event { name, .. } if name == "resize"));
            assert_eq!(inputs.recv(), Input::Eof);
            // stdin закрылся: агента нет.
            assert_eq!(inputs.recv(), Input::Cancel);
            assert!(inputs.cancelled());
            out.data(1, &vec![0; MAX_DATA + 1])?;
            out.eof(1)?;
            assert!(out.data(0, b"x").is_err());
            Ok(Done::result(json!({"n": 1})))
        });
        assert!(ok);
        let kinds: Vec<_> = lines.iter().map(|l| l["t"].as_str().unwrap()).collect();
        assert_eq!(kinds, ["data", "data", "eof", "done"]);
        assert_eq!(lines[3]["result"]["n"], 1);
    }

    #[test]
    fn failures_are_reported() {
        let start = format!("{START}\n");
        let (_, l) = play(&start, |t, _, _| Err(Fail::unknown_action(&t.action)));
        assert_eq!(l[0]["code"], "unknown_action");
        let (_, l) = play(&start, |_, _, _| {
            Ok(Done::result(Value::String("x".repeat(MAX_RESULT))))
        });
        assert_eq!(
            (&l[0]["t"], &l[0]["code"]),
            (&json!("fail"), &json!("internal"))
        );
        let (ok, _) = play("{}\n", |_, _, _| unreachable!());
        assert!(!ok);
    }
}
