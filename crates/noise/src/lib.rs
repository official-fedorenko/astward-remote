//! Noise IK без ввода-вывода: одинаков для агента (потоки) и сервера (tokio).

use homectl_proto::{frame::MAX_PLAINTEXT, NOISE_PATTERN, NOISE_PROLOGUE};
use snow::{Builder, HandshakeState, TransportState};
use std::fmt;

const TAG: usize = 16;
pub const MAX_MESSAGE: usize = MAX_PLAINTEXT + TAG;

/// Подробности ошибки намеренно не раскрываются: наружу важен только факт отказа.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NoiseError;

impl fmt::Display for NoiseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("noise error")
    }
}

impl std::error::Error for NoiseError {}

impl From<snow::Error> for NoiseError {
    fn from(_: snow::Error) -> Self {
        NoiseError
    }
}

pub struct Keypair {
    pub private: [u8; 32],
    pub public: [u8; 32],
}

fn builder<'a>() -> Result<Builder<'a>, NoiseError> {
    Ok(Builder::new(NOISE_PATTERN.parse()?).prologue(NOISE_PROLOGUE)?)
}

pub fn generate_keypair() -> Result<Keypair, NoiseError> {
    let pair = builder()?.generate_keypair()?;
    Ok(Keypair {
        private: pair.private.try_into().map_err(|_| NoiseError)?,
        public: pair.public.try_into().map_err(|_| NoiseError)?,
    })
}

/// Сторона агента: `start` даёт первое сообщение, `finish` принимает ответ.
pub struct Initiator(HandshakeState);

impl Initiator {
    pub fn start(private: &[u8; 32], server: &[u8; 32]) -> Result<(Self, Vec<u8>), NoiseError> {
        let mut state = builder()?
            .local_private_key(private)?
            .remote_public_key(server)?
            .build_initiator()?;
        let mut out = vec![0; 256];
        let n = state.write_message(&[], &mut out)?;
        out.truncate(n);
        Ok((Self(state), out))
    }

    pub fn finish(mut self, reply: &[u8]) -> Result<Session, NoiseError> {
        read_empty(&mut self.0, reply)?;
        Ok(Session(self.0.into_transport_mode()?))
    }
}

/// Сторона сервера: ключ агента, ответ и готовая сессия.
/// Первое сообщение IK можно повторить: `peer` доказан только после первого удачного `decrypt`.
pub struct Accepted {
    pub peer: [u8; 32],
    pub reply: Vec<u8>,
    pub session: Session,
}

pub fn accept(private: &[u8; 32], first: &[u8]) -> Result<Accepted, NoiseError> {
    let mut state = builder()?.local_private_key(private)?.build_responder()?;
    read_empty(&mut state, first)?;
    let peer = state
        .get_remote_static()
        .and_then(|k| k.try_into().ok())
        .ok_or(NoiseError)?;
    let mut reply = vec![0; 256];
    let n = state.write_message(&[], &mut reply)?;
    reply.truncate(n);
    Ok(Accepted {
        peer,
        reply,
        session: Session(state.into_transport_mode()?),
    })
}

fn read_empty(state: &mut HandshakeState, msg: &[u8]) -> Result<(), NoiseError> {
    let mut buf = [0u8; 256];
    if msg.len() > buf.len() || state.read_message(msg, &mut buf)? != 0 {
        return Err(NoiseError);
    }
    Ok(())
}

pub struct Session(TransportState);

impl Session {
    pub fn encrypt(&mut self, plain: &[u8]) -> Result<Vec<u8>, NoiseError> {
        if plain.len() > MAX_PLAINTEXT {
            return Err(NoiseError);
        }
        let mut out = vec![0; plain.len() + TAG];
        let n = self.0.write_message(plain, &mut out)?;
        out.truncate(n);
        Ok(out)
    }

    pub fn decrypt(&mut self, wire: &[u8]) -> Result<Vec<u8>, NoiseError> {
        if wire.len() > MAX_MESSAGE {
            return Err(NoiseError);
        }
        let mut out = vec![0; wire.len()];
        let n = self.0.read_message(wire, &mut out)?;
        out.truncate(n);
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair() -> (Session, Session, [u8; 32], [u8; 32]) {
        let (server, agent) = (generate_keypair().unwrap(), generate_keypair().unwrap());
        let (init, first) = Initiator::start(&agent.private, &server.public).unwrap();
        let accepted = accept(&server.private, &first).unwrap();
        let session = init.finish(&accepted.reply).unwrap();
        (session, accepted.session, accepted.peer, agent.public)
    }

    #[test]
    fn both_directions_and_peer_identity() {
        let (mut agent, mut server, peer, public) = pair();
        assert_eq!(peer, public);
        let wire = agent.encrypt(&vec![7; MAX_PLAINTEXT]).unwrap();
        assert_eq!(wire.len(), 65535);
        assert_eq!(server.decrypt(&wire).unwrap(), vec![7; MAX_PLAINTEXT]);
        let wire = server.encrypt(b"pong").unwrap();
        assert_eq!(agent.decrypt(&wire).unwrap(), b"pong");
        assert!(agent.encrypt(&vec![0; MAX_PLAINTEXT + 1]).is_err());
    }

    #[test]
    fn rejects_wrong_server_key_tampering_and_replay() {
        let (real, fake) = (generate_keypair().unwrap(), generate_keypair().unwrap());
        let agent = generate_keypair().unwrap();
        let (_, first) = Initiator::start(&agent.private, &fake.public).unwrap();
        assert!(accept(&real.private, &first).is_err());

        let (mut agent, mut server, ..) = pair();
        let good = agent.encrypt(b"x").unwrap();
        let mut bad = good.clone();
        bad[0] ^= 1;
        assert!(server.decrypt(&bad).is_err());
        assert_eq!(server.decrypt(&good).unwrap(), b"x");
        assert!(server.decrypt(&good).is_err());
    }
}
