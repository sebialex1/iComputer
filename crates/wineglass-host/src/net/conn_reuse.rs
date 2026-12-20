//! HTTP/1.1 connection reuse (keep-alive) for repeated requests to one host.
//!
//! Foundation clients (`NSURLSession`, `NSURLConnection`) issue many small
//! requests to the same origin. The mediated transports in [`super::https`] and
//! [`super::https_tls`] currently serialise `Connection: close` and dial a fresh
//! socket for every request, so each one pays a TCP handshake (and a TLS
//! handshake on Android). This module holds idle HTTP/1.1 connections keyed by
//! (scheme, host, port) and reuses them when the previous response's framing
//! said the connection may stay open.
//!
//! The pool is transport agnostic: it stores `Box<dyn Connection>` so the same
//! code can hold a plain `TcpStream` or a rustls `StreamOwned` on Android. It
//! never resolves names, never dials by itself, and never relaxes a policy
//! check: the caller hands it an already-authorized connect closure, exactly
//! like the existing transports receive a pinned address.
//!
//! Reuse rules (HTTP/1.1, RFC 9112 section 9.3):
//! - A response is reusable unless it carries `Connection: close`, is `101`,
//!   is framed `UntilEof` (no length, no chunked), or left bytes past the end
//!   of the message in the read buffer.
//! - A request carrying `Connection: close` is never pooled.
//! - Idle connections older than [`PoolConfig::idle_timeout`] are discarded
//!   rather than probed, because a stale peer may already have closed.
//! - A failed attempt on a reused connection is retried once on a fresh
//!   connection, but only for idempotent requests, so a POST is never sent
//!   twice.

use std::collections::HashMap;
use std::fmt;
use std::io::{self, Read, Write};
use std::time::{Duration, Instant};

/// Largest response header block accepted, matching the HTTPS transport.
pub const MAX_RESPONSE_HEAD: usize = 64 * 1024;
/// Largest response body accepted, matching the HTTPS transport.
pub const MAX_RESPONSE_BODY: usize = 8 * 1024 * 1024;
const READ_CHUNK: usize = 16 * 1024;

/// Anything the pool can hold open: a plain socket or a TLS stream.
///
/// `Send` is part of the contract because a host-wide pool lives behind a
/// mutex in a static: without it `ConnectionPool` is neither `Send` nor `Sync`
/// and cannot be shared between the threads that serve guest requests.
pub trait Connection: Read + Write + Send {}
impl<T: Read + Write + Send + ?Sized> Connection for T {}

/// A pooled connection handle.
pub type BoxedConnection = Box<dyn Connection>;

/// Pool identity of one origin. Hosts are compared case-insensitively with a
/// trailing root dot removed, so `Example.COM.` and `example.com` share a slot
/// exactly as they share a certificate.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PoolKey {
    pub scheme: String,
    pub host: String,
    pub port: u16,
}

impl PoolKey {
    pub fn new(scheme: &str, host: &str, port: u16) -> Self {
        Self {
            scheme: scheme.to_ascii_lowercase(),
            host: normalize_host(host),
            port,
        }
    }

    /// `Host:` value for this origin, omitting the default port.
    pub fn authority(&self) -> String {
        let default = (self.scheme == "http" && self.port == 80)
            || (self.scheme == "https" && self.port == 443);
        let host = if self.host.contains(':') && !self.host.starts_with('[') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        if default {
            host
        } else {
            format!("{host}:{}", self.port)
        }
    }
}

pub fn normalize_host(host: &str) -> String {
    host.trim_end_matches('.').to_ascii_lowercase()
}

#[derive(Clone, Copy, Debug)]
pub struct PoolConfig {
    /// Idle connections kept per origin.
    pub max_idle_per_host: usize,
    /// Idle connections kept across all origins.
    pub max_idle_total: usize,
    /// How long an idle connection may sit before it is dropped unprobed.
    pub idle_timeout: Duration,
    /// Cap on a single response (head + body).
    pub max_response_bytes: usize,
}

impl Default for PoolConfig {
    fn default() -> Self {
        Self {
            max_idle_per_host: 4,
            max_idle_total: 8,
            idle_timeout: Duration::from_secs(90),
            max_response_bytes: MAX_RESPONSE_HEAD + MAX_RESPONSE_BODY,
        }
    }
}

/// Counters that make reuse observable in a device log instead of guessed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PoolStats {
    /// Sockets opened because no idle connection was available.
    pub new_connects: u64,
    /// Requests served from an idle connection.
    pub reuse_hits: u64,
    /// Idle connections dropped without use because they aged out.
    pub stale_discarded: u64,
    /// Connections returned to the idle list.
    pub returned: u64,
    /// Connections dropped after a response that forbade reuse.
    pub retired: u64,
    /// Retries of an idempotent request on a fresh connection.
    pub retries: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PoolError {
    Io(String),
    Protocol(String),
    TooLarge,
    Deadline,
}

