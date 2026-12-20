//! One structured line per guest network request, with status and timing.
//!
//! Every line is a single newline-terminated record of space separated
//! `key=value` fields:
//!
//! ```text
//! wineglass net request method=GET scheme=https host=example.com path=/api/items status=200 bytes=1234 ms=87
//! ```
//!
//! A transport failure (no HTTP response was produced) is logged with
//! `status=0` and an `error="..."` field, so a log reader can always key off
//! `status` and still see why the request never completed:
//!
//! ```text
//! wineglass net request method=POST scheme=https host=example.com path=/v1/ping status=0 bytes=0 ms=12 error="network I/O error: connection refused"
//! ```
//!
//! Privacy and robustness rules baked into the format:
//! - The query string is dropped: it routinely carries session tokens, search
//!   terms and other guest data that must not be written to device logs.
//! - URL userinfo (`user:pass@host`) is dropped; only the host survives.
//! - Values are truncated to [`MAX_VALUE`] characters and every control
//!   character is escaped, so a hostile server or guest string cannot forge or
//!   split log records.
//!
//! The logger has no dependency on the rest of the crate: it is pure `std`
//! (`Instant`, `fmt`) so it can be unit tested in isolation and so a caller can
//! wrap any transport, not just the mediated HTTP path.

use std::fmt::Display;
use std::time::Instant;

/// Longest value kept for a single field before truncation.
pub const MAX_VALUE: usize = 96;

/// Marker prefix of every record, stable for log filtering.
pub const RECORD_PREFIX: &str = "wineglass net request";

/// An in-flight guest request being timed and described.
///
/// Create it immediately before the request is sent and consume it with
/// [`RequestStart::finish_ok`] or [`RequestStart::finish_error`] afterwards;
/// exactly one line is emitted per value created.
pub struct RequestStart {
    method: String,
    scheme: String,
    host: String,
    path: String,
    started: Instant,
}

impl RequestStart {
    /// Start timing a request described by `method` and `url`.
    pub fn new(method: &str, url: &str) -> Self {
        let (scheme, host, path) = split_url(url);
        Self {
            method: sanitize(method),
            scheme,
            host,
            path,
            started: Instant::now(),
        }
    }

    /// Record a completed request with its HTTP status and response body size.
    pub fn finish_ok(self, status: u16, bytes: usize) {
        self.finish_ok_with(&mut |line| eprintln!("{line}"), status, bytes);
    }

    /// Record a request that produced no HTTP response.
    pub fn finish_error<E: Display + ?Sized>(self, error: &E) {
        self.finish_error_with(&mut |line| eprintln!("{line}"), error);
    }

    /// [`RequestStart::finish_ok`] with an explicit sink, used by tests.
    pub fn finish_ok_with(self, sink: &mut dyn FnMut(&str), status: u16, bytes: usize) {
        let line = self.render(status, bytes, None);
        sink(&line);
    }

    /// [`RequestStart::finish_error`] with an explicit sink, used by tests.
    pub fn finish_error_with<E: Display + ?Sized>(self, sink: &mut dyn FnMut(&str), error: &E) {
        let line = self.render(0, 0, Some(&error.to_string()));
        sink(&line);
    }

    /// Milliseconds measured so far, exposed for callers that need the number.
    pub fn elapsed_ms(&self) -> u128 {
        self.started.elapsed().as_millis()
    }

    fn render(&self, status: u16, bytes: usize, error: Option<&str>) -> String {
        let mut line = String::with_capacity(160);
        line.push_str(RECORD_PREFIX);
        push_field(&mut line, "method", &self.method);
        push_field(&mut line, "scheme", &self.scheme);
        push_field(&mut line, "host", &self.host);
        push_field(&mut line, "path", &self.path);
        push_field(&mut line, "status", &status.to_string());
        push_field(&mut line, "bytes", &bytes.to_string());
        push_field(&mut line, "ms", &self.elapsed_ms().to_string());
        if let Some(error) = error {
            push_field(&mut line, "error", error);
        }
        line
    }
}

/// Split a URL into `(scheme, host, path)`, discarding userinfo and the query.
///
/// Anything unparseable is kept as trimmed text rather than dropped, so a
/// malformed guest URL still shows up in the log instead of vanishing.
fn split_url(raw: &str) -> (String, String, String) {
    let (scheme, rest) = match raw.split_once("://") {
        Some((scheme, rest)) => (scheme, rest),
        None => ("", raw),
    };
    let (authority, tail) = match rest.find(['/', '?', '#']) {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, ""),
    };
    let host = authority
        .rsplit_once('@')
        .map(|(_, host)| host)
        .unwrap_or(authority);
    let path = match tail.split(['?', '#']).next().unwrap_or("") {
        "" => "/",
        path => path,
    };
    (sanitize(scheme), sanitize(host), sanitize(path))
}

fn push_field(line: &mut String, key: &str, value: &str) {
    line.push(' ');
    line.push_str(key);
    line.push('=');
    let needs_quotes = value.is_empty() || value.chars().any(|c| c.is_whitespace() || c == '"');
    if !needs_quotes {
        line.push_str(value);
        return;
    }
    line.push('"');
    for c in value.chars() {
        match c {
            '"' => line.push_str("\\\""),
            '\\' => line.push_str("\\\\"),
            '\n' => line.push_str("\\n"),
            '\r' => line.push_str("\\r"),
            '\t' => line.push_str("\\t"),
            c if c.is_control() => line.push_str(&format!("\\u{{{:x}}}", c as u32)),
            c => line.push(c),
        }
    }
    line.push('"');
}

