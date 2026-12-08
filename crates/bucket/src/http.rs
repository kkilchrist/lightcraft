//! A small blocking HTTP/1.1 client with keep-alive: `std::net` sockets and, for `https://`, rustls
//! with the RustCrypto provider (no C or assembly) and the Mozilla roots (`webpki-roots`).
//!
//! Written for this crate after the model downloader's client in `crates/fetch` (same approach to
//! timeouts: the name lookup runs on a helper thread under the connect deadline, and every socket
//! wait wakes four times a second to check the cancel flag), adding what object storage needs:
//! any method, a request body streamed from a file, and a per-host pool of idle connections so the
//! many small range reads of browsing don't each pay for a TCP and TLS handshake.
//!
//! A pooled connection the server has since closed is detected before use when possible (a
//! non-blocking peek), and otherwise the request is sent once more on a new connection when the
//! old one failed before any byte of a response arrived. No proxies, no redirects (S3 doesn't
//! redirect a correctly addressed request), no compression.

use std::fs::File;
use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Why a request failed, before any HTTP status was read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HttpError {
    /// Name lookup, connecting or the TLS handshake failed or timed out: the server can't be reached.
    Connect(String),
    /// Connected, but no data came for the idle timeout.
    Stalled,
    Cancelled,
    /// TLS failed after the handshake, or the certificate was refused.
    Tls(String),
    /// The connection was reset or closed in the middle of the exchange.
    Closed(String),
    /// The response could not be understood.
    Protocol(String),
    /// The local file being sent could not be read (or changed size).
    File(String),
    /// The local file being sent is not the content it was said to be; the request was cut short.
    Changed(String),
}

/// Where requests go: scheme, host and port (the pool's key).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct Target {
    pub tls: bool,
    pub host: String,
    pub port: u16,
}

impl Target {
    /// The `Host` header: the port only when it isn't the scheme's default.
    pub fn host_header(&self) -> String {
        let host = if self.host.contains(':') { format!("[{}]", self.host) } else { self.host.clone() };
        if self.port == if self.tls { 443 } else { 80 } { host } else { format!("{host}:{}", self.port) }
    }
}

/// Timeouts and the cancel flag of one request.
pub(crate) struct Limits<'a> {
    pub connect: Duration,
    pub idle: Duration,
    pub cancel: &'a AtomicBool,
}

/// A request to send: `headers` must not include `Host` or `Content-Length` (they are added).
pub(crate) struct Request<'a> {
    pub method: &'a str,
    /// Path and query, encoded.
    pub path: &'a str,
    pub headers: &'a [(String, String)],
    pub body: &'a Body<'a>,
}

/// A request body.
pub(crate) enum Body<'a> {
    Empty,
    /// The whole file, which must be `len` bytes long. `progress` is told the bytes sent so far as they go.
    /// With `sha256` (lower-case hex) the bytes are hashed as they are read to be sent, and the last of them are
    /// sent only when the file is that content: one that isn't is never sent whole ([`HttpError::Changed`]).
    File {
        path: &'a Path,
        len: u64,
        progress: Option<&'a dyn Fn(u64)>,
        sha256: Option<&'a str>,
    },
}

/// How often a blocked socket wakes up to check the cancel flag.
const TICK: Duration = Duration::from_millis(250);
/// Longest status line + headers accepted.
const MAX_HEAD: usize = 64 * 1024;

fn is_timeout(e: &std::io::Error) -> bool {
    matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted)
}

fn closed(e: &std::io::Error) -> HttpError {
    HttpError::Closed(e.to_string())
}

enum Stream {
    Plain(TcpStream),
    Tls(Box<rustls::ClientConnection>, TcpStream),
}

