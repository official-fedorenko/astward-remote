//! Адреса клиентов, Origin и предел непроверенных соединений.

use crate::{util::lock, Res};
use axum::http::HeaderMap;
use std::{
    net::{IpAddr, Ipv6Addr, SocketAddr},
    sync::{Arc, Mutex},
};
use tokio::sync::oneshot;

const MAX_PENDING: usize = 64;
const MAX_PENDING_PER_ADDR: usize = 8;

/// `X-Forwarded-For` верим только своему прокси на loopback, и только последнему адресу:
/// его дописал сам прокси, остальное мог прислать клиент.
pub fn client_ip(peer: SocketAddr, headers: &HeaderMap) -> IpAddr {
    let peer = peer.ip().to_canonical();
    if !peer.is_loopback() {
        return peer;
    }
    headers
        .get_all("x-forwarded-for")
        .iter()
        .next_back()
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.rsplit(',').next())
        .and_then(|v| v.trim().parse::<IpAddr>().ok())
        .map_or(peer, |ip| ip.to_canonical())
}

/// Один клиент IPv6 обычно владеет целой /64.
pub fn rate_key(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => IpAddr::V6(Ipv6Addr::from(u128::from(v6) & !u128::from(u64::MAX))),
        v4 => v4,
    }
}

pub struct Origin {
    pub text: String,
    pub secure_cookie: bool,
}

impl Origin {
    /// Приводит адрес панели к виду, в котором браузер шлёт `Origin`.
    pub fn parse(url: &str) -> Res<Self> {
        let bad = || format!("адрес панели {url}: ожидается http(s)://узел[:порт]");
        let lower = url.to_ascii_lowercase();
        let (scheme, rest) = lower.split_once("://").ok_or_else(bad)?;
        let default_port = match scheme {
            "http" => ":80",
            "https" => ":443",
            _ => return Err(bad().into()),
        };
        let host = rest.split(['/', '?', '#']).next().unwrap_or("");
        let host = host.strip_suffix(default_port).unwrap_or(host);
        if host.is_empty() || host.contains(['@', ' ']) {
            return Err(bad().into());
        }
        Ok(Self {
            text: format!("{scheme}://{host}"),
            secure_cookie: !(scheme == "http" && is_loopback_host(host)),
        })
    }

    pub fn matches(&self, headers: &HeaderMap) -> bool {
        let mut all = headers.get_all("origin").iter();
        all.next()
            .is_some_and(|v| v.as_bytes() == self.text.as_bytes())
            && all.next().is_none()
    }
}

pub fn check_node_url(url: &str) -> Res<()> {
    let rest = url
        .strip_prefix("wss://")
        .or_else(|| url.strip_prefix("ws://"));
    match rest.and_then(|r| r.split_once('/')) {
        Some((host, "agent")) if !host.is_empty() => Ok(()),
        _ => Err(format!("адрес для агентов {url}: ожидается ws(s)://узел[:порт]/agent").into()),
    }
}

/// Адрес, который на другой машине привёл бы её к самой себе.
pub fn is_loopback_url(url: &str) -> bool {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    is_loopback_host(rest.split('/').next().unwrap_or(""))
}

fn is_loopback_host(host: &str) -> bool {
    let name = match host.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or(""),
        None => host.split(':').next().unwrap_or(""),
    };
    name == "localhost" || name.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

struct Waiting {
    id: u64,
    key: IpAddr,
    /// Удаление записи закрывает канал, и соединение узнаёт, что его вытеснили.
    _evict: oneshot::Sender<()>,
}

#[derive(Default)]
struct Queue {
    next: u64,
    /// По порядку прихода: первый самый старый.
    waiting: Vec<Waiting>,
}

/// Соединения, которые ещё не доказали свой ключ.
#[derive(Default)]
pub struct PendingLimit(Arc<Mutex<Queue>>);

pub struct Pending {
    queue: Arc<Mutex<Queue>>,
    id: u64,
    evicted: oneshot::Receiver<()>,
}

