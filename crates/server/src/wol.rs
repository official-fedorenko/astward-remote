//! Кто может разбудить спящую машину: онлайн-агент из той же подсети за тем же внешним адресом.

use crate::{api::stored_json, net::rate_key};
use homectl_proto::msg::NetIf;
use rusqlite::{Connection, OptionalExtension};
use serde_json::{json, Value};
use std::{
    collections::HashSet,
    net::{IpAddr, Ipv4Addr},
};

pub struct Plan {
    pub helper: i64,
    pub args: Value,
}

struct Seat {
    id: i64,
    outside: Option<IpAddr>,
    net: Vec<NetIf>,
}

fn seat(r: &rusqlite::Row) -> rusqlite::Result<Seat> {
    let hello = stored_json(&r.get::<_, String>(2)?);
    Ok(Seat {
        id: r.get(0)?,
        outside: r.get::<_, String>(1)?.parse().ok().map(rate_key),
        net: serde_json::from_value(hello["net"].clone()).unwrap_or_default(),
    })
}

pub fn plan(c: &Connection, target: i64, online: &HashSet<i64>) -> rusqlite::Result<Option<Plan>> {
    const SEATS: &str = "SELECT id, last_ip, hello FROM machines WHERE revoked_at IS NULL";
    let sleeping = c
        .query_row(&format!("{SEATS} AND id = ?"), [target], seat)
        .optional()?;
    let Some(sleeping) = sleeping else {
        return Ok(None);
    };
    let all: Vec<Seat> = c
        .prepare(&format!("{SEATS} ORDER BY id"))?
        .query_map([], seat)?
        .collect::<Result<_, _>>()?;
    let awake = all
        .iter()
        .filter(|s| s.id != target && online.contains(&s.id));
    Ok(choose(&sleeping, awake))
}

fn choose<'a>(sleeping: &Seat, awake: impl Iterator<Item = &'a Seat> + Clone) -> Option<Plan> {
    let mut cards: Vec<([u8; 6], Ipv4Addr, u8)> = sleeping.net.iter().filter_map(card).collect();
    // Виртуальные мосты (docker) совпадают на разных машинах, их MAC назначены локально.
    cards.sort_by_key(|(mac, ..)| mac[0] & 2);
    for (mac, ip, prefix) in cards {
        let net = network(ip, prefix);
        let helper = awake.clone().find(|s| {
            s.outside.is_some()
                && s.outside == sleeping.outside
                && s.net
                    .iter()
                    .filter_map(card)
                    .any(|(_, ip, p)| p == prefix && network(ip, p) == net)
        });
        if let Some(helper) = helper {
            let broadcast = Ipv4Addr::from(net | (u32::MAX >> prefix));
            let mac: Vec<String> = mac.iter().map(|b| format!("{b:02x}")).collect();
            return Some(Plan {
                helper: helper.id,
                args: json!({"mac": mac.join(":"), "broadcast": broadcast.to_string()}),
            });
        }
    }
    None
}

fn network(ip: Ipv4Addr, prefix: u8) -> u32 {
    u32::from(ip) & !(u32::MAX >> prefix)
}

fn card(n: &NetIf) -> Option<([u8; 6], Ipv4Addr, u8)> {
    let mut mac = [0u8; 6];
    let mut parts = n.mac.split([':', '-']);
    for b in &mut mac {
        *b = parts
            .next()
            .filter(|p| p.len() == 2)
            .and_then(|p| u8::from_str_radix(p, 16).ok())?;
    }
    let ip: Ipv4Addr = n.ip.parse().ok()?;
    let good =
        parts.next().is_none() && mac != [0; 6] && mac[0] & 1 == 0 && (8..=30).contains(&n.prefix);
    (good && !ip.is_loopback() && !ip.is_link_local()).then_some((mac, ip, n.prefix))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn of(id: i64, outside: &str, net: &[(&str, &str, u8)]) -> Seat {
        Seat {
            id,
            outside: outside.parse().ok(),
            net: net
                .iter()
                .map(|(mac, ip, prefix)| NetIf {
                    mac: (*mac).into(),
                    ip: (*ip).into(),
                    prefix: *prefix,
                })
                .collect(),
        }
    }

    #[test]
    fn neighbour_in_same_home() {
        let docker = ("02:42:00:00:00:01", "172.17.0.1", 16);
        let me = [docker, ("AA-BB-CC-DD-EE-10", "192.168.1.20", 24)];
        // MAC с битом локального назначения тоже бывает у настоящих карт, но проверяется вторым.
        let me = of(1, "9.9.9.9", &me);
        let abroad = [docker, ("a8:bb:cc:dd:ee:11", "192.168.1.5", 24)];
        let abroad = of(2, "8.8.8.8", &abroad);
        let home = of(4, "9.9.9.9", &[("a8:bb:cc:dd:ee:12", "192.168.1.7", 24)]);
        let plan = choose(&me, [&abroad, &home].into_iter()).unwrap();
        assert_eq!(plan.helper, 4);
        assert_eq!(
            plan.args,
            json!({"mac": "aa:bb:cc:dd:ee:10", "broadcast": "192.168.1.255"})
        );
        assert!(choose(&me, [&abroad].into_iter()).is_none());
    }

    #[test]
    fn physical_card_goes_first() {
        let docker = ("02:42:00:00:00:01", "172.17.0.1", 16);
        let real = ("a8:bb:cc:dd:ee:10", "192.168.1.20", 24);
        let me = of(1, "9.9.9.9", &[docker, real]);
        let peer = of(
            2,
            "9.9.9.9",
            &[docker, ("a8:00:00:00:00:01", "192.168.1.3", 24)],
        );
        let plan = choose(&me, [&peer].into_iter()).unwrap();
        assert_eq!(plan.args["mac"], "a8:bb:cc:dd:ee:10");
    }

    #[test]
    fn bad_cards() {
        for bad in [
            ("00:00:00:00:00:00", "10.0.0.1", 24),
            ("ff:ff:ff:ff:ff:ff", "10.0.0.1", 24),
            ("aa:bb:cc:dd:ee", "10.0.0.1", 24),
            ("aa:bb:cc:dd:ee:ff:00", "10.0.0.1", 24),
            ("aa:bb:cc:dd:ee:ff", "10.0.0.1", 0),
            ("aa:bb:cc:dd:ee:ff", "10.0.0.1", 200),
            ("aa:bb:cc:dd:ee:ff", "127.0.0.1", 8),
            ("aa:bb:cc:dd:ee:ff", "fe80::1", 24),
        ] {
            assert!(card(&of(1, "1.1.1.1", &[bad]).net[0]).is_none(), "{bad:?}");
        }
    }
}
