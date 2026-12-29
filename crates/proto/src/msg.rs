//! Управляющие сообщения (JSON, поле `t`). Незнакомые поля игнорируются.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

macro_rules! control {
    ($($variant:ident($ty:ty) = $tag:literal),* $(,)?) => {
        #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
        #[serde(tag = "t")]
        pub enum Control {
            $(#[serde(rename = $tag)] $variant($ty),)*
        }
        const TAGS: &[&str] = &[$($tag),*];
    };
}

control! {
    Hello(Hello) = "hello",
    Welcome(Welcome) = "welcome",
    Reject(Reject) = "reject",
    Pair(Pair) = "pair",
    Attach(Attach) = "attach",
    Error(ErrorMsg) = "error",
    Modules(Modules) = "modules",
    Ping(Seq) = "ping",
    Pong(Seq) = "pong",
    Task(TaskMsg) = "task",
    Accepted(Id) = "accepted",
    Done(Done) = "done",
    Cancel(Id) = "cancel",
    Eof(Eof) = "eof",
    Event(Event) = "event",
    Credit(Credit) = "credit",
    OpenChannel(OpenChannel) = "open_channel",
    UpdateOffer(SignedManifest) = "update_offer",
    UpdateGet(UpdateGet) = "update_get",
    UpdateEnd(Id) = "update_end",
    ModuleDescribe(ModuleName) = "module_describe",
    ModuleManifest(ModuleManifest) = "module_manifest",
}

#[derive(Debug)]
pub enum ParseError {
    /// Ответить `error {code:"unknown_type"}`, соединение не рвать.
    UnknownType(String),
    Invalid(serde_json::Error),
}

impl Control {
    pub fn parse(json: &[u8]) -> Result<Self, ParseError> {
        let value: Value = serde_json::from_slice(json).map_err(ParseError::Invalid)?;
        if let Some(tag) = value.get("t").and_then(Value::as_str) {
            if !TAGS.contains(&tag) {
                return Err(ParseError::UnknownType(tag.to_owned()));
            }
        }
        serde_json::from_value(value).map_err(ParseError::Invalid)
    }

    pub fn to_json(&self) -> serde_json::Result<Vec<u8>> {
        serde_json::to_vec(self)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Hello {
    pub proto_min: u32,
    pub proto_max: u32,
    pub agent_version: String,
    pub hostname: String,
    pub os: String,
    pub arch: String,
    #[serde(default)]
    pub privileged: bool,
    #[serde(default)]
    pub user_session: bool,
    #[serde(default)]
    pub net: Vec<NetIf>,
    #[serde(default)]
    pub modules: Vec<ModuleInfo>,
    #[serde(default)]
    pub meta: BTreeMap<String, String>,
    #[serde(default)]
    pub enroll_token: Option<String>,
    /// Машина просит владельца подключить её кнопкой в панели.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pair: bool,
    /// Соединение установщика: сразу закроется, задач по нему не слать.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub temporary: bool,
}

/// Ответ на `hello` с `pair`: заявка ждёт владельца, код показать на экране.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Pair {
    pub code: String,
    pub expires_in_s: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NetIf {
    pub mac: String,
    pub ip: String,
    pub prefix: u8,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModuleInfo {
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub sha256: String,
    #[serde(default)]
    pub signed: bool,
    #[serde(default)]
    pub disabled: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Welcome {
    pub proto: u32,
    pub server_time: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Reject {
    /// Строка, а не enum: новый код не должен ломать старый агент.
    pub code: String,
    #[serde(default)]
    pub server_min: u32,
    #[serde(default)]
    pub server_max: u32,
    #[serde(default)]
    pub update: bool,
    #[serde(default)]
    pub retry_after_s: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Attach {
    pub proto: u32,
    pub ticket: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ErrorMsg {
    pub code: String,
    #[serde(rename = "ref", default)]
    pub reference: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Modules {
    pub modules: Vec<ModuleInfo>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Seq {
    pub seq: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Id {
    pub id: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RunAsWire {
    User,
    System,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskMsg {
    pub id: u64,
    pub module: String,
    pub action: String,
    #[serde(default)]
    pub args: Value,
    pub timeout_ms: Option<u64>,
    pub run_as: RunAsWire,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Ok,
    Error,
    Cancelled,
    Timeout,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Done {
    pub id: u64,
    pub status: Status,
    #[serde(default)]
    pub exit_code: Option<i32>,
    #[serde(default)]
    pub result: Value,
    #[serde(default)]
    pub error: Option<ErrorBody>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ErrorBody {
    pub code: String,
    #[serde(default)]
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Eof {
    pub id: u64,
    pub stream: u8,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Event {
    pub id: u64,
    pub name: String,
    #[serde(default)]
    pub data: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Credit {
    pub id: u64,
    pub stream: u8,
    pub bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OpenChannel {
    pub task_id: u64,
    pub ticket: String,
}

/// `manifest` передаётся строкой: подпись считается по точным байтам.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SignedManifest {
    pub manifest: String,
    pub signature: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UpdateGet {
    pub id: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModuleName {
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModuleManifest {
    pub name: String,
    pub manifest: String,
    pub signature: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_wire_format() {
        let json = br#"{"t":"task","id":42,"module":"exec","action":"run",
            "args":{"cmd":"ipconfig"},"timeout_ms":null,"run_as":"user","new_field":1}"#;
        let Ok(Control::Task(task)) = Control::parse(json) else {
            panic!("не разобрано");
        };
        assert_eq!(task.args["cmd"], "ipconfig");
        assert_eq!(task.timeout_ms, None);
        let again = Control::Task(task.clone()).to_json().unwrap();
        assert_eq!(Control::parse(&again).unwrap(), Control::Task(task));
    }

    #[test]
    fn minimal_hello_has_empty_defaults() {
        let json = br#"{"t":"hello","proto_min":1,"proto_max":1,"agent_version":"0.1.0",
            "hostname":"pc","os":"windows","arch":"x86_64"}"#;
        let Ok(Control::Hello(hello)) = Control::parse(json) else {
            panic!("не разобрано");
        };
        assert!(hello.meta.is_empty() && hello.modules.is_empty());
    }

    #[test]
    fn unknown_type_differs_from_garbage() {
        assert!(matches!(
            Control::parse(br#"{"t":"future"}"#),
            Err(ParseError::UnknownType(t)) if t == "future"
        ));
        assert!(matches!(Control::parse(b"{"), Err(ParseError::Invalid(_))));
        assert!(matches!(
            Control::parse(br#"{"t":"ping"}"#),
            Err(ParseError::Invalid(_))
        ));
    }
}