impl fmt::Display for PoolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(m) => write!(f, "connection reuse I/O error: {m}"),
            Self::Protocol(m) => write!(f, "connection reuse protocol error: {m}"),
            Self::TooLarge => write!(f, "connection reuse response exceeds the size limit"),
            Self::Deadline => write!(f, "connection reuse request deadline exceeded"),
        }
    }
}

impl std::error::Error for PoolError {}

/// One request to send through the pool.
pub struct PoolRequest<'a> {
    pub key: PoolKey,
    /// Path plus optional query, e.g. `/v1/items?page=2`.
    pub target: &'a str,
    pub method: &'a str,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    /// Wall-clock budget; checked between reads.
    pub timeout: Duration,
    /// Whether a failed attempt on a reused connection may be retried.
    pub idempotent: bool,
}

impl<'a> PoolRequest<'a> {
    pub fn get(key: PoolKey, target: &'a str) -> Self {
        Self {
            key,
            target,
            method: "GET",
            headers: Vec::new(),
            body: Vec::new(),
            timeout: Duration::from_secs(15),
            idempotent: true,
        }
    }

    fn connection_header(&self) -> Option<String> {
        self.headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("connection"))
            .map(|(_, value)| value.to_ascii_lowercase())
    }
}

/// A completed response plus whether the socket was reused.
#[derive(Debug, Clone)]
pub struct Exchange {
    pub status: u16,
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
    /// True when the request went out on a pooled connection.
    pub reused: bool,
}

impl Exchange {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }
}

/// Idle HTTP/1.1 connections keyed by origin.
pub struct ConnectionPool {
    config: PoolConfig,
    idle: HashMap<PoolKey, Vec<(Instant, BoxedConnection)>>,
    stats: PoolStats,
}

impl ConnectionPool {
    pub fn new(config: PoolConfig) -> Self {
        Self {
            config,
            idle: HashMap::new(),
            stats: PoolStats::default(),
        }
    }

    pub fn stats(&self) -> PoolStats {
        self.stats
    }

    pub fn idle_count(&self, key: &PoolKey) -> usize {
        self.idle.get(key).map_or(0, Vec::len)
    }

    pub fn total_idle(&self) -> usize {
        self.idle.values().map(Vec::len).sum()
    }

    /// Drops idle connections that aged past the timeout. Called on every
    /// request so a long-idle pool never hands out a socket the peer closed.
    pub fn reap(&mut self) {
        let timeout = self.config.idle_timeout;
        let mut expired = 0u64;
        for slots in self.idle.values_mut() {
            let before = slots.len();
            slots.retain(|(at, _)| at.elapsed() <= timeout);
            expired += (before - slots.len()) as u64;
        }
        self.idle.retain(|_, slots| !slots.is_empty());
        self.stats.stale_discarded += expired;
    }

    /// Sends one request, reusing an idle connection for the same origin when
    /// one exists. `connect` performs the dial (and TLS handshake) the caller
    /// has already authorized.
    ///
    /// This convenience form keeps the pool borrowed for the whole exchange.
    /// A pool shared behind one mutex should use [`Self::checkout`] and
    /// [`Self::release`] instead, so the lock is not held across network I/O.
    pub fn exchange<F>(
        &mut self,
        req: &PoolRequest<'_>,
        mut connect: F,
    ) -> Result<Exchange, PoolError>
    where
        F: FnMut(&PoolKey) -> io::Result<BoxedConnection>,
    {
        self.reap();
        let mut attempt = 0;
        loop {
            attempt += 1;
            let mut lease = self.take(&req.key, &mut connect)?;
            match lease.send(req, self.config.max_response_bytes) {
                Ok(response) => {
                    let exchange = Exchange {
                        status: response.status,
                        headers: response.headers.clone(),
                        body: response.body.clone(),
                        reused: lease.reused(),
                    };
                    self.release(lease, &response);
                    return Ok(exchange);
                }
                Err(error) => {
                    let reused = lease.reused();
                    // A pooled socket may have been closed by the peer between
                    // responses. Retrying is only safe when the request can be
                    // repeated without side effects.
                    if reused && req.idempotent && attempt == 1 && matches!(error, PoolError::Io(_))
                    {
                        self.stats.retries += 1;
                        continue;
                    }
                    return Err(error);
                }
            }
        }
    }

    /// Takes an idle connection for `key`, or dials one with `connect`. The
    /// returned lease can be sent on without holding the pool borrowed.
    pub fn checkout<F>(&mut self, key: &PoolKey, mut connect: F) -> Result<Checkout, PoolError>
    where
        F: FnMut(&PoolKey) -> io::Result<BoxedConnection>,
    {
        self.reap();
        self.take(key, &mut connect)
    }

