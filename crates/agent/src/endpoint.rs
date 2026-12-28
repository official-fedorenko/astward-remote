//! Адреса сервера и строка подключения `hc1.` (docs/design.md).

use crate::invalid;
use base64::{
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
    Engine,
};
use serde::{Deserialize, Serialize};
use std::{io, net::IpAddr};
use tungstenite::http::Uri;

const PREFIX: &str = "hc1.";
const MAX_STRING: usize = 16 * 1024;
const MAX_ENDPOINTS: usize = 16;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Endpoint {
    #[serde(alias = "u")]
    pub url: String,
    /// Публичный ключ сервера, base64.
    #[serde(alias = "k")]
    pub key: String,
    /// Меньше значит важнее.
    #[serde(alias = "p", default)]
    pub priority: u32,
}

#[derive(Deserialize)]
struct ConnectString {
    e: Vec<Endpoint>,
    t: String,
}

/// Разобранный адрес.
#[derive(Debug, PartialEq)]
pub struct Target {
    pub tls: bool,
    pub host: String,
    pub port: u16,
}

impl Endpoint {
    pub fn server_key(&self) -> io::Result<[u8; 32]> {
        decode_key(&self.key).ok_or_else(|| invalid("неверный ключ сервера"))
    }

    pub fn target(&self) -> io::Result<Target> {
        let uri: Uri = self.url.parse().map_err(|_| invalid("неверный адрес"))?;
        let tls = match uri.scheme_str() {
            Some("wss") => true,
            Some("ws") => false,
            _ => return Err(invalid("адрес должен начинаться с wss:// или ws://")),
        };
        let host = uri.host().unwrap_or("");
        let host = host.trim_start_matches('[').trim_end_matches(']');
        if host.is_empty() {
            return Err(invalid("в адресе нет имени"));
        }
        Ok(Target {
            tls,
            host: host.to_owned(),
            port: uri.port_u16().unwrap_or(if tls { 443 } else { 80 }),
        })
    }
}

pub fn decode_key(text: &str) -> Option<[u8; 32]> {
    STANDARD.decode(text.trim()).ok()?.try_into().ok()
}

/// Адреса и одноразовый токен. В ошибках самой строки нет: в ней токен.
pub fn parse_connect(text: &str) -> io::Result<(Vec<Endpoint>, String)> {
    let bad = || invalid("неверная строка подключения");
    let text = text.trim();
    if text.len() > MAX_STRING {
        return Err(bad());
    }
    let body = text.strip_prefix(PREFIX).ok_or_else(bad)?;
    let json = URL_SAFE_NO_PAD.decode(body).map_err(|_| bad())?;
    let c: ConnectString = serde_json::from_slice(&json).map_err(|_| bad())?;
    if c.t.is_empty() || c.t.len() > 512 {
        return Err(bad());
    }
    check(&c.e)?;
    Ok((c.e, c.t))
}

pub fn check(list: &[Endpoint]) -> io::Result<()> {
    if list.is_empty() || list.len() > MAX_ENDPOINTS {
        return Err(invalid("нужно от 1 до 16 адресов сервера"));
    }
    for e in list {
        e.server_key()?;
        e.target()?;
    }
    Ok(())
}

/// Без TLS разрешены только свои сети: loopback, частные и link-local адреса.
pub fn is_local(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback() || v4.is_private() || v4.is_link_local(),
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => is_local(IpAddr::V4(v4)),
            None => v6.is_loopback() || v6.is_unique_local() || v6.is_unicast_link_local(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode(json: &str) -> String {
        format!("{PREFIX}{}", URL_SAFE_NO_PAD.encode(json))
    }

    #[test]
    fn parses_connect_string() {
        let key = STANDARD.encode([7; 32]);
        let json = format!(
            r#"{{"e":[{{"u":"wss://n.example.com/agent","k":"{key}","p":10}}],"t":"tok"}}"#
        );
        let (e, t) = parse_connect(&format!(" {}\n", encode(&json))).unwrap();
        assert_eq!((t.as_str(), e[0].priority), ("tok", 10));
        assert_eq!(e[0].server_key().unwrap(), [7; 32]);
        let target = e[0].target().unwrap();
        assert_eq!((target.tls, target.port), (true, 443));

        for bad in [
            "hc2.e30".to_owned(),
            encode("{}"),
            encode(&json.replace("tok", "")),
            encode(&json.replace("wss", "https")),
            encode(&json.replace(&key, "AA==")),
            encode(r#"{"e":[],"t":"x"}"#),
        ] {
            assert!(parse_connect(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn local_addresses() {
        for ip in ["127.0.0.1", "10.1.2.3", "192.168.0.1", "::1", "fd00::1"] {
            assert!(is_local(ip.parse().unwrap()), "{ip}");
        }
        for ip in [
            "8.8.8.8",
            "172.32.0.1",
            "2001:db8::1",
            "0.0.0.0",
            "::ffff:8.8.8.8",
        ] {
            assert!(!is_local(ip.parse().unwrap()), "{ip}");
        }
        let e = Endpoint {
            url: "ws://[::1]:81/agent".into(),
            key: String::new(),
            priority: 0,
        };
        let t = e.target().unwrap();
        assert_eq!((t.host.as_str(), t.port), ("::1", 81));
    }
}
