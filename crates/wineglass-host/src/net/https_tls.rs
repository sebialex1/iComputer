//! In-process HTTPS hop for platforms that ship no OS curl.
//!
//! The guest's request reaches this module only after the URL was validated,
//! the hostname resolved once through the bounded resolver, every answer
//! checked against the network policy, and the exact numeric route authorized.
//! This transport therefore dials the pinned address it is handed and never
//! resolves anything itself, exactly like the curl path does with `--resolve`.
//! The URL hostname is still what the certificate must match, so pinning the
//! route cannot weaken TLS verification.
use super::https::{Hop, MAX_RESPONSE_BODY, MAX_RESPONSE_HEADERS_BYTES};
use super::NetworkError;
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

const CONNECT_TIME: Duration = Duration::from_secs(10);
const READ_CHUNK: usize = 16 * 1024;
const LOG_LIMIT: usize = 256;

pub(super) fn run(hop: Hop) -> Result<Vec<u8>, NetworkError> {
    let mut trace = Trace::new(&hop);
    match exchange(&hop, &mut trace) {
        Ok(response) => {
            trace.status = status_of(&response);
            trace.bytes = response.len();
            trace.emit(None);
            Ok(response)
        }
        Err(error) => {
            trace.emit(Some(&error));
            Err(error)
        }
    }
}

fn exchange(hop: &Hop, trace: &mut Trace) -> Result<Vec<u8>, NetworkError> {
    let server_name = server_name(hop)?;
    let address = SocketAddr::new(hop.address, hop.port);
    let stream = TcpStream::connect_timeout(&address, hop.time.min(CONNECT_TIME))
        .map_err(|error| failed("HTTPS connection failed", error))?;
    let _ = stream.set_nodelay(true);
    stream
        .set_read_timeout(Some(hop.time))
        .map_err(|error| failed("HTTPS socket setup failed", error))?;
    stream
        .set_write_timeout(Some(hop.time))
        .map_err(|error| failed("HTTPS socket setup failed", error))?;
    let connection = ClientConnection::new(shared_config().clone(), server_name)
        .map_err(|error| failed("HTTPS client setup failed", error))?;
    let mut stream = StreamOwned::new(connection, stream);
    let deadline = Instant::now() + hop.time;
    // Complete the handshake on its own so a certificate, SNI or protocol
    // failure is distinguishable from a later transfer failure.
    if let Err(error) = handshake(&mut stream, deadline) {
        trace.handshake = "fail";
        return Err(error);
    }
    trace.handshake = "ok";
    let request = super::https::serialize_request(hop);
    stream
        .write_all(&request)
        .map_err(|error| failed("HTTPS request could not be sent", error))?;
    stream
        .flush()
        .map_err(|error| failed("HTTPS request could not be sent", error))?;
    read_response(
        &mut stream,
        MAX_RESPONSE_BODY + MAX_RESPONSE_HEADERS_BYTES,
        deadline,
        &hop.method,
    )
}

fn handshake(
    stream: &mut StreamOwned<ClientConnection, TcpStream>,
    deadline: Instant,
) -> Result<(), NetworkError> {
    while stream.conn.is_handshaking() {
        match stream.conn.complete_io(&mut stream.sock) {
            Ok(_) => {}
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error)
                if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut)
                    || Instant::now() >= deadline =>
            {
                return Err(unavailable("HTTPS TLS handshake timed out"))
            }
            Err(error) => {
                return Err(NetworkError::TlsUnavailable(format!(
                    "HTTPS TLS handshake failed: {}",
                    bounded(&error.to_string())
                )))
            }
        }
    }
    Ok(())
}

fn read_response(
    stream: &mut StreamOwned<ClientConnection, TcpStream>,
    cap: usize,
    deadline: Instant,
    method: &str,
) -> Result<Vec<u8>, NetworkError> {
    let mut response = Vec::new();
    let mut scanner = Scanner::new();
    let mut chunk = vec![0u8; READ_CHUNK];
    loop {
        if Instant::now() >= deadline {
            return Err(unavailable("HTTPS transfer timed out"));
        }
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => {
                response.extend_from_slice(&chunk[..read]);
                if response.len() > cap {
                    return Err(unavailable("HTTPS response exceeds the size limit"));
                }
                // A keep-alive peer may never close, so stop as soon as the
                // response's own framing says it is complete.
                if scanner.complete(&response, method) {
                    break;
                }
            }
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error)
                if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
            {
                return Err(unavailable("HTTPS transfer timed out"))
            }
            // Some servers close the TCP stream without a TLS close_notify.
            // Keep what was read; the framing check validates completeness.
            Err(error) if error.kind() == ErrorKind::UnexpectedEof => break,
            Err(error) => return Err(failed("HTTPS transfer failed", error)),
        }
    }
    normalize(response, method)
}

