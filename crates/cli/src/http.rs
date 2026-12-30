//! Маленький клиент HTTP/1.1 с TLS: одно соединение, без перенаправлений и сжатия.

use crate::{config::Config, note, show, Failure, Res, EXIT_DENIED, EXIT_FAILED};
use serde_json::Value;
use std::{
    io::{self, BufRead, BufReader, Read, Write},
    net::{SocketAddr, TcpStream, ToSocketAddrs},
    thread::sleep,
    time::{Duration, Instant},
};

const CONNECT: Duration = Duration::from_secs(10);
const IDLE: Duration = Duration::from_secs(60);
/// Сколько ждать возвращения связи, прежде чем сдаться.
const PATIENCE: Duration = Duration::from_secs(60);
/// Вывод до 1 МиБ на поток, в JSON один байт занимает до шести символов.
const MAX_JSON: u64 = 32 * 1024 * 1024;
const MAX_HEAD: u64 = 64 * 1024;

#[cfg(windows)]
type Tls = native_tls::TlsStream<TcpStream>;
#[cfg(unix)]
type Tls = rustls::StreamOwned<rustls::ClientConnection, TcpStream>;

trait Duplex: Read + Write {}
impl<T: Read + Write> Duplex for T {}

pub struct Target {
    tls: bool,
    host: String,
    port: u16,
}

impl Target {
    pub fn parse(url: &str) -> Res<Self> {
        let bad = || Failure::new("bad_url", "адрес: https://имя[:порт] без пути");
        let (tls, rest) = if let Some(r) = url.strip_prefix("https://") {
            (true, r)
        } else if let Some(r) = url.strip_prefix("http://") {
            (false, r)
        } else {
            return Err(bad());
        };
        let rest = rest.strip_suffix('/').unwrap_or(rest);
        let (host, port) = match rest.strip_prefix('[') {
            Some(r) => {
                let (host, tail) = r.split_once(']').ok_or_else(bad)?;
                host.parse::<std::net::Ipv6Addr>().map_err(|_| bad())?;
                let port = match tail {
                    "" => None,
                    t => Some(t.strip_prefix(':').ok_or_else(bad)?),
                };
                (host, port)
            }
            None => match rest.split_once(':') {
                Some((h, p)) => (h, Some(p)),
                None => (rest, None),
            },
        };
        let named = host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':'));
        if host.is_empty() || !named {
            return Err(bad());
        }
        let port = match port {
            None if tls => 443,
            None => 80,
            Some(p) => p.parse().map_err(|_| bad())?,
        };
        Ok(Self {
            tls,
            host: host.to_owned(),
            port,
        })
    }

    fn header(&self) -> String {
        let host = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        if self.port == if self.tls { 443 } else { 80 } {
            host
        } else {
            format!("{host}:{}", self.port)
        }
    }
}

/// Почему ответа нет.
#[derive(Debug)]
pub enum Lost {
    /// Запрос точно не дошёл.
    NotSent(String),
    /// Соединение оборвалось: сервер мог успеть выполнить запрос.
    Unknown(String),
    /// Повтор не поможет: полученное не записать или оно слишком большое.
    Local(String),
}

impl From<Lost> for Failure {
    fn from(e: Lost) -> Self {
        match e {
            Lost::NotSent(t) | Lost::Unknown(t) => Failure::new("network", t),
            Lost::Local(t) => Failure::new("local_file", t),
        }
    }
}

fn unknown(e: io::Error) -> Lost {
    let text = match e.kind() {
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => "сервер не ответил вовремя".into(),
        _ => format!("связь с сервером оборвалась: {e}"),
    };
    Lost::Unknown(text)
}

fn garbage(what: &str) -> Lost {
    Lost::Unknown(format!("непонятный ответ сервера: {what}"))
}

pub struct Reply {
    pub status: u16,
    pub body: Vec<u8>,
}