    /// Returns a lease to the pool when its response allowed reuse, or retires
    /// it otherwise.
    pub fn release(&mut self, lease: Checkout, response: &Response) {
        if response.reusable {
            self.give_back(lease.key, lease.conn);
        } else {
            self.stats.retired += 1;
        }
    }

    /// Returns a lease whose request failed: the socket is discarded, never
    /// reused, because a partial exchange leaves the stream in an unknown state.
    pub fn discard(&mut self, lease: Checkout) {
        self.stats.retired += 1;
        drop(lease);
    }

    fn take<F>(&mut self, key: &PoolKey, connect: &mut F) -> Result<Checkout, PoolError>
    where
        F: FnMut(&PoolKey) -> io::Result<BoxedConnection>,
    {
        let timeout = self.config.idle_timeout;
        while let Some(slots) = self.idle.get_mut(key) {
            let Some((at, conn)) = slots.pop() else {
                break;
            };
            if at.elapsed() > timeout {
                self.stats.stale_discarded += 1;
                continue;
            }
            self.stats.reuse_hits += 1;
            return Ok(Checkout {
                key: key.clone(),
                conn,
                reused: true,
            });
        }
        self.idle.retain(|_, slots| !slots.is_empty());
        let conn = connect(key).map_err(|e| PoolError::Io(e.to_string()))?;
        self.stats.new_connects += 1;
        Ok(Checkout {
            key: key.clone(),
            conn,
            reused: false,
        })
    }

    fn give_back(&mut self, key: PoolKey, conn: BoxedConnection) {
        self.stats.returned += 1;
        let slots = self.idle.entry(key).or_default();
        slots.push((Instant::now(), conn));
        while slots.len() > self.config.max_idle_per_host {
            slots.remove(0);
        }
        while self.total_idle() > self.config.max_idle_total {
            // Drop the oldest idle socket anywhere to respect the global cap.
            let victim = self
                .idle
                .iter()
                .filter(|(_, slots)| !slots.is_empty())
                .max_by_key(|(_, slots)| slots.len())
                .map(|(key, _)| key.clone());
            let Some(victim) = victim else { break };
            if let Some(slots) = self.idle.get_mut(&victim) {
                if slots.is_empty() {
                    break;
                }
                slots.remove(0);
            }
        }
        self.idle.retain(|_, slots| !slots.is_empty());
    }

    /// One line describing what the pool just did, for the host log.
    pub fn log_line(&self, key: &PoolKey, exchange: &Exchange) -> String {
        let stats = self.stats;
        format!(
            "[conn-reuse] {}://{} status={} reused={} idle={} reuse_hits={} new_connects={} stale={} retired={} retries={}",
            key.scheme,
            key.authority(),
            exchange.status,
            exchange.reused,
            self.idle_count(key),
            stats.reuse_hits,
            stats.new_connects,
            stats.stale_discarded,
            stats.retired,
            stats.retries,
        )
    }
}

/// Response body framing advertised by the headers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Framing {
    Bare,
    Length(usize),
    Chunked,
    UntilEof,
}

struct Head {
    status: u16,
    headers: HashMap<String, String>,
    framing: Framing,
    body_start: usize,
}

/// A parsed response, plus whether its framing lets the socket be reused.
#[derive(Debug, Clone)]
pub struct Response {
    pub status: u16,
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
    pub reusable: bool,
}

/// A connection taken out of the pool for exactly one request.
pub struct Checkout {
    key: PoolKey,
    conn: BoxedConnection,
    reused: bool,
}

impl Checkout {
    /// True when this connection came from the idle list rather than a dial.
    pub fn reused(&self) -> bool {
        self.reused
    }

    pub fn key(&self) -> &PoolKey {
        &self.key
    }

    /// Writes the request and reads the whole response.
    pub fn send(&mut self, req: &PoolRequest<'_>, cap: usize) -> Result<Response, PoolError> {
        let deadline = Instant::now() + req.timeout.max(Duration::from_millis(1));
        round_trip(&mut *self.conn, req, deadline, cap)
    }
}

