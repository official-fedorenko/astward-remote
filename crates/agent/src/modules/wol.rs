//! Wake-on-LAN: будит соседа по подсети.

use super::{core::Cancelled, fail, Shared};
use crate::sysinfo;
use homectl_proto::{msg::NetIf, TaskError};
use serde_json::Value;
use std::{
    io,
    net::{Ipv4Addr, SocketAddrV4, UdpSocket},
    thread,
    time::Duration,
};

const PORT: u16 = 9;

pub fn wake(_: &Shared, args: &Value, _: &Cancelled) -> Result<Value, TaskError> {
    let mac = args["mac"]
        .as_str()
        .and_then(parse_mac)
        .ok_or_else(|| fail("bad_args", "неверный mac"))?;
    let own: Vec<Ipv4Addr> = sysinfo::net().iter().filter_map(broadcast).collect();
    let to = match &args["broadcast"] {
        Value::Null => own,
        // Только своя подсеть: иначе сервер мог бы слать пакеты через агента куда угодно.
        Value::String(t) => match t.parse().ok().filter(|a| own.contains(a)) {
            Some(a) => vec![a],
            None => return Err(fail("bad_args", "broadcast не из подсетей этой машины")),
        },
        _ => return Err(fail("bad_args", "неверный broadcast")),
    };
    if to.is_empty() {
        return Err(fail("internal", "нет подходящей сети"));
    }
    for addr in to {
        send(&mac, SocketAddrV4::new(addr, PORT)).map_err(|e| fail("internal", e.to_string()))?;
    }
    Ok(Value::Null)
}

fn parse_mac(text: &str) -> Option<[u8; 6]> {
    let mut mac = [0; 6];
    let mut parts = text.split([':', '-']);
    for b in &mut mac {
        let p = parts.next()?;
        let hex = p.len() == 2 && p.bytes().all(|c| c.is_ascii_hexdigit());
        *b = u8::from_str_radix(p, 16).ok().filter(|_| hex)?;
    }
    // Младший бит первого байта: групповой адрес, спящей карты за ним нет.
    (parts.next().is_none() && mac != [0; 6] && mac[0] & 1 == 0).then_some(mac)
}

fn broadcast(n: &NetIf) -> Option<Ipv4Addr> {
    let ip: Ipv4Addr = n.ip.parse().ok()?;
    let host = u32::MAX.checked_shr(n.prefix.into()).filter(|h| *h > 1)?;
    Some(Ipv4Addr::from(u32::from(ip) | host))
}

fn send(mac: &[u8; 6], to: SocketAddrV4) -> io::Result<()> {
    let mut packet = vec![0xff; 6];
    packet.extend(mac.repeat(16));
    let sock = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    sock.set_broadcast(true)?;
    // UDP теряется, а повтор безвреден.
    for i in 0..3 {
        if i > 0 {
            thread::sleep(Duration::from_millis(50));
        }
        sock.send_to(&packet, to)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mac_and_broadcast() {
        let mac = [0xa8, 0xbb, 0xcc, 0xdd, 0xee, 1];
        assert_eq!(parse_mac("a8:BB:cc:dd:ee:01"), Some(mac));
        assert_eq!(parse_mac("a8-bb-cc-dd-ee-01"), Some(mac));
        for bad in [
            "",
            "a8:bb:cc:dd:ee",
            "a8:bb:cc:dd:ee:01:02",
            "+8:bb:cc:dd:ee:01",
            "ff:ff:ff:ff:ff:ff",
            "00:00:00:00:00:00",
        ] {
            assert_eq!(parse_mac(bad), None, "{bad}");
        }
        let net = |ip: &str, prefix| NetIf {
            mac: String::new(),
            ip: ip.into(),
            prefix,
        };
        let b = broadcast(&net("192.168.1.20", 24)).unwrap();
        assert_eq!(b, Ipv4Addr::new(192, 168, 1, 255));
        for bad in [31, 32, 200] {
            assert_eq!(broadcast(&net("10.0.0.1", bad)), None);
        }
    }

    #[test]
    fn packet_format() {
        let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
        rx.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let port = rx.local_addr().unwrap().port();
        let mac = [2, 3, 4, 5, 6, 7];
        send(&mac, SocketAddrV4::new(Ipv4Addr::LOCALHOST, port)).unwrap();
        let mut buf = [0; 200];
        let n = rx.recv(&mut buf).unwrap();
        assert_eq!(n, 102);
        assert_eq!(&buf[..6], &[0xff; 6]);
        assert!(buf[6..n].chunks(6).all(|c| c == mac));
    }
}