impl Reply {
    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }

    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }

    /// Так отвечает прокси, пока сервер перезапускается.
    pub fn temporary(&self) -> bool {
        matches!(self.status, 502..=504)
    }

    pub fn failure(&self) -> Failure {
        let v = self.json();
        let error = &v["error"];
        let unnamed = match self.status {
            401 => "unauthorized",
            _ => "http",
        };
        let code = show::clean(error["code"].as_str().unwrap_or(unnamed));
        let message = match (self.status, error["message"].as_str()) {
            (401, _) => "токен не принят: создайте новый в панели и выполните homectl login".into(),
            (_, Some(m)) => format!("{} ({code})", show::clean(m)),
            (n @ 300..=399, None) => format!("HTTP {n}: сервер перенаправляет, проверьте адрес"),
            (n, None) => format!("HTTP {n}"),
        };
        Failure {
            exit: if self.status == 403 {
                EXIT_DENIED
            } else {
                EXIT_FAILED
            },
            code,
            message,
        }
    }

    pub fn into_json(self) -> Res<Value> {
        if !self.ok() {
            return Err(self.failure());
        }
        serde_json::from_slice(&self.body)
            .map_err(|_| Failure::new("bad_reply", "ответ сервера не JSON"))
    }
}

pub struct Request<'a> {
    pub method: &'a str,
    /// Путь после `/api/v1`, уже закодированный.
    pub path: &'a str,
    pub kind: Option<&'a str>,
    pub range: Option<String>,
    pub body: &'a [u8],
}

impl<'a> Request<'a> {
    pub fn new(method: &'a str, path: &'a str) -> Self {
        Self {
            method,
            path,
            kind: None,
            range: None,
            body: &[],
        }
    }
}

#[derive(Debug)]
struct Head {
    status: u16,
    length: Option<u64>,
    chunked: bool,
    close: bool,
}

pub struct Client {
    target: Target,
    token: String,
    conn: Option<BufReader<Box<dyn Duplex>>>,
}

type Take<'a> = &'a mut dyn FnMut(u16, &[u8]) -> io::Result<()>;

impl Client {
    /// Без токена: для обмена кода.
    pub fn anonymous(url: &str) -> Res<Self> {
        Self::new(Config {
            url: url.to_owned(),
            token: String::new(),
        })
    }

    pub fn new(config: Config) -> Res<Self> {
        Ok(Self {
            target: Target::parse(&config.url)?,
            token: config.token,
            conn: None,
        })
    }

    pub fn get(&mut self, path: &str) -> Res<Value> {
        self.send(&Request::new("GET", path))?.into_json()
    }

    pub fn delete(&mut self, path: &str) -> Res<Value> {
        self.send(&Request::new("DELETE", path))?.into_json()
    }

    /// `GET`, который переживает обрыв связи и перезапуск сервера.
    pub fn get_patiently(&mut self, path: &str) -> Res<Value> {
        let mut retry = Retry::new();
        loop {
            match self.send(&Request::new("GET", path)) {
                Ok(r) if r.temporary() => retry.pause(r.failure())?,
                Ok(r) => return r.into_json(),
                Err(e) => retry.pause(e.into())?,
            }
        }
    }

    pub fn send(&mut self, request: &Request) -> Result<Reply, Lost> {
        // Простоявшее соединение сервер мог закрыть. Повтор безопасен для всех запросов:
        // создание задачи различается по `request_id`.
        let reused = self.conn.is_some();
        match self.send_once(request) {
            Err(Lost::Unknown(_)) if reused => self.send_once(request),
            r => r,
        }
    }

    fn send_once(&mut self, request: &Request) -> Result<Reply, Lost> {
        let mut body = Vec::new();
        let status = self.fetch(request, MAX_JSON, &mut |_, part| {
            body.extend_from_slice(part);
            Ok(())
        })?;
        Ok(Reply { status, body })
    }

    /// Успешный ответ уходит в `sink`; ошибка возвращается обычным ответом.
    pub fn download(
        &mut self,
        path: &str,
        sink: &mut dyn Write,
        limit: u64,
    ) -> Result<Reply, Lost> {
        let mut body = Vec::new();
        // Страница ошибки может оказаться длиннее самого файла.
        let limit = limit.max(MAX_HEAD);
        let status = self.fetch(&Request::new("GET", path), limit, &mut |status, part| {
            if status == 200 {
                return sink.write_all(part);
            }
            body.extend_from_slice(part);
            Ok(())
        })?;
        Ok(Reply { status, body })
    }