/// Response body framing advertised by the headers.
#[derive(Clone, Copy)]
enum Framing {
    /// HEAD, 204 and 304 responses never carry a body.
    Bare,
    Length(usize),
    Chunked,
    UntilEof,
}

/// Detects completion of a growing response without rescanning it from the
/// start on every read: the chunk cursor remembers where parsing stopped, so
/// the whole check costs linear work over the response.
struct Scanner {
    body: Option<(usize, Framing)>,
    chunk: ChunkCursor,
}

impl Scanner {
    fn new() -> Self {
        Self {
            body: None,
            chunk: ChunkCursor { offset: 0, done: false },
        }
    }

    fn complete(&mut self, response: &[u8], method: &str) -> bool {
        if self.body.is_none() {
            let Some(framing) = frame(response, method) else {
                return false;
            };
            self.body = Some(framing);
        }
        let Some((start, framing)) = self.body else {
            return false;
        };
        let body = &response[start..];
        match framing {
            Framing::Bare => true,
            Framing::Length(length) => body.len() >= length,
            Framing::Chunked => self.chunk.advance(body),
            Framing::UntilEof => false,
        }
    }
}

/// Parses chunk headers forward, keeping the offset of the next unparsed chunk
/// so a partial body is never rescanned.
struct ChunkCursor {
    offset: usize,
    done: bool,
}

impl ChunkCursor {
    fn advance(&mut self, body: &[u8]) -> bool {
        while !self.done {
            let Some(rel) = find(&body[self.offset..], b"\r\n") else {
                return false;
            };
            let size_line = &body[self.offset..self.offset + rel];
            let Some(size) = std::str::from_utf8(size_line.split(|&b| b == b';').next().unwrap())
                .ok()
                .and_then(|text| usize::from_str_radix(text.trim(), 16).ok())
            else {
                return false;
            };
            let data = self.offset + rel + 2;
            if size == 0 {
                // Trailers, then an empty line, end the message.
                let mut at = data;
                loop {
                    let Some(trailer) = find(&body[at..], b"\r\n") else {
                        return false;
                    };
                    if trailer == 0 {
                        self.done = true;
                        return true;
                    }
                    at += trailer + 2;
                }
            }
            let end = match data.checked_add(size) {
                Some(end) => end,
                None => return false,
            };
            let Some(next) = end.checked_add(2) else {
                return false;
            };
            if body.len() < next {
                return false;
            }
            self.offset = next;
        }
        true
    }
}

/// Splits the response into its header block end and the framing it announces.
/// Informational 1xx blocks are skipped the same way the response parser does.
fn frame(response: &[u8], method: &str) -> Option<(usize, Framing)> {
    let limit = response.len().min(MAX_RESPONSE_HEADERS_BYTES);
    let mut base = 0usize;
    loop {
        let end = base + find(&response[base..limit], b"\r\n\r\n")?;
        let head_end = end + 4;
        let head = &response[base..end];
        let mut lines = head.split(|&byte| byte == b'\n');
        let status = status_code(lines.next()?)?;
        if (100..200).contains(&status) {
            base = head_end;
            if base >= limit {
                return Some((head_end, Framing::UntilEof));
            }
            continue;
        }
        if method == "HEAD" || matches!(status, 204 | 304) {
            return Some((head_end, Framing::Bare));
        }
        let mut chunked = false;
        let mut length = None;
        for line in lines {
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            let Some(colon) = line.iter().position(|&byte| byte == b':') else {
                continue;
            };
            let name = &line[..colon];
            let value = trim_space(&line[colon + 1..]);
            if name.eq_ignore_ascii_case(b"transfer-encoding")
                && value
                    .split(|&byte| byte == b',')
                    .any(|token| trim_space(token).eq_ignore_ascii_case(b"chunked"))
            {
                chunked = true;
            }
            if name.eq_ignore_ascii_case(b"content-length") {
                length = std::str::from_utf8(value)
                    .ok()
                    .and_then(|text| text.trim().parse::<usize>().ok());
            }
        }
        let framing = if chunked {
            Framing::Chunked
        } else if let Some(length) = length {
            Framing::Length(length)
        } else {
            Framing::UntilEof
        };
        return Some((head_end, framing));
    }
}

/// The shared response parser assumes curl already removed chunked transfer
/// coding. This transport reads raw HTTP/1.1, so the body is decoded here and
/// the header block is handed on unchanged.
fn normalize(response: Vec<u8>, method: &str) -> Result<Vec<u8>, NetworkError> {
    let Some((head_end, framing)) = frame(&response, method) else {
        return Ok(response);
    };
    match framing {
        Framing::Bare | Framing::UntilEof => Ok(response),
        Framing::Chunked => {
            let decoded = chunked_body(&response[head_end..])
                .ok_or_else(|| unavailable("HTTPS chunked response was malformed"))?;
            let mut out = Vec::with_capacity(head_end + decoded.len());
            out.extend_from_slice(&response[..head_end]);
            out.extend_from_slice(&decoded);
            Ok(out)
        }
        Framing::Length(length) => {
            let body = &response[head_end..];
            if body.len() < length {
                return Err(unavailable("HTTPS response ended before its content length"));
            }
            let mut out = Vec::with_capacity(head_end + length);
            out.extend_from_slice(&response[..head_end]);
            out.extend_from_slice(&body[..length]);
            Ok(out)
        }
    }
}