fn round_trip(
    conn: &mut dyn Connection,
    req: &PoolRequest<'_>,
    deadline: Instant,
    cap: usize,
) -> Result<Response, PoolError> {
    let wire = serialize_request(req);
    conn.write_all(&wire)
        .map_err(|e| PoolError::Io(e.to_string()))?;
    conn.flush().map_err(|e| PoolError::Io(e.to_string()))?;

    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = vec![0u8; READ_CHUNK];
    let mut head: Option<Head> = None;
    let limit = cap.min(MAX_RESPONSE_HEAD + MAX_RESPONSE_BODY);

    loop {
        if let Some(info) = &head {
            if let Some((end, body)) = message_end(&buf, info, req.method) {
                let reusable = reusable(info, end == buf.len(), req);
                return Ok(Response {
                    status: info.status,
                    headers: info.headers.clone(),
                    body,
                    reusable,
                });
            }
        }
        if Instant::now() >= deadline {
            return Err(PoolError::Deadline);
        }
        let read = match conn.read(&mut chunk) {
            Ok(0) => {
                // EOF: only an until-EOF response is complete this way.
                let Some(info) = &head else {
                    return Err(PoolError::Protocol(
                        "peer closed before the response head".into(),
                    ));
                };
                if info.framing == Framing::UntilEof {
                    return Ok(Response {
                        status: info.status,
                        headers: info.headers.clone(),
                        body: buf[info.body_start..].to_vec(),
                        reusable: false,
                    });
                }
                return Err(PoolError::Io(
                    "peer closed before the response body was complete".into(),
                ));
            }
            Ok(n) => n,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(PoolError::Io(error.to_string())),
        };
        buf.extend_from_slice(&chunk[..read]);
        if buf.len() > limit {
            return Err(PoolError::TooLarge);
        }
        if head.is_none() {
            if let Some(info) = parse_head(&buf, req.method)? {
                head = Some(info);
            } else if buf.len() > MAX_RESPONSE_HEAD {
                return Err(PoolError::Protocol("response head too large".into()));
            }
        }
    }
}

/// Whether the response leaves the connection usable for another request.
fn reusable(info: &Head, exact: bool, req: &PoolRequest<'_>) -> bool {
    if !exact || info.framing == Framing::UntilEof || info.status == 101 {
        return false;
    }
    let has_close = |value: &str| {
        value
            .split(',')
            .any(|token| token.trim().eq_ignore_ascii_case("close"))
    };
    if info
        .headers
        .get("connection")
        .is_some_and(|value| has_close(value))
    {
        return false;
    }
    !req.connection_header()
        .is_some_and(|value| has_close(&value))
}

fn serialize_request(req: &PoolRequest<'_>) -> Vec<u8> {
    let target = if req.target.is_empty() {
        "/"
    } else {
        req.target
    };
    let mut head = format!("{} {} HTTP/1.1\r\n", req.method, target);
    let has_host = req
        .headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("host"));
    if !has_host {
        head.push_str(&format!("Host: {}\r\n", req.key.authority()));
    }
    let connection = req.connection_header();
    if connection.is_none() {
        head.push_str("Connection: keep-alive\r\n");
    }
    let has_length = req
        .headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("content-length"));
    let needs_length = !req.body.is_empty() || !matches!(req.method, "GET" | "HEAD");
    if needs_length && !has_length {
        head.push_str(&format!("Content-Length: {}\r\n", req.body.len()));
    }
    for (name, value) in &req.headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    let mut wire = head.into_bytes();
    wire.extend_from_slice(&req.body);
    wire
}

/// Parses the head of a response, skipping informational 1xx blocks.
/// `Ok(None)` means more bytes are needed.
fn parse_head(buf: &[u8], method: &str) -> Result<Option<Head>, PoolError> {
    let limit = buf.len().min(MAX_RESPONSE_HEAD);
    let mut base = 0usize;
    loop {
        let Some(rel) = find(&buf[base..limit], b"\r\n\r\n") else {
            return Ok(None);
        };
        let end = base + rel;
        let body_start = end + 4;
        let mut lines = buf[base..end].split(|&byte| byte == b'\n');
        let Some(status) = lines.next().and_then(status_code) else {
            return Err(PoolError::Protocol("malformed HTTP status line".into()));
        };
        if (100..200).contains(&status) {
            if body_start >= limit {
                return Ok(None);
            }
            base = body_start;
            continue;
        }
        let mut headers = HashMap::new();
        let mut chunked = false;
        let mut length = None;
        for line in lines {
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            let Some(colon) = line.iter().position(|&byte| byte == b':') else {
                continue;
            };
            let name = String::from_utf8_lossy(&line[..colon])
                .trim()
                .to_ascii_lowercase();
            let value = String::from_utf8_lossy(&line[colon + 1..])
                .trim()
                .to_string();
            if name == "transfer-encoding"
                && value
                    .split(',')
                    .any(|token| token.trim().eq_ignore_ascii_case("chunked"))
            {
                chunked = true;
            }
            if name == "content-length" {
                length = value.parse::<usize>().ok();
                if length.is_none() {
                    return Err(PoolError::Protocol("bad content-length".into()));
                }
            }
            headers.insert(name, value);
        }
        let framing = if method == "HEAD" || matches!(status, 204 | 304) {
            Framing::Bare
        } else if chunked {
            Framing::Chunked
        } else if let Some(length) = length {
            Framing::Length(length)
        } else {
            Framing::UntilEof
        };
        return Ok(Some(Head {
            status,
            headers,
            framing,
            body_start,
        }));
    }
}

