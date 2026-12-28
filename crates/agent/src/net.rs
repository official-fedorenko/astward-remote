//! Сеть: будильник потока соединения, TCP, TLS и WebSocket.

use crate::{endpoint, endpoint::Endpoint, invalid};
use homectl_noise::MAX_MESSAGE;
use homectl_proto::{Transport, DEAD_AFTER_S};
use std::{
    io::{self, Read, Write},
    net::{Ipv4Addr, SocketAddr, TcpStream, ToSocketAddrs, UdpSocket},
    sync::atomic::{AtomicBool, Ordering},
    sync::Arc,
    time::{Duration, Instant},
};
use tungstenite::{protocol::WebSocketConfig, Error as WsError, Message, WebSocket};

/// Будит поток соединения, когда у модуля появился вывод.
/// Сокет, а не канал: только его можно ждать вместе с сокетом сервера.
pub struct Notifier {
    sock: UdpSocket,
    armed: AtomicBool,
}

impl Notifier {
    pub fn new() -> io::Result<Self> {
        let sock = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?;
        sock.connect(sock.local_addr()?)?;
        sock.set_nonblocking(true)?;
        Ok(Self {
            sock,
            armed: AtomicBool::new(false),
        })
    }

    /// Сначала положить событие в очередь, потом будить.
    pub fn wake(&self) {
        if !self.armed.swap(true, Ordering::AcqRel) && self.sock.send(&[1]).is_err() {
            self.armed.store(false, Ordering::Release);
        }
    }

    /// Сон, который прерывает `wake`.
    pub fn sleep(&self, wait: Duration) {
        if poll(&mut [Poll::read(raw(&self.sock))], wait).is_ok() {
            self.clear();
        }
    }

    fn clear(&self) {
        let mut buf = [0; 8];
        while self.sock.recv(&mut buf).is_ok() {}
        self.armed.store(false, Ordering::Release);
    }
}

#[cfg(unix)]
type Raw = std::os::fd::RawFd;
#[cfg(windows)]
type Raw = std::os::windows::io::RawSocket;

#[cfg(unix)]
fn raw(s: &impl std::os::fd::AsRawFd) -> Raw {
    s.as_raw_fd()
}
#[cfg(windows)]
fn raw(s: &impl std::os::windows::io::AsRawSocket) -> Raw {
    s.as_raw_socket()
}

struct Poll {
    sock: Raw,
    write: bool,
    ready: bool,
}

impl Poll {
    fn read(sock: Raw) -> Self {
        Self {
            sock,
            write: false,
            ready: false,
        }
    }
}

fn poll(items: &mut [Poll], wait: Duration) -> io::Result<()> {
    #[cfg(unix)]
    use libc::{pollfd, POLLIN, POLLOUT};
    #[cfg(windows)]
    use windows_sys::Win32::Networking::WinSock::{
        WSAPoll, POLLRDNORM as POLLIN, POLLWRNORM as POLLOUT, WSAPOLLFD as pollfd,
    };
    // Вверх, иначе последняя миллисекунда превращается в холостой цикл.
    let ms = wait.as_nanos().div_ceil(1_000_000).min(60_000) as i32;
    let mut fds: Vec<pollfd> = items
        .iter()
        .map(|i| pollfd {
            fd: i.sock as _,
            events: if i.write { POLLOUT } else { POLLIN },
            revents: 0,
        })
        .collect();
    // SAFETY: указатель и длина относятся к живому вектору.
    #[cfg(unix)]
    let n = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, ms) };
    #[cfg(windows)]
    let n = unsafe { WSAPoll(fds.as_mut_ptr(), fds.len() as _, ms) };
    if n < 0 {
        let e = io::Error::last_os_error();
        return if e.kind() == io::ErrorKind::Interrupted {
            Ok(())
        } else {
            Err(e)
        };
    }
    for (i, f) in items.iter_mut().zip(&fds) {
        i.ready = f.revents != 0;
    }
    Ok(())
}

#[cfg(windows)]
type Tls = native_tls::TlsStream<TcpStream>;
#[cfg(unix)]
type Tls = rustls::StreamOwned<rustls::ClientConnection, TcpStream>;

enum Stream {
    Plain(TcpStream),
    Tls(Box<Tls>),
}

impl Stream {
    fn tcp(&self) -> &TcpStream {
        match self {
            Stream::Plain(s) => s,
            Stream::Tls(s) => s.get_ref(),
        }
    }
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Stream::Plain(s) => s.read(buf),
            Stream::Tls(s) => s.read(buf),
        }
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Stream::Plain(s) => s.write(buf),
            Stream::Tls(s) => s.write(buf),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        match self {
            Stream::Plain(s) => s.flush(),
            Stream::Tls(s) => s.flush(),
        }
    }
}

#[cfg(windows)]
fn start_tls(host: &str, tcp: TcpStream) -> io::Result<Tls> {
    let c = native_tls::TlsConnector::new().map_err(io::Error::other)?;
    c.connect(host, tcp)
        .map_err(|e| io::Error::other(format!("TLS: {e}")))
}

#[cfg(unix)]
fn start_tls(host: &str, tcp: TcpStream) -> io::Result<Tls> {
    let tls = |e: rustls::Error| io::Error::other(format!("TLS: {e}"));
    let roots = rustls::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    // ring выбран ради размера; постквантового обмена в нём нет, но под TLS всё равно лежит Noise.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(tls)?
        .with_root_certificates(roots)
        .with_no_client_auth();
    let name = rustls::pki_types::ServerName::try_from(host.to_owned())
        .map_err(|_| invalid("неверное имя сервера"))?;
    let conn = rustls::ClientConnection::new(Arc::new(config), name).map_err(tls)?;
    let mut s = rustls::StreamOwned::new(conn, tcp);
    // Рукопожатие сразу, чтобы ошибка сертификата не выглядела ошибкой WebSocket.
    while s.conn.is_handshaking() {
        s.conn.complete_io(&mut s.sock)?;
    }
    Ok(s)
}