/// Resolve `host` within `deadline` on a helper thread (the system resolver has no timeout of its own).
fn lookup(host: &str, port: u16, deadline: Instant, cancel: &AtomicBool) -> Result<Vec<SocketAddr>, HttpError> {
    let (tx, rx) = std::sync::mpsc::channel();
    let name = host.to_string();
    std::thread::Builder::new()
        .name("lc-bucket-lookup".into())
        .spawn(move || {
            let _ = tx.send((name.as_str(), port).to_socket_addrs().map(Iterator::collect::<Vec<_>>));
        })
        .map_err(|e| HttpError::Connect(format!("{host}: {e}")))?;
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(HttpError::Cancelled);
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(HttpError::Connect(format!("{host}: the name lookup timed out")));
        }
        match rx.recv_timeout(left.min(TICK)) {
            Ok(r) => return r.map_err(|e| HttpError::Connect(format!("{host}: {e}"))),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return Err(HttpError::Connect(format!("{host}: the name lookup failed"))),
        }
    }
}

impl Stream {
    fn connect(t: &Target, tls: Option<Arc<rustls::ClientConfig>>, limits: &Limits) -> Result<Stream, HttpError> {
        let deadline = Instant::now() + limits.connect;
        let addrs = lookup(&t.host, t.port, deadline, limits.cancel)?;
        let mut last = format!("{}: no address", t.host);
        let mut sock = None;
        for a in &addrs {
            if limits.cancel.load(Ordering::Relaxed) {
                return Err(HttpError::Cancelled);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                last = format!("{}: connecting timed out", t.host);
                break;
            }
            match TcpStream::connect_timeout(a, left) {
                Ok(s) => {
                    sock = Some(s);
                    break;
                }
                Err(e) => last = format!("{}: {e}", t.host),
            }
        }
        let sock = sock.ok_or(HttpError::Connect(last))?;
        let setup = |e: std::io::Error| HttpError::Connect(e.to_string());
        sock.set_read_timeout(Some(TICK)).map_err(setup)?;
        sock.set_write_timeout(Some(TICK)).map_err(setup)?;
        let _ = sock.set_nodelay(true);
        let Some(config) = tls else { return Ok(Stream::Plain(sock)) };
        let name = rustls::pki_types::ServerName::try_from(t.host.clone()).map_err(|e| HttpError::Tls(format!("{}: {e}", t.host)))?;
        let conn = rustls::ClientConnection::new(config, name).map_err(|e| HttpError::Tls(e.to_string()))?;
        let mut s = Stream::Tls(Box::new(conn), sock);
        // a handshake that stalls is a server that can't be reached
        s.handshake(limits).map_err(|e| match e {
            HttpError::Stalled | HttpError::Closed(_) => HttpError::Connect(format!("{}: the secure connection was not set up ({e:?})", t.host)),
            e => e,
        })?;
        Ok(s)
    }

    fn socket(&self) -> &TcpStream {
        match self {
            Stream::Plain(s) | Stream::Tls(_, s) => s,
        }
    }

    /// Whether an idle connection still looks open: nothing to read (a FIN, a TLS alert or stray
    /// bytes all mean it can't carry a new request).
    fn looks_open(&self) -> bool {
        let s = self.socket();
        if s.set_nonblocking(true).is_err() {
            return false;
        }
        let mut b = [0u8; 1];
        let open = matches!(s.peek(&mut b), Err(e) if e.kind() == ErrorKind::WouldBlock);
        s.set_nonblocking(false).is_ok() && open
    }

    /// Retry `f` through socket timeouts until it makes progress or `idle` passes.
    fn wait<T>(limits: &Limits, mut f: impl FnMut() -> std::io::Result<T>) -> Result<T, HttpError> {
        let start = Instant::now();
        loop {
            if limits.cancel.load(Ordering::Relaxed) {
                return Err(HttpError::Cancelled);
            }
            match f() {
                Ok(v) => return Ok(v),
                Err(e) if is_timeout(&e) => {
                    if start.elapsed() >= limits.idle {
                        return Err(HttpError::Stalled);
                    }
                }
                Err(e) if e.kind() == ErrorKind::InvalidData => return Err(HttpError::Tls(e.to_string())),
                Err(e) => return Err(closed(&e)),
            }
        }
    }