/// Decodes a complete chunked body, or returns `None` while it is still
/// incomplete or already malformed.
fn chunked_body(body: &[u8]) -> Option<Vec<u8>> {
    let mut offset = 0usize;
    let mut decoded = Vec::new();
    loop {
        let line_end = offset + find(&body[offset..], b"\r\n")?;
        let size_line = &body[offset..line_end];
        let size_text = std::str::from_utf8(size_line.split(|&b| b == b';').next()?).ok()?;
        let size = usize::from_str_radix(size_text.trim(), 16).ok()?;
        offset = line_end + 2;
        if size == 0 {
            // Skip any trailer section; an empty line ends the message.
            loop {
                let end = offset + find(&body[offset..], b"\r\n")?;
                if end == offset {
                    return Some(decoded);
                }
                offset = end + 2;
            }
        }
        if size > MAX_RESPONSE_BODY {
            return None;
        }
        let end = offset.checked_add(size)?;
        if end.checked_add(2)? > body.len() || &body[end..end + 2] != b"\r\n" {
            return None;
        }
        decoded.extend_from_slice(&body[offset..end]);
        if decoded.len() > MAX_RESPONSE_BODY {
            return None;
        }
        offset = end + 2;
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|window| window == needle)
}

fn trim_space(bytes: &[u8]) -> &[u8] {
    let start = bytes
        .iter()
        .position(|byte| !byte.is_ascii_whitespace())
        .unwrap_or(bytes.len());
    let end = bytes
        .iter()
        .rposition(|byte| !byte.is_ascii_whitespace())
        .map_or(start, |last| last + 1);
    &bytes[start..end]
}

fn status_code(line: &[u8]) -> Option<u16> {
    let line = std::str::from_utf8(line).ok()?;
    let mut parts = line.split_ascii_whitespace();
    if !parts.next()?.starts_with("HTTP/1.") {
        return None;
    }
    parts.next()?.parse().ok()
}

fn status_of(response: &[u8]) -> Option<u16> {
    let end = find(response, b"\r\n")?;
    status_code(&response[..end])
}

/// The certificate is verified against the URL hostname, or against the
/// literal address when the guest asked for one; the pinned route decides only
/// where the bytes are sent.
fn server_name(hop: &Hop) -> Result<ServerName<'static>, NetworkError> {
    let name = hop
        .name
        .clone()
        .unwrap_or_else(|| hop.address.to_string());
    ServerName::try_from(name.trim_end_matches('.').to_owned())
        .map_err(|_| NetworkError::InvalidUrl("invalid HTTPS server name".into()))
}

fn shared_config() -> &'static Arc<ClientConfig> {
    static CONFIG: OnceLock<Arc<ClientConfig>> = OnceLock::new();
    CONFIG.get_or_init(|| {
        let roots = RootCertStore {
            roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
        };
        // The ring provider is deprecated only for lacking post-quantum key
        // exchange; its classical groups are what mainstream servers negotiate
        // today, and this build enables no other provider.
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut config = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("ring provider supports the default protocol versions")
            .with_root_certificates(roots)
            .with_no_client_auth();
        // This client speaks HTTP/1.1 only, so say so and leave no room for a
        // server to infer another protocol from its own ALPN preference.
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        Arc::new(config)
    })
}

fn unavailable(message: &'static str) -> NetworkError {
    NetworkError::TlsUnavailable(message.into())
}

/// A transport failure keeps its I/O error kind, which is what tells a device
/// log a refused connection from a reset or an unreachable route. The text is
/// bounded like every other diagnostic detail.
fn failed(context: &str, detail: impl std::fmt::Display) -> NetworkError {
    NetworkError::TlsUnavailable(format!("{context}: {}", bounded(&detail.to_string())))
}

/// Keeps one diagnostic detail to a printable, fixed-size fragment: error
/// text may reach a log, never a header or body.
fn bounded(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control())
        .take(120)
        .collect()
}

/// One always-on line per hop, so a device log shows whether the request was
/// attempted, which host and method it used, whether TLS completed, and how it
/// ended. Host, method, status and sizes only: never a path, query, header or
/// body byte. Capped so a looping guest cannot flood the log.
struct Trace {
    host: String,
    port: u16,
    method: String,
    handshake: &'static str,
    status: Option<u16>,
    bytes: usize,
}

