//! Открытый текст одного сообщения Noise.

/// 65535 минус 16 байт аутентификатора Noise.
pub const MAX_PLAINTEXT: usize = 65519;
pub const MAX_CHUNK: usize = 32 * 1024;

const T_CONTROL: u8 = 0x01;
const T_DATA: u8 = 0x02;
const DATA_HEADER: usize = 1 + 8 + 1;

pub const STREAM_STDIN: u8 = 0;
pub const STREAM_STDOUT: u8 = 1;
pub const STREAM_STDERR: u8 = 2;
pub const STREAM_RESULT: u8 = 3;

/// Id назначает сервер: 1..AGENT_ID_BASE. Агент: AGENT_ID_BASE..ID_LIMIT.
pub const AGENT_ID_BASE: u64 = 1 << 52;
pub const ID_LIMIT: u64 = 1 << 53;

#[derive(Debug, PartialEq, Eq)]
pub enum Frame<'a> {
    Control(&'a [u8]),
    Data {
        id: u64,
        stream: u8,
        bytes: &'a [u8],
    },
}

#[derive(Debug, PartialEq, Eq)]
pub enum FrameError {
    Empty,
    UnknownType(u8),
    Truncated,
    TooLarge,
    BadId,
}

impl<'a> Frame<'a> {
    pub fn encode(&self) -> Result<Vec<u8>, FrameError> {
        match *self {
            Frame::Control(json) => {
                if json.len() + 1 > MAX_PLAINTEXT {
                    return Err(FrameError::TooLarge);
                }
                let mut out = Vec::with_capacity(json.len() + 1);
                out.push(T_CONTROL);
                out.extend_from_slice(json);
                Ok(out)
            }
            Frame::Data { id, stream, bytes } => {
                check_id(id)?;
                if bytes.len() > MAX_CHUNK {
                    return Err(FrameError::TooLarge);
                }
                let mut out = Vec::with_capacity(DATA_HEADER + bytes.len());
                out.push(T_DATA);
                out.extend_from_slice(&id.to_le_bytes());
                out.push(stream);
                out.extend_from_slice(bytes);
                Ok(out)
            }
        }
    }

    pub fn decode(buf: &'a [u8]) -> Result<Self, FrameError> {
        if buf.len() > MAX_PLAINTEXT {
            return Err(FrameError::TooLarge);
        }
        match buf.first() {
            None => Err(FrameError::Empty),
            Some(&T_CONTROL) => Ok(Frame::Control(&buf[1..])),
            Some(&T_DATA) => {
                if buf.len() < DATA_HEADER {
                    return Err(FrameError::Truncated);
                }
                let mut raw = [0u8; 8];
                raw.copy_from_slice(&buf[1..9]);
                let id = u64::from_le_bytes(raw);
                check_id(id)?;
                let bytes = &buf[DATA_HEADER..];
                if bytes.len() > MAX_CHUNK {
                    return Err(FrameError::TooLarge);
                }
                Ok(Frame::Data {
                    id,
                    stream: buf[9],
                    bytes,
                })
            }
            Some(&other) => Err(FrameError::UnknownType(other)),
        }
    }
}

fn check_id(id: u64) -> Result<(), FrameError> {
    if id == 0 || id >= ID_LIMIT {
        Err(FrameError::BadId)
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_roundtrip() {
        let frame = Frame::Data {
            id: 42,
            stream: STREAM_STDOUT,
            bytes: b"hi",
        };
        let wire = frame.encode().unwrap();
        assert_eq!(wire, [2, 42, 0, 0, 0, 0, 0, 0, 0, 1, b'h', b'i']);
        assert_eq!(Frame::decode(&wire).unwrap(), frame);
    }

    #[test]
    fn rejects_bad_input() {
        assert_eq!(Frame::decode(&[]), Err(FrameError::Empty));
        assert_eq!(Frame::decode(&[9]), Err(FrameError::UnknownType(9)));
        assert_eq!(Frame::decode(&[2, 1]), Err(FrameError::Truncated));
        assert_eq!(
            Frame::decode(&[2, 0, 0, 0, 0, 0, 0, 0, 0, 1]),
            Err(FrameError::BadId)
        );
        let big = vec![0; MAX_CHUNK + 1];
        let frame = Frame::Data {
            id: 1,
            stream: 0,
            bytes: &big,
        };
        assert_eq!(frame.encode(), Err(FrameError::TooLarge));
    }
}