    fn handshake(&mut self, limits: &Limits) -> Result<(), HttpError> {
        let Stream::Tls(conn, sock) = self else { return Ok(()) };
        while conn.is_handshaking() {
            while conn.wants_write() {
                Self::wait(limits, || conn.write_tls(sock))?;
            }
            if conn.is_handshaking() && conn.wants_read() {
                if Self::wait(limits, || conn.read_tls(sock))? == 0 {
                    return Err(HttpError::Closed("closed during the TLS handshake".into()));
                }
                conn.process_new_packets().map_err(|e| HttpError::Tls(e.to_string()))?;
            }
        }
        while conn.wants_write() {
            Self::wait(limits, || conn.write_tls(sock))?;
        }
        Ok(())
    }

    fn write_all(&mut self, data: &[u8], limits: &Limits) -> Result<(), HttpError> {
        let mut rest = data;
        while !rest.is_empty() {
            let n = match self {
                Stream::Plain(sock) => Self::wait(limits, || sock.write(rest))?,
                Stream::Tls(conn, sock) => {
                    // rustls buffers a limited amount of plaintext: hand it what fits, then send it as records
                    let n = conn.writer().write(rest).map_err(|e| HttpError::Tls(e.to_string()))?;
                    while conn.wants_write() {
                        Self::wait(limits, || conn.write_tls(sock))?;
                    }
                    n
                }
            };
            if n == 0 {
                return Err(HttpError::Closed("the connection closed while sending the request".into()));
            }
            rest = rest.get(n..).unwrap_or_default();
        }
        Ok(())
    }

    /// Some bytes (0 at the end of the stream), waiting at most `idle` for them.
    fn read(&mut self, buf: &mut [u8], limits: &Limits) -> Result<usize, HttpError> {
        match self {
            Stream::Plain(sock) => Self::wait(limits, || sock.read(buf)),
            Stream::Tls(conn, sock) => {
                let start = Instant::now();
                loop {
                    if limits.cancel.load(Ordering::Relaxed) {
                        return Err(HttpError::Cancelled);
                    }
                    match conn.reader().read(buf) {
                        Ok(n) => return Ok(n),
                        // closed without close_notify: never a clean end (lengths are known before reading on)
                        Err(e) if e.kind() == ErrorKind::UnexpectedEof => return Err(HttpError::Closed(TRUNCATED.into())),
                        Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                        Err(e) => return Err(HttpError::Tls(e.to_string())),
                    }
                    match conn.read_tls(sock) {
                        Ok(0) => return Err(HttpError::Closed(TRUNCATED.into())),
                        Ok(_) => {
                            conn.process_new_packets().map_err(|e| HttpError::Tls(e.to_string()))?;
                            while conn.wants_write() {
                                Self::wait(limits, || conn.write_tls(sock))?;
                            }
                        }
                        Err(e) if is_timeout(&e) => {
                            if start.elapsed() >= limits.idle {
                                return Err(HttpError::Stalled);
                            }
                        }
                        Err(e) => return Err(closed(&e)),
                    }
                }
            }
        }
    }
}

const TRUNCATED: &str = "the connection closed without a TLS close_notify";

/// A connection with its read buffer.
struct Conn {
    stream: Stream,
    buf: Vec<u8>,
    pos: usize,
}

impl Conn {
    fn buffered(&self) -> &[u8] {
        self.buf.get(self.pos..).unwrap_or_default()
    }

    fn fill(&mut self, limits: &Limits) -> Result<usize, HttpError> {
        if self.pos > 0 {
            self.buf.drain(..self.pos.min(self.buf.len()));
            self.pos = 0;
        }
        let mut tmp = [0u8; 64 * 1024];
        let n = self.stream.read(&mut tmp, limits)?;
        self.buf.extend_from_slice(tmp.get(..n).unwrap_or_default());
        Ok(n)
    }

    /// One line without its CRLF, at most `max` bytes.
    fn line(&mut self, max: usize, limits: &Limits) -> Result<String, HttpError> {
        loop {
            let avail = self.buffered();
            if let Some(i) = avail.iter().position(|b| *b == b'\n') {
                let line = avail.get(..i).unwrap_or_default();
                let s = String::from_utf8_lossy(line.strip_suffix(b"\r").unwrap_or(line)).into_owned();
                self.pos = self.pos.saturating_add(i + 1);
                return Ok(s);
            }
            if avail.len() > max {
                return Err(HttpError::Protocol("header line too long".into()));
            }
            if self.fill(limits)? == 0 {
                return Err(HttpError::Closed("the connection closed in the middle of the response".into()));
            }
        }
    }