    fn fetch(&mut self, request: &Request, limit: u64, take: Take) -> Result<u16, Lost> {
        let mut conn = match self.conn.take() {
            Some(c) => c,
            None => BufReader::new(connect(&self.target)?),
        };
        let sent = write_request(conn.get_mut(), &self.target, &self.token, request);
        // Сервер мог отказать, не дочитав тело: тогда ответ важнее ошибки записи.
        let head = match (read_head(&mut conn), sent) {
            (Ok(h), _) => h,
            (Err(_), Err(e)) => return Err(unknown(e)),
            (Err(e), Ok(())) => return Err(e),
        };
        read_body(&mut conn, &head, limit, take)?;
        if !head.close {
            self.conn = Some(conn);
        }
        Ok(head.status)
    }
}

/// Паузы между попытками с общим пределом времени.
pub struct Retry {
    since: Option<Instant>,
    pause: Duration,
}

impl Retry {
    pub fn new() -> Self {
        Self {
            since: None,
            pause: Duration::from_millis(200),
        }
    }

    /// Ждёт перед новой попыткой или возвращает причину, если терпение кончилось.
    pub fn pause(&mut self, reason: Failure) -> Res<()> {
        if reason.code == "local_file" {
            return Err(reason);
        }
        let since = *self.since.get_or_insert_with(|| {
            note(&format!("{}; пробую ещё", reason.message));
            Instant::now()
        });
        if since.elapsed() > PATIENCE {
            return Err(reason);
        }
        sleep(self.pause);
        self.pause = (self.pause * 2).min(Duration::from_secs(5));
        Ok(())
    }
}

fn connect(target: &Target) -> Result<Box<dyn Duplex>, Lost> {
    let fail = |e: io::Error| Lost::NotSent(format!("нет связи с {}: {e}", target.host));
    let mut addrs: Vec<SocketAddr> = (target.host.as_str(), target.port)
        .to_socket_addrs()
        .map_err(fail)?
        .collect();
    if !target.tls {
        // Токен без шифрования не должен выходить за пределы этого компьютера.
        addrs.retain(|a| a.ip().is_loopback());
        if addrs.is_empty() {
            return Err(Lost::NotSent(
                "http:// разрешён только для этого компьютера, нужен https://".into(),
            ));
        }
    }
    let mut last = io::Error::other("у имени нет адресов");
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, CONNECT) {
            Ok(tcp) => return prepare(target, tcp).map_err(fail),
            Err(e) => last = e,
        }
    }
    Err(fail(last))
}