/// Escape control characters, collapse to one line and truncate to [`MAX_VALUE`].
fn sanitize(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(MAX_VALUE));
    for c in raw.chars() {
        if out.chars().count() >= MAX_VALUE {
            out.push('…');
            break;
        }
        match c {
            '\n' | '\r' | '\t' => out.push(' '),
            c if c.is_control() => out.push(' '),
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    fn capture_ok(method: &str, url: &str, status: u16, bytes: usize, delay_ms: u64) -> String {
        let mut lines = Vec::new();
        let start = RequestStart::new(method, url);
        std::thread::sleep(std::time::Duration::from_millis(delay_ms));
        start.finish_ok_with(&mut |line| lines.push(line.to_owned()), status, bytes);
        assert_eq!(lines.len(), 1, "exactly one line per request");
        lines.remove(0)
    }

    fn field<'a>(line: &'a str, key: &str) -> Option<&'a str> {
        let needle = format!(" {key}=");
        let start = line.find(&needle)? + needle.len();
        let rest = &line[start..];
        if let Some(rest) = rest.strip_prefix('"') {
            let end = rest.find('"')?;
            Some(&rest[..end])
        } else {
            Some(rest.split(' ').next().unwrap_or(""))
        }
    }

    #[test]
    fn line_carries_method_host_path_status_bytes_and_timing() {
        let line = capture_ok("GET", "https://example.com/api/items", 200, 1234, 5);
        assert!(line.starts_with(RECORD_PREFIX), "{line}");
        assert_eq!(field(&line, "method"), Some("GET"));
        assert_eq!(field(&line, "scheme"), Some("https"));
        assert_eq!(field(&line, "host"), Some("example.com"));
        assert_eq!(field(&line, "path"), Some("/api/items"));
        assert_eq!(field(&line, "status"), Some("200"));
        assert_eq!(field(&line, "bytes"), Some("1234"));
        let ms: u64 = field(&line, "ms").unwrap().parse().expect("ms is a number");
        assert!(ms >= 5, "measured at least the 5ms delay, got {ms}ms");
        assert!(!line.contains('\n'), "record must be a single line: {line}");
    }

    #[test]
    fn query_string_and_userinfo_never_reach_the_log() {
        let line = capture_ok(
            "POST",
            "https://user:hunter2@api.example.com/oauth/token?access_token=SECRET&q=42",
            200,
            10,
            0,
        );
        assert_eq!(field(&line, "host"), Some("api.example.com"));
        assert_eq!(field(&line, "path"), Some("/oauth/token"));
        assert!(!line.contains("SECRET"), "{line}");
        assert!(!line.contains("hunter2"), "{line}");
        assert!(!line.contains("access_token"), "{line}");
    }

    #[test]
    fn transport_error_logs_status_zero_plus_reason() {
        let mut lines = Vec::new();
        let start = RequestStart::new("GET", "https://example.com/down");
        start.finish_error_with(
            &mut |line| lines.push(line.to_owned()),
            "connection refused",
        );
        assert_eq!(lines.len(), 1);
        let line = &lines[0];
        assert_eq!(field(line, "status"), Some("0"), "{line}");
        assert_eq!(field(line, "error"), Some("connection refused"), "{line}");
        assert_eq!(field(line, "host"), Some("example.com"));
    }

    #[test]
    fn hostile_values_cannot_forge_or_split_records() {
        let line = capture_ok(
            "GET",
            "https://evil.test/a\nwineglass net request host=forged status=200",
            200,
            0,
            0,
        );
        assert_eq!(line.lines().count(), 1, "newline was not escaped: {line}");
        // The payload survives only as inert text inside the quoted path value;
        // the record itself is still one line keyed by the real host.
        assert!(!line.contains('\n'), "{line}");
        // The real status field is the last one in the record; the injected
        // look-alike sits inertly inside the quoted path value.
        let tail = &line[line.rfind(" status=").expect("status field")..];
        assert!(tail.starts_with(" status=200 "), "{line}");
        assert_eq!(field(&line, "host"), Some("evil.test"));
        // Overlong input is truncated rather than allowed to dominate the log.
        let long = format!("https://example.com/{}", "a".repeat(500));
        let line = capture_ok("GET", &long, 200, 0, 0);
        assert!(
            line.chars().count() < 400,
            "line not bounded: {} chars",
            line.chars().count()
        );
    }

    #[test]
    fn real_http_exchange_is_logged_with_status_and_timing() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut buf = [0u8; 1024];
            let _ = socket.read(&mut buf);
            // A real, deliberately slow response so the timing field is non-zero.
            std::thread::sleep(std::time::Duration::from_millis(20));
            let _ = socket.write_all(
                b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        });

        let url = format!("http://{addr}/health?probe=1");
        let start = RequestStart::new("GET", &url);

        // Minimal real HTTP/1.1 client, standing in for the mediated transport
        // closure the host wires in: same begin -> send -> finish shape.
        let mut stream = std::net::TcpStream::connect(addr).unwrap();
        stream
            .write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).unwrap();
        let head = String::from_utf8_lossy(&raw);
        let status: u16 = head
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .expect("status line");

        let mut lines = Vec::new();
        start.finish_ok_with(&mut |line| lines.push(line.to_owned()), status, 0);
        server.join().unwrap();

        assert_eq!(status, 204);
        assert_eq!(lines.len(), 1);
        let line = &lines[0];
        assert_eq!(field(line, "status"), Some("204"), "{line}");
        let expected_host = format!("127.0.0.1:{}", addr.port());
        assert_eq!(field(line, "host"), Some(expected_host.as_str()));
        let ms: u64 = field(line, "ms").unwrap().parse().unwrap();
        assert!(
            ms >= 20,
            "timing must cover the real round trip, got {ms}ms"
        );
        assert!(!line.contains("probe=1"), "query dropped: {line}");
    }
}