    fn read(&mut self, out: &mut [u8], limits: &Limits) -> Result<usize, HttpError> {
        if self.buffered().is_empty() && self.fill(limits)? == 0 {
            return Ok(0);
        }
        let avail = self.buffered();
        let n = avail.len().min(out.len());
        if let (Some(dst), Some(src)) = (out.get_mut(..n), avail.get(..n)) {
            dst.copy_from_slice(src);
        }
        self.pos = self.pos.saturating_add(n);
        Ok(n)
    }
}

enum BodyMode {
    Length(u64),
    Chunked { left: u64, done: bool },
    Close,
    Done,
}

/// A response: status and headers read, the body still on the connection.
pub(crate) struct Response {
    pub status: u16,
    headers: Vec<(String, String)>,
    conn: Conn,
    body: BodyMode,
    keep_alive: bool,
    /// `Content-Length`, when given without chunked encoding.
    announced: Option<u64>,
    target: Target,
    /// Body bytes read so far.
    pub body_read: u64,
}

impl Response {
    /// The first header named `name` (any case).
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }

    /// Every header, as received.
    pub fn headers(&self) -> &[(String, String)] {
        &self.headers
    }

    /// The body's length when the server announced it (for `HEAD`, the object's).
    pub fn content_length(&self) -> Option<u64> {
        self.announced
    }

    /// Body bytes into `out` (0 at the end of the body).
    pub fn read(&mut self, out: &mut [u8], limits: &Limits) -> Result<usize, HttpError> {
        let n = self.read_inner(out, limits)?;
        self.body_read = self.body_read.saturating_add(n as u64);
        Ok(n)
    }

    fn read_inner(&mut self, out: &mut [u8], limits: &Limits) -> Result<usize, HttpError> {
        match &mut self.body {
            BodyMode::Done => Ok(0),
            BodyMode::Length(left) => {
                if *left == 0 {
                    self.body = BodyMode::Done;
                    return Ok(0);
                }
                let want = usize::try_from(*left).unwrap_or(usize::MAX).min(out.len());
                let n = self.conn.read(out.get_mut(..want).unwrap_or_default(), limits)?;
                if n == 0 {
                    return Err(HttpError::Closed("the connection closed before the end of the body".into()));
                }
                *left = left.saturating_sub(n as u64);
                if *left == 0 {
                    self.body = BodyMode::Done;
                }
                Ok(n)
            }
            BodyMode::Close => {
                let n = self.conn.read(out, limits)?;
                if n == 0 {
                    self.body = BodyMode::Done;
                }
                Ok(n)
            }
            BodyMode::Chunked { left, done } => {
                if *done {
                    return Ok(0);
                }
                if *left == 0 {
                    let line = self.conn.line(1024, limits)?;
                    let hex = line.split(';').next().unwrap_or_default().trim();
                    let size = if !hex.is_empty() && hex.len() <= 16 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                        u64::from_str_radix(hex, 16).ok()
                    } else {
                        None
                    }
                    .ok_or_else(|| HttpError::Protocol(format!("bad chunk size `{}`", hex.chars().take(20).collect::<String>())))?;
                    if size == 0 {
                        let mut n = 0;
                        while !self.conn.line(MAX_HEAD, limits)?.is_empty() {
                            n += 1;
                            if n > 100 {
                                return Err(HttpError::Protocol("too many trailers".into()));
                            }
                        }
                        self.body = BodyMode::Done;
                        return Ok(0);
                    }
                    *left = size;
                }
                let want = usize::try_from(*left).unwrap_or(usize::MAX).min(out.len());
                let n = self.conn.read(out.get_mut(..want).unwrap_or_default(), limits)?;
                if n == 0 {
                    return Err(HttpError::Closed("the connection closed in the middle of a chunk".into()));
                }
                *left = left.saturating_sub(n as u64);
                if *left == 0 && !self.conn.line(16, limits)?.is_empty() {
                    return Err(HttpError::Protocol("missing CRLF after a chunk".into()));
                }
                Ok(n)
            }
        }
    }

    /// The whole body, refusing more than `max` bytes.
    pub fn read_to_end(&mut self, max: usize, limits: &Limits) -> Result<Vec<u8>, HttpError> {
        let mut out = Vec::new();
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let n = self.read(&mut buf, limits)?;
            if n == 0 {
                return Ok(out);
            }
            if out.len().saturating_add(n) > max {
                return Err(HttpError::Protocol(format!("the response body is larger than {max} bytes")));
            }
            out.extend_from_slice(buf.get(..n).unwrap_or_default());
        }
    }

    fn reusable(&self) -> bool {
        self.keep_alive && matches!(self.body, BodyMode::Done) && self.conn.buffered().is_empty()
    }
}