impl Trace {
    fn new(hop: &Hop) -> Self {
        Self {
            host: hop
                .name
                .clone()
                .unwrap_or_else(|| hop.address.to_string()),
            port: hop.port,
            method: hop.method.clone(),
            handshake: "none",
            status: None,
            bytes: 0,
        }
    }

    fn emit(&self, error: Option<&NetworkError>) {
        static EMITTED: AtomicUsize = AtomicUsize::new(0);
        if EMITTED.fetch_add(1, Ordering::Relaxed) >= LOG_LIMIT {
            return;
        }
        match error {
            None => eprintln!(
                "[wineglass:guest-https] transport=tls host={} port={} method={} handshake={} status={} bytes={}",
                self.host,
                self.port,
                self.method,
                self.handshake,
                match self.status {
                    Some(status) => status.to_string(),
                    None => "none".to_owned(),
                },
                self.bytes,
            ),
            Some(error) => eprintln!(
                "[wineglass:guest-https] transport=tls host={} port={} method={} handshake={} error={} detail=\"{}\"",
                self.host,
                self.port,
                self.method,
                self.handshake,
                error_class(error),
                bounded(&error.to_string()),
            ),
        }
    }
}

fn error_class(error: &NetworkError) -> &'static str {
    match error {
        NetworkError::BlockedByPolicy(_) => "BlockedByPolicy",
        NetworkError::InvalidUrl(_) => "InvalidUrl",
        NetworkError::TlsUnavailable(_) => "TlsUnavailable",
        NetworkError::Io(_) => "Io",
        NetworkError::TooManyRedirects => "TooManyRedirects",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn response(head: &str, body: &[u8]) -> Vec<u8> {
        [head.as_bytes(), body].concat()
    }

    #[test]
    fn detects_chunked_framing_and_decodes_the_body() {
        let raw = response(
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: keep-alive\r\n\r\n",
            b"5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n",
        );
        let mut scanner = Scanner::new();
        assert!(scanner.complete(&raw, "GET"));
        let normalized = normalize(raw, "GET").unwrap();
        assert!(normalized.ends_with(b"\r\n\r\nhello world"));
    }

    #[test]
    fn chunked_body_is_incomplete_until_the_terminating_chunk() {
        let head = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n";
        let mut scanner = Scanner::new();
        let partial = response(head, b"5\r\nhello\r\n");
        assert!(!scanner.complete(&partial, "GET"));
        let complete = response(head, b"5\r\nhello\r\n0\r\n\r\n");
        assert!(scanner.complete(&complete, "GET"));
    }

    #[test]
    fn content_length_framing_stops_at_the_declared_length() {
        let raw = response(
            "HTTP/1.1 403 Forbidden\r\nContent-Length: 4\r\n\r\n",
            b"wxyz extra",
        );
        let mut scanner = Scanner::new();
        assert!(scanner.complete(&raw, "GET"));
        let normalized = normalize(raw, "GET").unwrap();
        assert!(normalized.ends_with(b"\r\n\r\nwxyz"));
    }

    #[test]
    fn head_and_204_responses_are_complete_at_the_header_end() {
        for (method, head) in [
            ("HEAD", "HTTP/1.1 200 OK\r\nContent-Length: 99\r\n\r\n"),
            ("GET", "HTTP/1.1 204 No Content\r\n\r\n"),
        ] {
            let raw = response(head, b"");
            let mut scanner = Scanner::new();
            assert!(scanner.complete(&raw, method));
            assert_eq!(normalize(raw, method).unwrap().len(), head.len());
        }
    }

    #[test]
    fn informational_responses_are_skipped() {
        let raw = response(
            "HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n",
            b"ok",
        );
        let (end, framing) = frame(&raw, "POST").unwrap();
        assert!(matches!(framing, Framing::Length(2)));
        assert_eq!(&raw[end..], b"ok");
    }

    #[test]
    fn chunked_progress_survives_arbitrary_read_boundaries() {
        let head = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n";
        let mut body = Vec::new();
        for _ in 0..64 {
            body.extend_from_slice(b"40\r\n");
            body.extend_from_slice(&[b'z'; 64]);
            body.extend_from_slice(b"\r\n");
        }
        body.extend_from_slice(b"0\r\nX-Trailer: v\r\n\r\n");
        let raw = response(head, &body);
        let mut scanner = Scanner::new();
        let mut fed = 0usize;
        while fed < raw.len() {
            fed = (fed + 37).min(raw.len());
            let done = scanner.complete(&raw[..fed], "GET");
            assert_eq!(done, fed == raw.len(), "completed early or late at {fed}");
        }
        let normalized = normalize(raw, "GET").unwrap();
        assert_eq!(normalized.len() - head.len(), 64 * 64);
    }
}
