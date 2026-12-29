//! Заявки машин, которые просят владельца подключить их кнопкой. Только в памяти: после
//! перезапуска машина просит заново.
//!
//! Создаются и решаются заявки в потоке базы, поэтому две вкладки и вернувшаяся машина не могут
//! разойтись в том, что решено.

use crate::{
    api::{detached, parse_id, ApiError, IdPath, Json, Parsed},
    auth::Actor,
    db::{self, Audit},
    installer,
    machines::{self, Newcomer},
    net::rate_key,
    util::{lock, now, random, valid_label},
    App, Shared,
};
use axum::{
    extract::{Path, State},
    http::StatusCode,
    Extension,
};
use rusqlite::Connection;
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    net::IpAddr,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use tokio::{runtime::Handle, sync::oneshot, time::Instant};

const MAX_OPEN: usize = 10;
const MAX_OPEN_PER_ADDR: usize = 3;
/// Записей `pair.request` в час. Вытеснение позволяет заводить заявки без конца, а журнал вечный.
const MAX_NOTED: u32 = 60;
const NOTED_FOR: Duration = Duration::from_secs(3600);
/// Обрывы и возвраты машин без ключа: событий о них не больше одного за это время.
const FLICKER: Duration = Duration::from_secs(1);

#[derive(Debug, PartialEq)]
pub enum Verdict {
    Accepted,
    Denied,
    Expired,
    /// Владелец выключил приём заявок.
    Off,
}

#[derive(Clone, Copy, PartialEq)]
enum Phase {
    Open,
    /// Решение пишется в базу: истечь заявка уже не может.
    Deciding,
    Accepted(i64),
    Denied,
}

struct Request {
    id: i64,
    code: String,
    who: Newcomer,
    addr: IpAddr,
    created_at: i64,
    deadline: Instant,
    state: Phase,
    /// Номер соединения, которое ждёт ответа, и канал к нему.
    link: Option<(u64, oneshot::Sender<Verdict>)>,
    /// Машина узнала об отказе, и следующая её просьба новая.
    told: bool,
}

#[derive(Default)]
struct Inner {
    closed: bool,
    next_conn: u64,
    /// По порядку создания: первая самая старая.
    list: Vec<Request>,
    /// Начало часа и записей в журнале за него.
    noted: Option<(Instant, u32)>,
}

pub struct Pairings {
    /// Поток базы не принадлежит runtime, `tokio::spawn` в нём паникует.
    runtime: Handle,
    inner: Mutex<Inner>,
    flicker: AtomicBool,
}

/// Место соединения в заявке. Пока оно живо, заявка считается «на связи».
pub struct Waiter {
    app: Shared,
    id: i64,
    conn: u64,
    pub code: String,
    pub left: Duration,
    /// Ошибка канала: соединение заменено или сервер остановлен.
    pub verdict: oneshot::Receiver<Verdict>,
}

impl Drop for Waiter {
    fn drop(&mut self) {
        let mut inner = lock(&self.app.pairings.inner);
        let link = |r: &Request| r.link.as_ref().map(|(conn, _)| *conn);
        let mine = inner
            .list
            .iter_mut()
            .find(|r| r.id == self.id && link(r) == Some(self.conn));
        if let Some(r) = mine {
            r.link = None;
            drop(inner);
            flicker(&self.app);
        }
    }
}

fn flicker(app: &Shared) {
    if app.pairings.flicker.swap(true, Ordering::AcqRel) {
        return;
    }
    let runtime = &app.pairings.runtime;
    let app = Arc::downgrade(app);
    runtime.spawn(async move {
        tokio::time::sleep(FLICKER).await;
        if let Some(app) = app.upgrade() {
            app.pairings.flicker.store(false, Ordering::Release);
            app.events.pairing();
        }
    });
}

enum Claim {
    Missing,
    Decided(Phase),
    /// Решать этому вызову.
    Mine(Newcomer),
}

impl Pairings {
    pub fn new(runtime: Handle) -> Self {
        Self {
            runtime,
            inner: Mutex::default(),
            flicker: AtomicBool::new(false),
        }
    }

    /// `true`: истекла заявка, которую видел владелец.
    pub fn purge(&self) -> bool {
        lock(&self.inner).purge(Instant::now())
    }

    /// Машина подключилась другим способом или сервер отказался от заявки.
    pub fn forget(&self, key: &[u8; 32]) -> bool {
        let mut inner = lock(&self.inner);
        let before = inner.list.len();
        inner
            .list
            .retain(|r| r.who.key != *key || r.state != Phase::Open);
        inner.list.len() < before
    }

    /// Закрывает все ждущие заявки. Вызывать в потоке базы.
    pub fn turn_off(&self) -> bool {
        let mut inner = lock(&self.inner);
        let before = inner.list.len();
        inner.list.retain_mut(|r| {
            if r.state != Phase::Open {
                return true;
            }
            if let Some((_, link)) = r.link.take() {
                let _ = link.send(Verdict::Off);
            }
            false
        });
        inner.list.len() < before
    }