fn prepare(target: &Target, tcp: TcpStream) -> io::Result<Box<dyn Duplex>> {
    tcp.set_nodelay(true)?;
    tcp.set_read_timeout(Some(IDLE))?;
    tcp.set_write_timeout(Some(IDLE))?;
    if target.tls {
        Ok(Box::new(start_tls(&target.host, tcp)?))
    } else {
        Ok(Box::new(tcp))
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
    use std::sync::Arc;
    let tls = |e: rustls::Error| io::Error::other(format!("TLS: {e}"));
    let roots = rustls::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    // Как у агента: ring выбран ради размера.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(tls)?
        .with_root_certificates(roots)
        .with_no_client_auth();
    let name = rustls::pki_types::ServerName::try_from(host.to_owned())
        .map_err(|_| io::Error::other("неверное имя сервера"))?;
    let conn = rustls::ClientConnection::new(Arc::new(config), name).map_err(tls)?;
    let mut s = rustls::StreamOwned::new(conn, tcp);
    // Рукопожатие сразу: ошибка сертификата означает, что запрос не ушёл.
    while s.conn.is_handshaking() {
        s.conn.complete_io(&mut s.sock)?;
    }
    Ok(s)
}

fn write_request(
    out: &mut dyn Duplex,
    target: &Target,
    token: &str,
    r: &Request,
) -> io::Result<()> {
    let mut head = format!(
        "{} /api/v1{} HTTP/1.1\r\nHost: {}\r\n\
         User-Agent: homectl/{}\r\nAccept: */*\r\n",
        r.method,
        r.path,
        target.header(),
        env!("CARGO_PKG_VERSION")
    );
    if !token.is_empty() {
        head += &format!("Authorization: Bearer {token}\r\n");
    }
    if let Some(kind) = r.kind {
        head += &format!("Content-Type: {kind}\r\n");
    }
    if let Some(range) = &r.range {
        head += &format!("Content-Range: {range}\r\n");
    }
    if r.method != "GET" {
        head += &format!("Content-Length: {}\r\n", r.body.len());
    }
    head += "\r\n";
    out.write_all(head.as_bytes())?;
    out.write_all(r.body)?;
    out.flush()
}

/// Строка без перевода; `left` ограничивает весь заголовок вместе.
fn read_line(r: &mut impl BufRead, left: &mut u64) -> Result<String, Lost> {
    let mut line = Vec::new();
    let mut part = r.take(*left);
    let n = part.read_until(b'\n', &mut line).map_err(unknown)?;
    *left -= n as u64;
    if line.pop() != Some(b'\n') {
        return Err(if *left == 0 {
            garbage("слишком длинный заголовок")
        } else {
            unknown(io::ErrorKind::UnexpectedEof.into())
        });
    }
    if line.last() == Some(&b'\r') {
        line.pop();
    }
    String::from_utf8(line).map_err(|_| garbage("заголовок не текст"))
}

fn read_head(r: &mut impl BufRead) -> Result<Head, Lost> {
    loop {
        let mut left = MAX_HEAD;
        let line = read_line(r, &mut left)?;
        let mut parts = line.splitn(3, ' ');
        let version = parts.next().unwrap_or_default();
        let status = parts.next().and_then(|s| s.parse().ok());
        let (true, Some(status @ 100..=599)) = (version.starts_with("HTTP/1."), status) else {
            return Err(garbage("это не HTTP"));
        };
        let mut head = Head {
            status,
            length: None,
            chunked: false,
            close: version == "HTTP/1.0",
        };
        loop {
            let line = read_line(r, &mut left)?;
            if line.is_empty() {
                break;
            }
            let (name, value) = line.split_once(':').ok_or_else(|| garbage("заголовок"))?;
            let value = value.trim().to_ascii_lowercase();
            match name.to_ascii_lowercase().as_str() {
                "content-length" => {
                    let n = value.parse().map_err(|_| garbage("Content-Length"))?;
                    if head.length.replace(n).is_some_and(|old| old != n) {
                        return Err(garbage("два Content-Length"));
                    }
                }
                "transfer-encoding" if value == "chunked" => head.chunked = true,
                "transfer-encoding" => return Err(garbage("Transfer-Encoding")),
                "connection" if value.contains("close") => head.close = true,
                _ => {}
            }
        }
        // 1xx предваряет настоящий ответ.
        if status >= 200 {
            return Ok(head);
        }
    }
}

fn read_body(r: &mut impl BufRead, head: &Head, limit: u64, take: Take) -> Result<(), Lost> {
    let mut room = limit;
    let mut take = |part: &[u8]| take(head.status, part);
    if head.status == 204 || head.status == 304 {
        return Ok(());
    }
    if !head.chunked {
        // Тело «до закрытия» не отличить от оборванного, поэтому оно не принимается.
        let length = head.length.ok_or_else(|| garbage("нет длины"))?;
        return copy(r, length, &mut room, &mut take);
    }
    loop {
        let line = read_line(r, &mut 1024)?;
        let size = line.split(';').next().unwrap_or_default().trim();
        let size = u64::from_str_radix(size, 16).map_err(|_| garbage("размер куска"))?;
        if size == 0 {
            // Хвостовые заголовки до пустой строки.
            let mut left = MAX_HEAD;
            while !read_line(r, &mut left)?.is_empty() {}
            return Ok(());
        }
        copy(r, size, &mut room, &mut take)?;
        if !read_line(r, &mut 2)?.is_empty() {
            return Err(garbage("граница куска"));
        }
    }
}

fn copy(
    r: &mut impl BufRead,
    mut size: u64,
    room: &mut u64,
    take: &mut dyn FnMut(&[u8]) -> io::Result<()>,
) -> Result<(), Lost> {
    if size > *room {
        return Err(Lost::Local("ответ сервера больше допустимого".into()));
    }
    *room -= size;
    while size > 0 {
        let buf = match r.fill_buf() {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(unknown(e)),
        };
        if buf.is_empty() {
            return Err(unknown(io::ErrorKind::UnexpectedEof.into()));
        }
        let n = (buf.len() as u64).min(size) as usize;
        take(&buf[..n]).map_err(|e| Lost::Local(format!("файл не записан: {e}")))?;
        r.consume(n);
        size -= n as u64;
    }
    Ok(())
}

/// Одна часть пути: кодируется всё, кроме безопасных символов.
pub fn encode(part: &str) -> String {
    let mut out = String::new();
    for b in part.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out += &format!("%{b:02X}");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(mut text: &[u8], limit: u64) -> Result<(u16, Vec<u8>, bool), Lost> {
        let head = read_head(&mut text)?;
        let mut body = Vec::new();
        read_body(&mut text, &head, limit, &mut |_, p| {
            body.extend_from_slice(p);
            Ok(())
        })?;
        Ok((head.status, body, head.close))
    }

    #[test]
    fn replies() {
        let r = parse(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nhiX", 9);
        assert_eq!(r.unwrap(), (200, b"hi".to_vec(), false));
        let r = parse(
            b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 404 No\r\ntransfer-encoding: Chunked\r\n\
              Connection: close\r\n\r\n3;x=1\r\nabc\r\nA\r\n0123456789\r\n0\r\nT: 1\r\n\r\n",
            13,
        );
        assert_eq!(r.unwrap(), (404, b"abc0123456789".to_vec(), true));
    }

    #[test]
    fn bad_replies() {
        for bad in [
            &b""[..],
            b"HTTP/1.1 200 OK\r\n",
            b"SSH-2.0\r\n\r\n",
            b"HTTP/1.1 99 X\r\n\r\n",
            b"HTTP/1.1 200 OK\r\n\r\nbody",
            b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhi",
            b"HTTP/1.1 200 OK\r\nContent-Length: -1\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\nContent-Length: 2\r\n\r\nhi",
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: gzip\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\n",
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n1\r\nab\r\n0\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nab\r\n",
            b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n",
        ] {
            assert!(parse(bad, 50).is_err(), "{}", String::from_utf8_lossy(bad));
        }
        let mut long = b"HTTP/1.1 200 OK\r\nX: ".to_vec();
        long.resize(MAX_HEAD as usize + 100, b'a');
        assert!(parse(&long, 50).is_err());
    }

    #[test]
    fn addresses() {
        let header = |u: &str| Target::parse(u).map(|t| t.header()).ok();
        let name = Some("p.example.com");
        assert_eq!(header("https://p.example.com/").as_deref(), name);
        let port = header("https://p.example.com:444").unwrap();
        assert_eq!(port, "p.example.com:444");
        assert_eq!(header("http://[::1]:7080").unwrap(), "[::1]:7080");
        for bad in [
            "",
            "p.example.com",
            "ftp://a",
            "https://",
            "https://a/b",
            "https://user@a",
            "https://a:b",
            "https://a b",
            "https://[x]",
            "https://a\r\nX: 1",
        ] {
            assert!(header(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn plain_http_stays_on_this_computer() {
        // Адрес из TEST-NET: до попытки соединения дойти не должно.
        let t = Target::parse("http://192.0.2.1").unwrap();
        let refused = connect(&t).err();
        assert!(matches!(refused, Some(Lost::NotSent(e)) if e.contains("https://")));
    }

    #[test]
    fn path_encoding() {
        assert_eq!(encode("a/../б ?.txt"), "a%2F..%2F%D0%B1%20%3F.txt");
    }
}