struct Idle {
    target: Target,
    conn: Conn,
    since: Instant,
}

/// Idle connections by host, and the shared TLS configuration.
pub(crate) struct Pool {
    idle: Mutex<Vec<Idle>>,
    tls: Mutex<Option<Arc<rustls::ClientConfig>>>,
    max_idle_per_host: usize,
    max_idle_time: Duration,
}

/// One request's outcome before the pool sees it: whether it may be resent on a new connection.
enum Fail {
    /// Nothing came back on a reused connection (likely closed by the server while idle).
    Stale(HttpError),
    Final(HttpError),
}

impl Pool {
    pub fn new(max_idle_per_host: usize, max_idle_time: Duration) -> Pool {
        Pool { idle: Mutex::new(Vec::new()), tls: Mutex::new(None), max_idle_per_host, max_idle_time }
    }

    fn tls_config(&self) -> Result<Arc<rustls::ClientConfig>, HttpError> {
        let mut slot = self.tls.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(c) = slot.as_ref() {
            return Ok(c.clone());
        }
        let roots = rustls::RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
        let config = rustls::ClientConfig::builder_with_provider(Arc::new(rustls_rustcrypto::provider()))
            .with_safe_default_protocol_versions()
            .map_err(|e| HttpError::Tls(e.to_string()))?
            .with_root_certificates(roots)
            .with_no_client_auth();
        let config = Arc::new(config);
        *slot = Some(config.clone());
        Ok(config)
    }

    /// An idle connection to `t` that still looks open (the most recently used one).
    fn take(&self, t: &Target) -> Option<Conn> {
        let mut idle = self.idle.lock().unwrap_or_else(|e| e.into_inner());
        let max = self.max_idle_time;
        idle.retain(|i| i.since.elapsed() < max);
        while let Some(i) = idle.iter().rposition(|i| &i.target == t) {
            let c = idle.swap_remove(i);
            if c.conn.stream.looks_open() {
                return Some(c.conn);
            }
        }
        None
    }

    /// Give a finished response's connection back, when it can carry another request.
    pub fn release(&self, r: Response) {
        if !r.reusable() || self.max_idle_per_host == 0 {
            return;
        }
        let mut idle = self.idle.lock().unwrap_or_else(|e| e.into_inner());
        if idle.iter().filter(|i| i.target == r.target).count() >= self.max_idle_per_host {
            return;
        }
        idle.push(Idle { target: r.target, conn: r.conn, since: Instant::now() });
    }

    /// Idle connections held (for tests and reports).
    #[cfg(test)]
    pub fn idle_count(&self) -> usize {
        self.idle.lock().map(|i| i.len()).unwrap_or(0)
    }