    pub fn close(&self) {
        let mut inner = lock(&self.inner);
        inner.closed = true;
        inner.list.clear();
    }

    fn claim(&self, id: i64) -> Claim {
        let mut inner = lock(&self.inner);
        inner.purge(Instant::now());
        match inner.list.iter_mut().find(|r| r.id == id) {
            None => Claim::Missing,
            Some(r) if r.state == Phase::Open => {
                r.state = Phase::Deciding;
                Claim::Mine(r.who.clone())
            }
            Some(r) => Claim::Decided(r.state),
        }
    }

    fn settle(&self, id: i64, state: Phase) {
        let mut inner = lock(&self.inner);
        let Some(r) = inner.list.iter_mut().find(|r| r.id == id) else {
            return;
        };
        r.state = state;
        let verdict = match state {
            Phase::Accepted(_) => Verdict::Accepted,
            Phase::Denied => Verdict::Denied,
            Phase::Open | Phase::Deciding => return,
        };
        r.who.hello = String::new();
        if let Some((_, link)) = r.link.take() {
            r.told = link.send(verdict).is_ok();
        }
    }

    fn shown(&self, life: Duration) -> Vec<Value> {
        let mut inner = lock(&self.inner);
        inner.purge(Instant::now());
        let open = inner
            .list
            .iter()
            .filter(|r| matches!(r.state, Phase::Open | Phase::Deciding));
        open.map(|r| {
            json!({
                "id": r.id, "code": r.code, "hostname": r.who.hostname, "os": r.who.os,
                "arch": r.who.arch, "ip": r.who.ip, "user": r.who.user,
                "privileged": r.who.privileged, "online": r.link.is_some(),
                "created_at": r.created_at,
                "expires_at": r.created_at + life.as_secs() as i64,
            })
        })
        .collect()
    }
}

impl Inner {
    fn purge(&mut self, now: Instant) -> bool {
        let mut seen = false;
        self.list.retain_mut(|r| {
            if now < r.deadline || r.state == Phase::Deciding {
                return true;
            }
            if r.state == Phase::Open {
                seen = true;
                if let Some((_, link)) = r.link.take() {
                    let _ = link.send(Verdict::Expired);
                }
            }
            false
        });
        seen
    }

    /// Освобождает место самой старой заявки не на связи.
    fn evict(&mut self, fits: impl Fn(&Request) -> bool) -> bool {
        let oldest = self
            .list
            .iter()
            .position(|r| r.state == Phase::Open && r.link.is_none() && fits(r));
        oldest.map(|i| self.list.remove(i)).is_some()
    }

    /// Место для новой заявки. `None`: все заняты машинами на связи.
    /// Иначе пришлось ли кого-то вытеснить.
    fn room(&mut self, addr: IpAddr) -> Option<bool> {
        let open = || self.list.iter().filter(|r| r.state == Phase::Open);
        let (all, near) = (open().count(), open().filter(|r| r.addr == addr).count());
        if near >= MAX_OPEN_PER_ADDR {
            return self.evict(|r| r.addr == addr).then_some(true);
        }
        if all >= MAX_OPEN {
            return (self.evict(|r| r.addr == addr) || self.evict(|_| true)).then_some(true);
        }
        Some(false)
    }

    /// Можно ли ещё писать в журнал.
    fn note(&mut self, now: Instant) -> bool {
        let noted = self
            .noted
            .filter(|(from, _)| now.duration_since(*from) < NOTED_FOR);
        let (from, n) = noted.unwrap_or((now, 0));
        self.noted = Some((from, n.saturating_add(1)));
        n < MAX_NOTED
    }
}