impl PendingLimit {
    /// Впускает всегда, при заполнении вытесняя самое старое: иначе молчащие соединения
    /// не пускали бы настоящих агентов.
    pub fn enter(&self, ip: IpAddr) -> Pending {
        let key = rate_key(ip);
        let (tx, evicted) = oneshot::channel();
        let mut q = lock(&self.0);
        if q.waiting.iter().filter(|w| w.key == key).count() >= MAX_PENDING_PER_ADDR {
            if let Some(i) = q.waiting.iter().position(|w| w.key == key) {
                q.waiting.remove(i);
            }
        } else if q.waiting.len() >= MAX_PENDING {
            q.waiting.remove(0);
        }
        q.next += 1;
        let id = q.next;
        q.waiting.push(Waiting {
            id,
            key,
            _evict: tx,
        });
        Pending {
            queue: self.0.clone(),
            id,
            evicted,
        }
    }
}

impl Pending {
    pub async fn evicted(&mut self) {
        let _ = (&mut self.evicted).await;
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        lock(&self.queue).waiting.retain(|w| w.id != self.id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn xff(values: &[&str]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for v in values {
            h.append(
                "x-forwarded-for",
                axum::http::HeaderValue::from_bytes(v.as_bytes()).unwrap(),
            );
        }
        h
    }

    #[test]
    fn forwarded_only_from_loopback_and_last() {
        let local: SocketAddr = "127.0.0.1:5".parse().unwrap();
        let remote: SocketAddr = "203.0.113.9:5".parse().unwrap();
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        assert_eq!(client_ip(local, &xff(&["1.1.1.1, 2.2.2.2"])), ip("2.2.2.2"));
        assert_eq!(
            client_ip(local, &xff(&["1.1.1.1", "3.3.3.3"])),
            ip("3.3.3.3")
        );
        assert_eq!(client_ip(local, &xff(&["мусор"])), ip("127.0.0.1"));
        assert_eq!(client_ip(remote, &xff(&["1.1.1.1"])), ip("203.0.113.9"));
        assert_eq!(
            rate_key(ip("2001:db8::1")),
            rate_key(ip("2001:db8::ffff:2"))
        );
        assert_ne!(rate_key(ip("2001:db8::1")), rate_key(ip("2001:db8:0:1::1")));
    }

    #[test]
    fn origins() {
        let o = |s| Origin::parse(s).unwrap();
        let want = "https://panel.example.com";
        assert_eq!(o("https://Panel.Example.com/").text, want);
        assert_eq!(o("https://panel.example.com:443").text, want);
        assert!(o("https://127.0.0.1").secure_cookie);
        assert!(o("http://panel.example.com").secure_cookie);
        assert!(!o("http://127.0.0.1:7080").secure_cookie);
        assert!(!o("http://[::1]:7080").secure_cookie);
        assert!(!o("http://localhost:7080").secure_cookie);
        assert!(Origin::parse("panel.example.com").is_err());
        assert!(Origin::parse("ftp://x").is_err());
    }

    #[test]
    fn node_urls() {
        assert!(check_node_url("wss://node.example.com/agent").is_ok());
        for bad in ["https://x/agent", "wss://node.example.com", "wss:///agent"] {
            assert!(check_node_url(bad).is_err(), "{bad}");
        }
        assert!(is_loopback_url("ws://127.0.0.1:7081/agent"));
        assert!(is_loopback_url("ws://[::1]:7081/agent"));
        assert!(!is_loopback_url("wss://node.example.com/agent"));
    }

    #[test]
    fn pending_evicts_oldest() {
        let limit = PendingLimit::default();
        let ip = |n: u8| IpAddr::from([10, 0, 0, n]);
        let gone = |p: &mut Pending| {
            matches!(
                p.evicted.try_recv(),
                Err(oneshot::error::TryRecvError::Closed)
            )
        };
        let mut other = limit.enter(ip(2));
        let mut first = limit.enter(ip(1));
        let mut held: Vec<_> = (0..8).map(|_| limit.enter(ip(1))).collect();
        assert!(gone(&mut first), "девятое с адреса вытесняет первое с него");
        assert!(!gone(&mut other) && !gone(&mut held[0]));
        for n in 10..65 {
            held.push(limit.enter(ip(n)));
        }
        assert!(!gone(&mut other));
        held.push(limit.enter(ip(100)));
        assert!(gone(&mut other), "65-е вытесняет самое старое");
        drop((held, first, other));
        assert!(lock(&limit.0).waiting.is_empty());
    }
}