    /// Send a request and read the response's status and headers. `sent` is told the body bytes written.
    pub fn send(&self, t: &Target, req: &Request, limits: &Limits, sent: &mut u64) -> Result<Response, HttpError> {
        let Request { method, path, headers, body } = *req;
        let plain = |s: &str| !s.is_empty() && !s.bytes().any(|b| b <= 0x20 || b == 0x7f);
        if !path.starts_with('/') || !plain(path) || !plain(&t.host) || !plain(method) {
            return Err(HttpError::Protocol("the request line has a space or control character".into()));
        }
        for (k, v) in headers {
            if !plain(k) || k.contains(':') || v.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0) {
                return Err(HttpError::Protocol("a header with a line break".into()));
            }
        }
        let mut head =
            format!("{method} {path} HTTP/1.1\r\nHost: {}\r\nUser-Agent: lightcraft-bucket/{}\r\n", t.host_header(), env!("CARGO_PKG_VERSION"));
        match body {
            Body::File { len, .. } => head.push_str(&format!("Content-Length: {len}\r\n")),
            Body::Empty if method == "PUT" || method == "POST" => head.push_str("Content-Length: 0\r\n"),
            Body::Empty => {}
        }
        for (k, v) in headers {
            head.push_str(&format!("{k}: {v}\r\n"));
        }
        head.push_str("\r\n");
        let is_head = method == "HEAD";
        if let Some(conn) = self.take(t) {
            *sent = 0;
            match exchange(conn, t, head.as_bytes(), body, is_head, limits, sent) {
                Ok(r) => return Ok(r),
                Err(Fail::Final(e)) => return Err(e),
                Err(Fail::Stale(e)) => log::debug!("a pooled connection to {} was closed ({e:?}); reconnecting", t.host),
            }
        }
        let tls = if t.tls { Some(self.tls_config()?) } else { None };
        let conn = Conn { stream: Stream::connect(t, tls, limits)?, buf: Vec::new(), pos: 0 };
        *sent = 0;
        exchange(conn, t, head.as_bytes(), body, is_head, limits, sent).map_err(|f| match f {
            Fail::Stale(e) | Fail::Final(e) => e,
        })
    }
}

/// Write the request (head and body) and read the response head.
fn exchange(mut conn: Conn, t: &Target, head: &[u8], body: &Body, is_head: bool, limits: &Limits, sent: &mut u64) -> Result<Response, Fail> {
    let stale = |e: HttpError| match e {
        HttpError::Closed(_) => Fail::Stale(e),
        e => Fail::Final(e),
    };
    conn.stream.write_all(head, limits).map_err(stale)?;
    if let Body::File { path, len, progress, sha256 } = body
        && let Err(e) = send_file(&mut conn, path, *len, limits, sent, *progress, *sha256)
    {
        // the server may have answered early (403, 412) and closed: that answer is the result
        if matches!(e, HttpError::Closed(_))
            && let Ok(mut r) = read_head(conn, t, is_head, limits)
        {
            r.keep_alive = false;
            return Ok(r);
        }
        return Err(stale(e));
    }
    // nothing at all before the connection closed: a stale pooled connection, safe to resend
    if conn.buffered().is_empty() {
        match conn.fill(limits) {
            Ok(0) => return Err(Fail::Stale(HttpError::Closed("closed before the response".into()))),
            Ok(_) => {}
            Err(e) => return Err(stale(e)),
        }
    }
    read_head(conn, t, is_head, limits).map_err(Fail::Final)
}

fn send_file(
    conn: &mut Conn,
    path: &Path,
    len: u64,
    limits: &Limits,
    sent: &mut u64,
    progress: Option<&dyn Fn(u64)>,
    sha256: Option<&str>,
) -> Result<(), HttpError> {
    use sha2::Digest;
    let mut f = File::open(path).map_err(|e| HttpError::File(format!("{}: {e}", path.display())))?;
    let mut buf = vec![0u8; 256 * 1024];
    let mut hasher = sha256.map(|_| sha2::Sha256::new());
    while *sent < len {
        let want = usize::try_from(len - *sent).unwrap_or(usize::MAX).min(buf.len());
        let n = f.read(buf.get_mut(..want).unwrap_or_default()).map_err(|e| HttpError::File(format!("{}: {e}", path.display())))?;
        if n == 0 {
            return Err(HttpError::File(format!("{} got shorter while it was sent", path.display())));
        }
        if let Some(h) = hasher.as_mut() {
            h.update(buf.get(..n).unwrap_or_default());
        }
        // the last bytes: the whole file has been read and hashed, and none of these has been sent. A file that is
        // not the content named is cut short here, so the server has no complete body to store, whatever it checks.
        if *sent + n as u64 == len
            && let (Some(h), Some(want)) = (hasher.take(), sha256)
            && !crate::sigv4::hex(&h.finalize()).eq_ignore_ascii_case(want)
        {
            return Err(HttpError::Changed(format!("{} is no longer the content that was hashed", path.display())));
        }
        conn.stream.write_all(buf.get(..n).unwrap_or_default(), limits)?;
        *sent += n as u64;
        if let Some(p) = progress {
            p(*sent);
        }
    }
    Ok(())
}