/// Новая заявка или возврат к прежней: ключ тот же, код и срок тоже. Описание остаётся первым:
/// владелец подтверждает то, что видел. Вызывать в транзакции потока базы.
pub fn ask(
    app: &Shared,
    c: &Connection,
    who: Newcomer,
    addr: IpAddr,
    at: i64,
) -> rusqlite::Result<Result<Waiter, &'static str>> {
    const BUSY: &str = "pair_busy";
    if !installer::pairing(c)? {
        return Ok(Err("pair_off"));
    }
    let addr = rate_key(addr);
    let now = Instant::now();
    let (waiter, evicted, noted) = {
        let mut inner = lock(&app.pairings.inner);
        if inner.closed {
            return Ok(Err(BUSY));
        }
        inner.purge(now);
        let Inner {
            list, next_conn, ..
        } = &mut *inner;
        *next_conn += 1;
        let conn = *next_conn;
        let (tx, verdict) = oneshot::channel();
        let waiter = |r: &Request| Waiter {
            app: app.clone(),
            id: r.id,
            conn,
            code: r.code.clone(),
            left: r.deadline.saturating_duration_since(now),
            verdict,
        };
        let same = |r: &&mut Request| r.who.key == who.key;
        if let Some(r) = list
            .iter_mut()
            .filter(same)
            .find(|r| r.state == Phase::Open)
        {
            r.link = Some((conn, tx));
            flicker(app);
            return Ok(Ok(waiter(r)));
        }
        if let Some(r) = list
            .iter_mut()
            .filter(same)
            .find(|r| r.state == Phase::Denied && !r.told)
        {
            r.told = true;
            return Ok(Err("pair_denied"));
        }
        let Some(evicted) = inner.room(addr) else {
            return Ok(Err(BUSY));
        };
        let Some((id, code)) = fresh(&inner.list) else {
            return Ok(Err(BUSY));
        };
        let r = Request {
            id,
            code,
            who: who.clone(),
            addr,
            created_at: at,
            deadline: now + app.timing.pair,
            state: Phase::Open,
            link: Some((conn, tx)),
            told: false,
        };
        let waiter = waiter(&r);
        inner.list.push(r);
        (waiter, evicted, inner.note(now))
    };
    let entry = Audit {
        actor: "agent",
        ip: Some(&who.ip),
        action: "pair.request",
        detail: json!({"hostname": who.hostname, "user": who.user, "os": who.os}),
        ..Default::default()
    };
    if noted {
        if let Err(e) = db::audit(c, at, entry) {
            app.pairings.forget(&who.key);
            return Err(e);
        }
    }
    if evicted {
        flicker(app);
    } else {
        app.events.pairing();
    }
    Ok(Ok(waiter))
}

/// Номер случайный: после перезапуска вкладка не должна попасть прежним номером в чужую заявку.
/// 52 бита число в JavaScript хранит точно.
fn fresh(list: &[Request]) -> Option<(i64, String)> {
    let id = (u64::from_le_bytes(random().ok()?) >> 12) as i64;
    if list.iter().any(|r| r.id == id) {
        return None;
    }
    loop {
        let code = format!("{:04}", u32::from_le_bytes(random().ok()?) % 10_000);
        // Заявок в списке намного меньше 10 000.
        if !list.iter().any(|r| r.code == code) {
            return Some((id, code));
        }
    }
}

pub async fn list(State(app): State<Shared>) -> Json {
    let list = app.pairings.shown(app.timing.pair);
    Json(StatusCode::OK, json!({"pairings": list}))
}

#[derive(Deserialize, Clone, Copy, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Decision {
    Accept,
    Deny,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Answer {
    decision: Decision,
    name: Option<String>,
}

pub async fn decide(
    State(app): State<Shared>,
    Extension(actor): Extension<Actor>,
    Path(id): IdPath,
    Parsed(body): Parsed<Answer>,
) -> Result<Json, ApiError> {
    let id = parse_id(&id)?;
    if body.name.as_deref().is_some_and(|n| !valid_label(n)) {
        return Err(ApiError::bad_request("name: 1-128 байт"));
    }
    detached(async move {
        let a = app.clone();
        app.db
            .run(move |conn| Ok(settle(&a, conn, &actor, id, body)))
            .await?
    })
    .await
}

fn settle(
    app: &App,
    conn: &mut Connection,
    actor: &Actor,
    id: i64,
    body: Answer,
) -> Result<Json, ApiError> {
    let reply = |state| match state {
        Phase::Accepted(machine) => Json(StatusCode::OK, json!({"machine": machine})),
        _ => Json(StatusCode::OK, json!({"ok": true})),
    };
    let accept = body.decision == Decision::Accept;
    let who = match app.pairings.claim(id) {
        Claim::Missing => return Err(ApiError::not_found()),
        Claim::Decided(state) if matches!(state, Phase::Accepted(_)) == accept => {
            return Ok(reply(state));
        }
        Claim::Decided(_) => {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                "already_decided",
                "по этой заявке уже есть другое решение",
            ))
        }
        Claim::Mine(who) => who,
    };
    let done = db::with_tx(conn, |c| {
        let at = now();
        let mut detail = json!({"hostname": who.hostname, "ip": who.ip});
        let (state, machine) = if accept {
            let name = body.name.as_deref().unwrap_or(&who.hostname);
            let (machine, name) = machines::add(c, &who, name, at)?;
            detail["name"] = name.into();
            (Phase::Accepted(machine), Some(machine))
        } else {
            (Phase::Denied, None)
        };
        let action = if accept { "pair.accept" } else { "pair.deny" };
        let audit = Audit {
            machine,
            detail,
            ..actor.audit(action)
        };
        db::audit(c, at, audit)?;
        Ok(state)
    });
    // Машина узнаёт об ответе только после фиксации.
    app.pairings
        .settle(id, *done.as_ref().unwrap_or(&Phase::Open));
    let state = done.map_err(|e| ApiError::from(db::DbError::from(e)))?;
    app.events.pairing();
    if let Phase::Accepted(machine) = state {
        app.events.machine(machine);
    }
    Ok(reply(state))
}