/// Byte offset just past the complete message, with the decoded body.
fn message_end(buf: &[u8], head: &Head, method: &str) -> Option<(usize, Vec<u8>)> {
    if method == "HEAD" || head.framing == Framing::Bare {
        return Some((head.body_start, Vec::new()));
    }
    match head.framing {
        Framing::Bare => Some((head.body_start, Vec::new())),
        Framing::Length(length) => {
            let end = head.body_start.checked_add(length)?;
            if buf.len() < end {
                return None;
            }
            Some((end, buf[head.body_start..end].to_vec()))
        }
        Framing::Chunked => {
            let (consumed, body) = decode_chunked(&buf[head.body_start..])?;
            Some((head.body_start + consumed, body))
        }
        Framing::UntilEof => None,
    }
}

/// Decodes a complete chunked body, returning the bytes consumed from the
/// stream (including the terminator) and the decoded payload.
fn decode_chunked(body: &[u8]) -> Option<(usize, Vec<u8>)> {
    let mut offset = 0usize;
    let mut out = Vec::new();
    loop {
        let line_end = offset + find(&body[offset..], b"\r\n")?;
        let size_line = &body[offset..line_end];
        let size_text = std::str::from_utf8(size_line.split(|&b| b == b';').next()?).ok()?;
        let size = usize::from_str_radix(size_text.trim(), 16).ok()?;
        offset = line_end + 2;
        if size == 0 {
            // Trailers, then an empty line, end the message.
            loop {
                let at = offset + find(&body[offset..], b"\r\n")?;
                if at == offset {
                    return Some((offset + 2, out));
                }
                offset = at + 2;
            }
        }
        if size > MAX_RESPONSE_BODY {
            return None;
        }
        let end = offset.checked_add(size)?;
        if end.checked_add(2)? > body.len() || &body[end..end + 2] != b"\r\n" {
            return None;
        }
        out.extend_from_slice(&body[offset..end]);
        if out.len() > MAX_RESPONSE_BODY {
            return None;
        }
        offset = end + 2;
    }
}

