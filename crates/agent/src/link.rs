//! Зашифрованный канал с сервером: Noise, кадры и `hello`.

use crate::{invalid, runner::Stopper};
use homectl_noise::{Initiator, Session};
use homectl_proto::{
    msg::{ErrorMsg, Hello, Pair, Reject, Seq, Welcome},
    Control, Frame, ParseError, Transport, DEAD_AFTER_S, HEARTBEAT_MIN_S, PROTO_MAX, PROTO_MIN,
};
use std::{
    io,
    time::{Duration, Instant},
};

pub struct Link {
    transport: Box<dyn Transport>,
    session: Session,
}

pub enum Greeting {
    Welcome(Welcome),
    Reject(Reject),
    /// Заявка ждёт владельца, решение даст `decision`.
    Pair(Pair),
}

impl Link {
    pub fn handshake(
        mut transport: Box<dyn Transport>,
        private: &[u8; 32],
        server: &[u8; 32],
        timeout: Duration,
    ) -> io::Result<Self> {
        let deadline = Instant::now() + timeout;
        let (init, first) = Initiator::start(private, server).map_err(io::Error::other)?;
        transport.send(&first)?;
        let reply = loop {
            if let Some(m) = transport.recv(left(deadline)?)? {
                break m;
            }
        };
        let session = init
            .finish(&reply)
            .map_err(|_| invalid("сервер не подтвердил свой ключ"))?;
        Ok(Self { transport, session })
    }

    pub fn greet(&mut self, hello: Hello, timeout: Duration) -> io::Result<Greeting> {
        let deadline = Instant::now() + timeout;
        self.control(&Control::Hello(hello))?;
        loop {
            let Some(plain) = self.recv(left(deadline)?)? else {
                continue;
            };
            if let Some(g) = self.greeting(&plain)? {
                return Ok(g);
            }
        }
    }

    /// Ждёт, пока владелец решит, принять ли машину. Срок заявки считает сервер.
    pub fn decision(&mut self, stop: &Stopper) -> io::Result<Greeting> {
        let mut last_rx = Instant::now();
        let mut ping_at = last_rx;
        let mut seq = 0;
        loop {
            if stop.is_set() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let now = Instant::now();
            let dead_at = last_rx + Duration::from_secs(DEAD_AFTER_S);
            if now >= dead_at {
                return Err(io::ErrorKind::TimedOut.into());
            }
            if now >= ping_at {
                seq += 1;
                self.control(&Control::Ping(Seq { seq }))?;
                ping_at = now + Duration::from_secs(HEARTBEAT_MIN_S);
            }
            let Some(plain) = self.recv(ping_at.min(dead_at) - now)? else {
                continue;
            };
            last_rx = Instant::now();
            if let Some(g) = self.greeting(&plain)? {
                return Ok(g);
            }
        }
    }

    fn greeting(&mut self, plain: &[u8]) -> io::Result<Option<Greeting>> {
        let g = match self.parse(plain)? {
            Some(Message::Control(Control::Welcome(w))) => {
                if !(PROTO_MIN..=PROTO_MAX).contains(&w.proto) {
                    return Err(invalid("сервер выбрал неизвестную версию"));
                }
                Greeting::Welcome(w)
            }
            Some(Message::Control(Control::Reject(r))) => Greeting::Reject(r),
            Some(Message::Control(Control::Pair(p))) => Greeting::Pair(p),
            Some(Message::Control(Control::Ping(s))) => {
                self.control(&Control::Pong(s))?;
                return Ok(None);
            }
            Some(Message::Control(Control::Pong(_))) | None => return Ok(None),
            Some(_) => return Err(invalid("вместо welcome пришло другое сообщение")),
        };
        Ok(Some(g))
    }

    /// `InvalidInput`: сообщение не помещается в кадр, соединение цело.
    pub fn control(&mut self, msg: &Control) -> io::Result<()> {
        let json = msg.to_json()?;
        let frame = Frame::Control(&json)
            .encode()
            .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
        self.send(&frame)
    }

    pub fn data(&mut self, id: u64, stream: u8, bytes: &[u8]) -> io::Result<()> {
        let frame = Frame::Data { id, stream, bytes }
            .encode()
            .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
        self.send(&frame)
    }

    pub fn error(&mut self, code: &str, reference: &str) -> io::Result<()> {
        let mut end = reference.len().min(64);
        while !reference.is_char_boundary(end) {
            end -= 1;
        }
        self.control(&Control::Error(ErrorMsg {
            code: code.into(),
            reference: reference[..end].into(),
        }))
    }

    fn send(&mut self, frame: &[u8]) -> io::Result<()> {
        let wire = self.session.encrypt(frame).map_err(io::Error::other)?;
        self.transport.send(&wire)
    }

    /// Расшифрованный кадр; разбирает его `parse`.
    pub fn recv(&mut self, wait: Duration) -> io::Result<Option<Vec<u8>>> {
        match self.transport.recv(wait)? {
            Some(wire) => match self.session.decrypt(&wire) {
                Ok(plain) => Ok(Some(plain)),
                Err(_) => Err(invalid("сообщение не расшифровано")),
            },
            None => Ok(None),
        }
    }

    /// На незнакомый `t` отвечает сам и даёт `None`. Остальные ошибки рвут соединение.
    pub fn parse<'a>(&mut self, plain: &'a [u8]) -> io::Result<Option<Message<'a>>> {
        match Frame::decode(plain) {
            Ok(Frame::Control(json)) => match Control::parse(json) {
                Ok(c) => Ok(Some(Message::Control(c))),
                Err(ParseError::UnknownType(t)) => {
                    self.error("unknown_type", &t)?;
                    Ok(None)
                }
                Err(ParseError::Invalid(_)) => Err(invalid("неверное сообщение")),
            },
            Ok(Frame::Data { bytes: [], .. }) => Err(invalid("пустой кадр данных")),
            Ok(Frame::Data { id, stream, bytes }) => Ok(Some(Message::Data { id, stream, bytes })),
            Err(_) => Err(invalid("неверный кадр")),
        }
    }

    pub fn close(&mut self) {
        self.transport.close();
    }
}

pub enum Message<'a> {
    Control(Control),
    Data {
        id: u64,
        stream: u8,
        bytes: &'a [u8],
    },
}

fn left(deadline: Instant) -> io::Result<Duration> {
    let d = deadline.saturating_duration_since(Instant::now());
    if d.is_zero() {
        return Err(io::ErrorKind::TimedOut.into());
    }
    Ok(d)
}