fn read_head(mut conn: Conn, t: &Target, is_head: bool, limits: &Limits) -> Result<Response, HttpError> {
    let status_line = conn.line(MAX_HEAD, limits)?;
    let mut parts = status_line.split_whitespace();
    let version = parts.next().unwrap_or_default();
    if !version.starts_with("HTTP/1.") {
        return Err(HttpError::Protocol(format!("not an HTTP/1.x response: {}", status_line.chars().take(60).collect::<String>())));
    }
    let status = parts.next().and_then(|s| s.parse::<u16>().ok()).ok_or_else(|| HttpError::Protocol("bad status line".into()))?;
    let mut headers: Vec<(String, String)> = Vec::new();
    let mut total = status_line.len();
    loop {
        let line = conn.line(MAX_HEAD, limits)?;
        if line.is_empty() {
            break;
        }
        total = total.saturating_add(line.len());
        if total > MAX_HEAD || headers.len() > 200 {
            return Err(HttpError::Protocol("response headers too large".into()));
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    let find = |name: &str| headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str());
    let keep_alive = version != "HTTP/1.0" && !find("connection").is_some_and(|v| v.to_ascii_lowercase().contains("close"));
    let chunked = find("transfer-encoding").is_some_and(|v| v.to_ascii_lowercase().contains("chunked"));
    let announced = if chunked {
        None
    } else {
        match find("content-length") {
            Some(n) => {
                let v = n.trim();
                let len = if !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()) { v.parse::<u64>().ok() } else { None };
                Some(len.ok_or_else(|| HttpError::Protocol(format!("bad Content-Length `{}`", n.chars().take(30).collect::<String>())))?)
            }
            None => None,
        }
    };
    let body = if is_head || status == 204 || status == 304 || (100..200).contains(&status) {
        BodyMode::Done
    } else if chunked {
        BodyMode::Chunked { left: 0, done: false }
    } else {
        match announced {
            Some(0) => BodyMode::Done,
            Some(n) => BodyMode::Length(n),
            None => BodyMode::Close,
        }
    };
    Ok(Response { status, headers, conn, body, keep_alive, announced, target: t.clone(), body_read: 0 })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn limits(cancel: &AtomicBool) -> Limits<'_> {
        Limits { connect: Duration::from_secs(2), idle: Duration::from_secs(2), cancel }
    }

    /// A server answering every request on a connection with `reply`, then closing after `per_conn` requests.
    fn server(reply: &'static str, per_conn: usize) -> (Target, Arc<std::sync::atomic::AtomicUsize>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let accepted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let a = accepted.clone();
        std::thread::spawn(move || {
            for s in l.incoming() {
                let Ok(mut s) = s else { break };
                a.fetch_add(1, Ordering::SeqCst);
                std::thread::spawn(move || {
                    for _ in 0..per_conn {
                        let mut got = Vec::new();
                        let mut b = [0u8; 4096];
                        while !got.windows(4).any(|w| w == b"\r\n\r\n") {
                            match s.read(&mut b) {
                                Ok(0) | Err(_) => return,
                                Ok(n) => got.extend_from_slice(&b[..n]),
                            }
                        }
                        if s.write_all(reply.as_bytes()).is_err() {
                            return;
                        }
                    }
                });
            }
        });
        (Target { tls: false, host: "127.0.0.1".into(), port }, accepted)
    }

    fn req<'a>(path: &'a str, headers: &'a [(String, String)]) -> Request<'a> {
        Request { method: "GET", path, headers, body: &Body::Empty }
    }

    fn get(pool: &Pool, t: &Target, cancel: &AtomicBool) -> Result<Vec<u8>, HttpError> {
        let l = limits(cancel);
        let mut sent = 0;
        let mut r = pool.send(t, &req("/x", &[]), &l, &mut sent)?;
        let body = r.read_to_end(1024, &l)?;
        pool.release(r);
        Ok(body)
    }

    #[test]
    fn keep_alive_reuses_one_connection() {
        let (t, accepted) = server("HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello", 100);
        let pool = Pool::new(4, Duration::from_secs(30));
        let cancel = AtomicBool::new(false);
        for _ in 0..5 {
            assert_eq!(get(&pool, &t, &cancel).unwrap(), b"hello");
        }
        assert_eq!(accepted.load(Ordering::SeqCst), 1);
        assert_eq!(pool.idle_count(), 1);
    }

    #[test]
    fn a_connection_the_server_closed_is_replaced() {
        // one request per connection, but the server doesn't say `Connection: close`
        let (t, accepted) = server("HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok", 1);
        let pool = Pool::new(4, Duration::from_secs(30));
        let cancel = AtomicBool::new(false);
        for _ in 0..3 {
            assert_eq!(get(&pool, &t, &cancel).unwrap(), b"ok");
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(accepted.load(Ordering::SeqCst) >= 3);
    }

    #[test]
    fn connection_close_and_unread_bodies_are_not_pooled() {
        let (t, _) = server("HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 2\r\n\r\nok", 1);
        let pool = Pool::new(4, Duration::from_secs(30));
        let cancel = AtomicBool::new(false);
        get(&pool, &t, &cancel).unwrap();
        assert_eq!(pool.idle_count(), 0);
        let (t, _) = server("HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok", 10);
        let l = limits(&cancel);
        let r = pool.send(&t, &req("/x", &[]), &l, &mut 0).unwrap();
        pool.release(r);
        assert_eq!(pool.idle_count(), 0);
    }

    #[test]
    fn chunked_bodies_are_read_and_bad_chunk_sizes_refused() {
        let (t, _) = server("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n2;x=y\r\nde\r\n0\r\n\r\n", 10);
        let pool = Pool::new(4, Duration::from_secs(30));
        let cancel = AtomicBool::new(false);
        assert_eq!(get(&pool, &t, &cancel).unwrap(), b"abcde");
        let (t, _) = server("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n+3\r\nabc\r\n0\r\n\r\n", 10);
        assert!(matches!(get(&pool, &t, &cancel), Err(HttpError::Protocol(_))));
    }

    #[test]
    fn header_injection_is_refused_before_connecting() {
        let pool = Pool::new(4, Duration::from_secs(30));
        let cancel = AtomicBool::new(false);
        let t = Target { tls: false, host: "127.0.0.1".into(), port: 9 };
        let l = limits(&cancel);
        let bad = [("X-A".to_string(), "v\r\nX-B: w".to_string())];
        assert!(matches!(pool.send(&t, &req("/x", &bad), &l, &mut 0), Err(HttpError::Protocol(_))));
        assert!(matches!(pool.send(&t, &req("/x y", &[]), &l, &mut 0), Err(HttpError::Protocol(_))));
    }

    #[test]
    fn host_header_keeps_only_non_default_ports() {
        let t = |tls, port| Target { tls, host: "h".into(), port }.host_header();
        assert_eq!((t(true, 443), t(false, 80), t(true, 8443)), ("h".to_string(), "h".to_string(), "h:8443".to_string()));
        assert_eq!(Target { tls: false, host: "::1".into(), port: 9 }.host_header(), "[::1]:9");
    }

    #[test]
    fn the_tls_config_builds_with_the_pure_rust_provider() {
        assert!(Pool::new(1, Duration::from_secs(1)).tls_config().is_ok());
    }
}