fn status_code(line: &[u8]) -> Option<u16> {
    let text = std::str::from_utf8(line).ok()?;
    let mut parts = text.split_ascii_whitespace();
    if !parts.next()?.starts_with("HTTP/1.") {
        return None;
    }
    parts.next()?.parse().ok()
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::thread;

    #[derive(Clone, Copy)]
    enum Mode {
        /// Content-Length framing, connection kept open.
        KeepAlive,
        /// Content-Length framing, then `Connection: close`.
        Close,
        /// Chunked framing, connection kept open.
        Chunked,
    }

    /// A real HTTP/1.1 server on loopback that counts accepted sockets, so a
    /// reuse test measures connections rather than inferred timing.
    struct Server {
        addr: std::net::SocketAddr,
        accepts: Arc<AtomicUsize>,
        requests: Arc<AtomicUsize>,
        stop: Arc<AtomicBool>,
        handle: Option<thread::JoinHandle<()>>,
    }

    impl Server {
        fn start(mode: Mode) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let addr = listener.local_addr().unwrap();
            let accepts = Arc::new(AtomicUsize::new(0));
            let requests = Arc::new(AtomicUsize::new(0));
            let stop = Arc::new(AtomicBool::new(false));
            let (a, r, s) = (accepts.clone(), requests.clone(), stop.clone());
            let handle = thread::spawn(move || {
                while !s.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            a.fetch_add(1, Ordering::SeqCst);
                            let r = r.clone();
                            thread::spawn(move || serve(stream, mode, r));
                        }
                        Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(1));
                        }
                        Err(_) => break,
                    }
                }
            });
            Self {
                addr,
                accepts,
                requests,
                stop,
                handle: Some(handle),
            }
        }

        fn key(&self) -> PoolKey {
            PoolKey::new("http", "127.0.0.1", self.addr.port())
        }

        fn connect(&self) -> io::Result<BoxedConnection> {
            let stream = TcpStream::connect(self.addr)?;
            stream.set_read_timeout(Some(Duration::from_secs(3)))?;
            stream.set_write_timeout(Some(Duration::from_secs(3)))?;
            Ok(Box::new(stream))
        }
    }

    impl Drop for Server {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    fn serve(mut stream: TcpStream, mode: Mode, requests: Arc<AtomicUsize>) {
        let _ = stream.set_nodelay(true);
        loop {
            let Some((target, _)) = read_request_head(&mut stream) else {
                return;
            };
            let seq = requests.fetch_add(1, Ordering::SeqCst) + 1;
            let body = format!("body-{seq}-{target}");
            let response = match mode {
                Mode::KeepAlive => format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{}",
                    body.len(),
                    body
                ),
                Mode::Close => format!(
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
                    body.len(),
                    body
                ),
                Mode::Chunked => {
                    let half = body.len() / 2;
                    format!(
                        "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{}\r\n{:x}\r\n{}\r\n0\r\n\r\n",
                        half,
                        &body[..half],
                        body.len() - half,
                        &body[half..]
                    )
                }
            };
            if stream.write_all(response.as_bytes()).is_err() {
                return;
            }
            let _ = stream.flush();
            if matches!(mode, Mode::Close) {
                let _ = stream.shutdown(std::net::Shutdown::Both);
                return;
            }
        }
    }

    /// Reads one request head plus any announced body, returning the target.
    fn read_request_head(stream: &mut TcpStream) -> Option<(String, Vec<u8>)> {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 1024];
        loop {
            if let Some(pos) = find(&buf, b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&buf[..pos]).to_string();
                let target = head
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or("/")
                    .to_string();
                let needed = head
                    .lines()
                    .find(|line| line.to_ascii_lowercase().starts_with("content-length:"))
                    .and_then(|line| line.split(':').nth(1))
                    .and_then(|value| value.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                let have = buf.len() - (pos + 4);
                if have >= needed {
                    return Some((target, buf[pos + 4..pos + 4 + needed].to_vec()));
                }
            }
            match stream.read(&mut chunk) {
                Ok(0) => return None,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
                Err(_) => return None,
            }
        }
    }

    fn run(pool: &mut ConnectionPool, server: &Server, target: &str) -> Exchange {
        let req = PoolRequest::get(server.key(), target);
        pool.exchange(&req, |_| server.connect()).unwrap()
    }

    #[test]
    fn repeated_requests_to_one_host_reuse_a_single_connection() {
        let server = Server::start(Mode::KeepAlive);
        let mut pool = ConnectionPool::new(PoolConfig::default());
        let first = run(&mut pool, &server, "/one");
        let second = run(&mut pool, &server, "/two");
        let third = run(&mut pool, &server, "/three");
        let fourth = run(&mut pool, &server, "/four");
        let fifth = run(&mut pool, &server, "/five");

        assert_eq!(first.status, 200);
        assert!(!first.reused);
        for (i, exchange) in [second, third, fourth, fifth].iter().enumerate() {
            assert!(exchange.reused, "request {} should reuse", i + 2);
            assert_eq!(
                String::from_utf8_lossy(&exchange.body),
                format!("body-{}-/{}", i + 2, ["two", "three", "four", "five"][i])
            );
        }
        // Five requests, one TCP connection accepted by the real server.
        assert_eq!(server.accepts.load(Ordering::SeqCst), 1);
        let stats = pool.stats();
        assert_eq!(stats.new_connects, 1);
        assert_eq!(stats.reuse_hits, 4);
        assert_eq!(stats.returned, 5);
        assert_eq!(pool.idle_count(&server.key()), 1);
    }

    #[test]
    fn connection_close_response_is_not_pooled() {
        let server = Server::start(Mode::Close);
        let mut pool = ConnectionPool::new(PoolConfig::default());
        for path in ["/a", "/b", "/c"] {
            let exchange = run(&mut pool, &server, path);
            assert_eq!(exchange.status, 200);
            assert!(!exchange.reused);
        }
        assert_eq!(server.accepts.load(Ordering::SeqCst), 3);
        assert_eq!(pool.stats().new_connects, 3);
        assert_eq!(pool.stats().reuse_hits, 0);
        assert_eq!(pool.stats().retired, 3);
        assert_eq!(pool.total_idle(), 0);
    }

    #[test]
    fn chunked_responses_keep_the_connection_reusable() {
        let server = Server::start(Mode::Chunked);
        let mut pool = ConnectionPool::new(PoolConfig::default());
        let first = run(&mut pool, &server, "/chunk");
        let second = run(&mut pool, &server, "/chunk");
        assert_eq!(String::from_utf8_lossy(&first.body), "body-1-/chunk");
        assert_eq!(String::from_utf8_lossy(&second.body), "body-2-/chunk");
        assert!(second.reused);
        assert_eq!(server.accepts.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn idle_connections_past_the_timeout_are_discarded_and_redialed() {
        let server = Server::start(Mode::KeepAlive);
        let config = PoolConfig {
            idle_timeout: Duration::from_millis(20),
            ..PoolConfig::default()
        };
        let mut pool = ConnectionPool::new(config);
        run(&mut pool, &server, "/old");
        assert_eq!(pool.idle_count(&server.key()), 1);
        thread::sleep(Duration::from_millis(60));
        let fresh = run(&mut pool, &server, "/new");
        assert!(!fresh.reused);
        assert_eq!(server.accepts.load(Ordering::SeqCst), 2);
        assert_eq!(pool.stats().stale_discarded, 1);
        assert_eq!(pool.stats().new_connects, 2);
    }

    #[test]
    fn request_asking_to_close_is_never_pooled() {
        let server = Server::start(Mode::KeepAlive);
        let mut pool = ConnectionPool::new(PoolConfig::default());
        let mut req = PoolRequest::get(server.key(), "/once");
        req.headers.push(("Connection".into(), "close".into()));
        let exchange = pool.exchange(&req, |_| server.connect()).unwrap();
        assert_eq!(exchange.status, 200);
        assert_eq!(pool.total_idle(), 0);
        assert_eq!(pool.stats().returned, 0);
    }

    #[test]
    fn pool_is_keyed_per_origin_and_log_line_reports_reuse() {
        let server = Server::start(Mode::KeepAlive);
        let mut pool = ConnectionPool::new(PoolConfig::default());
        let key = server.key();
        run(&mut pool, &server, "/warm");
        let exchange = run(&mut pool, &server, "/log");
        let line = pool.log_line(&key, &exchange);
        assert!(line.starts_with("[conn-reuse] http://127.0.0.1:"), "{line}");
        assert!(line.contains("status=200"), "{line}");
        assert!(line.contains("reused=true"), "{line}");
        assert!(line.contains("reuse_hits=1"), "{line}");
        assert!(line.contains("new_connects=1"), "{line}");
        // A different port is a different origin and gets its own socket.
        let other = PoolKey::new("http", "127.0.0.1", server.addr.port() + 1);
        assert_ne!(other, key);
        assert_eq!(pool.idle_count(&other), 0);
    }

    #[test]
    fn serialized_request_asks_for_keep_alive_and_host_header() {
        let key = PoolKey::new("https", "Example.COM.", 443);
        let req = PoolRequest::get(key, "/x?y=1");
        let wire = String::from_utf8(serialize_request(&req)).unwrap();
        assert!(wire.starts_with("GET /x?y=1 HTTP/1.1\r\n"));
        assert!(wire.contains("Host: example.com\r\n"));
        assert!(wire.contains("Connection: keep-alive\r\n"));
        assert!(!wire.contains("Content-Length"));
        let custom = PoolRequest {
            headers: vec![("Host".into(), "alt.test".into())],
            ..PoolRequest::get(PoolKey::new("http", "alt.test", 8080), "/")
        };
        let wire = String::from_utf8(serialize_request(&custom)).unwrap();
        assert!(wire.contains("Host: alt.test\r\n"));
        assert_eq!(wire.matches("Host:").count(), 1);
    }

    /// Replays canned wire bytes, so response framing is tested against exact
    /// protocol text rather than against this module's own assumptions.
    struct Scripted {
        incoming: Vec<u8>,
        written: Vec<u8>,
    }

    impl Read for Scripted {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.incoming.is_empty() {
                return Ok(0);
            }
            let take = self.incoming.len().min(buf.len());
            buf[..take].copy_from_slice(&self.incoming[..take]);
            self.incoming.drain(..take);
            Ok(take)
        }
    }

    impl Write for Scripted {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.written.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn scripted(raw: &str) -> BoxedConnection {
        Box::new(Scripted {
            incoming: raw.as_bytes().to_vec(),
            written: Vec::new(),
        })
    }

    fn scripted_exchange(raw: &str) -> (Result<Exchange, PoolError>, PoolStats, usize) {
        let key = PoolKey::new("https", "scripted.test", 443);
        let mut pool = ConnectionPool::new(PoolConfig::default());
        let req = PoolRequest::get(key.clone(), "/x");
        let result = pool.exchange(&req, |_| Ok(scripted(raw)));
        (result, pool.stats(), pool.idle_count(&key))
    }

    #[test]
    fn informational_responses_are_skipped_before_the_final_response() {
        let raw = "HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nhi";
        let (result, stats, idle) = scripted_exchange(raw);
        let exchange = result.unwrap();
        assert_eq!(exchange.status, 200);
        assert_eq!(exchange.body, b"hi");
        // The connection was handed back, so it is reusable.
        assert_eq!(idle, 1);
        assert_eq!(stats.returned, 1);
    }

    #[test]
    fn chunk_extensions_and_trailers_decode_and_stay_reusable() {
        let raw = "HTTP/1.1 200 OK\r\nTransfer-Encoding: gzip, chunked\r\n\r\n\
                   5;name=value\r\nhello\r\n6\r\n world\r\n0\r\nChecksum: x\r\n\r\n";
        let (result, _stats, idle) = scripted_exchange(raw);
        let exchange = result.unwrap();
        assert_eq!(String::from_utf8_lossy(&exchange.body), "hello world");
        assert_eq!(idle, 1);
    }

    #[test]
    fn chunked_framing_wins_over_a_content_length_header() {
        // RFC 9112 section 6.3: when both are present, Transfer-Encoding wins
        // and Content-Length must be ignored, so a pooled reuse cannot desync.
        let raw = "HTTP/1.1 200 OK\r\nContent-Length: 99\r\nTransfer-Encoding: chunked\r\n\r\n\
                   3\r\nabc\r\n0\r\n\r\n";
        let (result, _stats, idle) = scripted_exchange(raw);
        let exchange = result.unwrap();
        assert_eq!(String::from_utf8_lossy(&exchange.body), "abc");
        assert_eq!(idle, 1);
    }

    #[test]
    fn truncated_body_is_an_error_not_a_short_read() {
        let raw = "HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nabc";
        let (result, stats, idle) = scripted_exchange(raw);
        assert!(matches!(result, Err(PoolError::Io(_))), "{result:?}");
        assert_eq!(idle, 0);
        assert_eq!(stats.returned, 0);
    }

    #[test]
    fn bytes_past_the_message_end_forbid_reuse() {
        // A second, unsolicited response would desync the next reuse, so the
        // socket must be retired instead of pooled.
        let raw = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nhiXX";
        let (result, stats, idle) = scripted_exchange(raw);
        let exchange = result.unwrap();
        assert_eq!(exchange.body, b"hi");
        assert_eq!(idle, 0);
        assert_eq!(stats.retired, 1);
        assert_eq!(stats.returned, 0);
    }

    #[test]
    fn bodiless_statuses_are_reusable_even_with_content_length() {
        for status in ["204 No Content", "304 Not Modified"] {
            let raw = format!("HTTP/1.1 {status}\r\nContent-Length: 42\r\n\r\n");
            let (result, _stats, idle) = scripted_exchange(&raw);
            let exchange = result.unwrap();
            assert!(exchange.body.is_empty(), "{status} must carry no body");
            assert_eq!(idle, 1, "{status} keeps the connection open");
        }
    }

    /// The shape a mutex-guarded global pool uses: the lock is taken only to
    /// check a connection out and to hand it back, never across the request.
    #[test]
    fn checkout_and_release_reuse_without_holding_the_pool_during_io() {
        let server = Server::start(Mode::KeepAlive);
        let key = server.key();
        let mut pool = ConnectionPool::new(PoolConfig::default());
        let mut reused = Vec::new();
        for path in ["/lease-1", "/lease-2", "/lease-3"] {
            let mut lease = pool.checkout(&key, |_| server.connect()).unwrap();
            reused.push(lease.reused());
            let request = PoolRequest::get(key.clone(), path);
            // The lease is used with the pool no longer borrowed.
            let response = lease
                .send(&request, MAX_RESPONSE_HEAD + MAX_RESPONSE_BODY)
                .unwrap();
            assert_eq!(response.status, 200);
            assert_eq!(
                String::from_utf8_lossy(&response.body),
                format!("body-{}-{path}", reused.len())
            );
            pool.release(lease, &response);
        }
        assert_eq!(reused, vec![false, true, true]);
        assert_eq!(server.accepts.load(Ordering::SeqCst), 1);
        assert_eq!(pool.stats().reuse_hits, 2);
    }

    #[test]
    fn discarding_a_failed_lease_never_pools_the_socket() {
        let server = Server::start(Mode::KeepAlive);
        let key = server.key();
        let mut pool = ConnectionPool::new(PoolConfig::default());
        let lease = pool.checkout(&key, |_| server.connect()).unwrap();
        assert!(!lease.reused());
        pool.discard(lease);
        assert_eq!(pool.total_idle(), 0);
        assert_eq!(pool.stats().retired, 1);
    }

    #[test]
    fn measured_cost_of_a_reused_request_versus_a_fresh_connection() {
        const N: usize = 30;
        let server = Server::start(Mode::KeepAlive);

        let start = Instant::now();
        for i in 0..N {
            let mut pool = ConnectionPool::new(PoolConfig::default());
            run(&mut pool, &server, &format!("/fresh{i}"));
        }
        let fresh = start.elapsed();
        let fresh_accepts = server.accepts.load(Ordering::SeqCst);

        let mut pool = ConnectionPool::new(PoolConfig::default());
        let start = Instant::now();
        for i in 0..N {
            run(&mut pool, &server, &format!("/reuse{i}"));
        }
        let reused = start.elapsed();
        let total_accepts = server.accepts.load(Ordering::SeqCst);

        eprintln!(
            "[conn-reuse measurement] {N} requests: fresh-dial-per-request {fresh:?} with {fresh_accepts} TCP accepts; pooled {reused:?} with {} accepts total ({} new)",
            total_accepts,
            total_accepts - fresh_accepts
        );
        assert_eq!(fresh_accepts, N);
        assert_eq!(total_accepts, N + 1);
        assert_eq!(pool.stats().reuse_hits as usize, N - 1);
        assert_eq!(server.requests.load(Ordering::SeqCst), 2 * N);
    }
}
