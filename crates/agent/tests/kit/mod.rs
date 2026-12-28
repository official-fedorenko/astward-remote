//! Подписанные версии тестового агента для испытаний обновления.
#![allow(dead_code)]

use crate::common::{built, Msg, Peer};
use homectl_manifest::{host_target, sha256_hex, sign};
use homectl_proto::{msg::SignedManifest, Control};
use serde_json::{json, Value};
use std::{fs, path::Path, sync::OnceLock};

const SECRET: [u8; 32] = [7; 32];
pub const OLD: &str = "0.1.0";
pub const NEW: &str = "0.2.0";

/// Программа с версией и поведением из `examples/testagent.rs`.
pub fn program(tail: Value) -> Vec<u8> {
    static BASE: OnceLock<Vec<u8>> = OnceLock::new();
    let base = BASE.get_or_init(|| fs::read(built("examples/testagent")).unwrap());
    [base, &b"\nHOMECTL-TEST:"[..], tail.to_string().as_bytes()].concat()
}

pub fn new_version(mut tail: Value) -> Vec<u8> {
    tail["version"] = json!(NEW);
    program(tail)
}

pub fn write_program(path: &Path, bytes: &[u8]) {
    fs::write(path, bytes).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }
}

pub fn offer(version: &str, bytes: &[u8]) -> SignedManifest {
    let m = json!({
        "component": "agent", "name": "agent", "version": version,
        "target": host_target(), "size": bytes.len(), "sha256": sha256_hex(bytes),
    });
    let manifest = m.to_string();
    SignedManifest {
        signature: Some(sign(&SECRET, manifest.as_bytes())),
        manifest,
    }
}

/// Следующее сообщение `error`.
pub fn error(p: &mut Peer) -> (String, String) {
    loop {
        match p.recv() {
            Msg::Control(Control::Error(e)) => return (e.code, e.reference),
            Msg::Control(Control::Credit(_)) => {}
            m => panic!("{m:?}"),
        }
    }
}