pub struct WsTransport {
    ws: WebSocket<Stream>,
    notifier: Arc<Notifier>,
}

/// Соединение с одним адресом: TCP, TLS и WebSocket.
pub fn connect(
    ep: &Endpoint,
    notifier: Arc<Notifier>,
    timeout: Duration,
) -> io::Result<WsTransport> {
    let deadline = Instant::now() + timeout;
    let target = ep.target()?;
    let mut addrs: Vec<SocketAddr> = (target.host.as_str(), target.port)
        .to_socket_addrs()?
        .collect();
    if !target.tls {
        addrs.retain(|a| endpoint::is_local(a.ip()));
        if addrs.is_empty() {
            return Err(invalid("ws:// разрешён только для частных адресов"));
        }
    }
    let mut last = invalid("у имени нет адресов");
    for addr in addrs {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        match TcpStream::connect_timeout(&addr, left.min(Duration::from_secs(5))) {
            Ok(tcp) => return upgrade(ep, target.tls, &target.host, tcp, notifier, timeout),
            Err(e) => last = e,
        }
    }
    Err(last)
}

fn upgrade(
    ep: &Endpoint,
    tls: bool,
    host: &str,
    tcp: TcpStream,
    notifier: Arc<Notifier>,
    timeout: Duration,
) -> io::Result<WsTransport> {
    tcp.set_nodelay(true)?;
    tcp.set_read_timeout(Some(timeout))?;
    tcp.set_write_timeout(Some(timeout))?;
    let stream = if tls {
        Stream::Tls(Box::new(start_tls(host, tcp)?))
    } else {
        Stream::Plain(tcp)
    };
    let config = WebSocketConfig::default()
        .max_message_size(Some(MAX_MESSAGE))
        .max_frame_size(Some(MAX_MESSAGE));
    let (ws, _) = tungstenite::client::client_with_config(ep.url.as_str(), stream, Some(config))
        .map_err(|e| match e {
            tungstenite::HandshakeError::Failure(e) => ws_error(e),
            tungstenite::HandshakeError::Interrupted(_) => io::ErrorKind::TimedOut.into(),
        })?;
    ws.get_ref().tcp().set_nonblocking(true)?;
    Ok(WsTransport { ws, notifier })
}

fn ws_error(e: WsError) -> io::Error {
    match e {
        WsError::Io(e) => e,
        e => io::Error::other(format!("WebSocket: {e}")),
    }
}

impl WsTransport {
    fn sock(&self) -> Raw {
        raw(self.ws.get_ref().tcp())
    }

    fn read_ready(&mut self) -> io::Result<Option<Vec<u8>>> {
        loop {
            match self.ws.read() {
                Ok(Message::Binary(b)) => return Ok(Some(b.into())),
                Ok(Message::Ping(_) | Message::Pong(_)) => {}
                Ok(_) => return Err(io::ErrorKind::ConnectionAborted.into()),
                Err(e) => {
                    let e = ws_error(e);
                    return match e.kind() {
                        io::ErrorKind::WouldBlock => Ok(None),
                        io::ErrorKind::Interrupted => continue,
                        _ => Err(e),
                    };
                }
            }
        }
    }
}

impl Transport for WsTransport {
    fn send(&mut self, msg: &[u8]) -> io::Result<()> {
        let deadline = Instant::now() + Duration::from_secs(DEAD_AFTER_S);
        let mut result = self.ws.write(Message::binary(msg.to_vec()));
        loop {
            // Сообщение уже в буфере WebSocket, дальше его надо только дописать.
            match result.map_err(ws_error) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return Err(io::ErrorKind::TimedOut.into());
                    }
                    let mut p = Poll::read(self.sock());
                    p.write = true;
                    poll(&mut [p], left)?;
                }
                Err(e) => return Err(e),
            }
            result = self.ws.flush();
            if result.is_ok() {
                return Ok(());
            }
        }
    }

    /// Возвращает `None` раньше срока, если разбудил `Notifier`.
    fn recv(&mut self, wait: Duration) -> io::Result<Option<Vec<u8>>> {
        let deadline = Instant::now() + wait;
        loop {
            // Сначала чтение: расшифрованные TLS данные в poll не видны.
            if let Some(m) = self.read_ready()? {
                return Ok(Some(m));
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(None);
            }
            let mut p = [
                Poll::read(self.sock()),
                Poll::read(raw(&self.notifier.sock)),
            ];
            poll(&mut p, left)?;
            if p[1].ready {
                self.notifier.clear();
                return self.read_ready();
            }
        }
    }

    fn close(&mut self) {
        let _ = self.ws.close(None);
        let _ = self.ws.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notifier_interrupts_sleep_once() {
        let n = Arc::new(Notifier::new().unwrap());
        n.wake();
        n.wake();
        let t = Instant::now();
        n.sleep(Duration::from_secs(5));
        assert!(t.elapsed() < Duration::from_secs(2));
        let t = Instant::now();
        n.sleep(Duration::from_millis(50));
        assert!(t.elapsed() >= Duration::from_millis(40));
        let m = n.clone();
        std::thread::spawn(move || m.wake());
        let t = Instant::now();
        n.sleep(Duration::from_secs(5));
        assert!(t.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn plain_ws_to_public_address_is_refused() {
        let ep = Endpoint {
            url: "ws://8.8.8.8/agent".into(),
            key: String::new(),
            priority: 0,
        };
        let n = Arc::new(Notifier::new().unwrap());
        let e = connect(&ep, n, Duration::from_secs(1)).err().unwrap();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
    }
}
