//! Case-insensitive HTTP/1.1 response headers.
//!
//! HTTP field names are case-insensitive (RFC 9110 §5.1) but servers emit
//! every casing: `Content-Type`, `content-type`, `CF-RAY`, `alt-svc`. The
//! guest-visible header set must preserve the server's original casing
//! (`NSHTTPURLResponse.allHeaderFields`, `CFHTTPMessageCopyAllHeaderFields`)
//! while every lookup by the guest must match regardless of case.
//!
//! [`HeaderCase`] stores `(name, value)` pairs in wire order with their
//! original spelling and resolves lookups with ASCII case folding. Repeated
//! fields (notably `Set-Cookie`, which must not be comma-folded) are kept as
//! separate entries and reachable through [`HeaderCase::get_all`].
//!
//! [`parse_head`] parses a response head (status line plus field lines) from
//! the bytes a transport already buffered. It is independent of the transport
//! so the curl path, the in-process TLS path and the tests all parse headers
//! the same way. Field names are validated against the same token set the
//! request side uses in `https.rs`, and obs-fold continuation lines are
//! rejected rather than reinterpreted.

use std::collections::HashMap;
use std::fmt;

/// Upper bound on fields in one response head. `https.rs` bounds a head by
/// bytes only, so this is a secondary guard against a pathological count
/// inside the byte budget; at 256 it is far above anything a real server
/// sends (a 64 KiB budget holds at most ~16k four-byte fields).
pub const MAX_RESPONSE_HEADERS: usize = 256;
/// Upper bound on the header block (status line plus fields, excluding the
/// terminating blank line). Matches `MAX_RESPONSE_HEADERS_BYTES`.
pub const MAX_RESPONSE_HEAD_BYTES: usize = 64 * 1024;

const OWS: [char; 2] = [' ', '\t'];

fn header_token(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_".contains(&b) || matches!(b, 0x60 | b'|' | b'~')
}

/// Why a response head could not be parsed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeaderParseError {
    /// No `\r\n\r\n` terminator inside the size budget.
    Incomplete,
    /// The first line is not an `HTTP/1.0` or `HTTP/1.1` status line.
    BadStatusLine,
    /// The status code is not three digits in 100..=599.
    BadStatusCode,
    /// A field line has no colon, an invalid name, an illegal value byte, or
    /// is an obs-fold continuation line.
    BadHeader,
    /// More fields than [`MAX_RESPONSE_HEADERS`].
    TooManyHeaders,
    /// A `101 Switching Protocols` response. The transport never upgrades and
    /// the guest must not be handed a socket the host no longer parses.
    UpgradeDenied,
    /// A redirect status. `https.rs` re-validates redirect targets against the
    /// network policy before following them, so the response parser refuses to
    /// surface one as a final response.
    RedirectDenied,
    /// More than [`MAX_INFORMATIONAL_RESPONSES`] `1xx` heads in a row.
    TooManyInformational,
}

/// How many `1xx` informational heads are skipped before giving up. Matches
/// the loop bound in `parse_response` in `https.rs`.
pub const MAX_INFORMATIONAL_RESPONSES: usize = 8;

impl HeaderParseError {
    /// The exact message `https.rs` reports for this failure today, so the
    /// parser can be swapped in without changing what the host logs.
    pub fn transport_message(&self) -> &'static str {
        match self {
            Self::Incomplete | Self::TooManyHeaders => "invalid or oversized HTTPS response header",
            Self::BadStatusLine | Self::BadStatusCode => "invalid HTTPS response status line",
            Self::BadHeader => "invalid HTTPS response header",
            Self::UpgradeDenied => "HTTPS protocol upgrades are disabled",
            Self::RedirectDenied => "HTTPS redirects are disabled",
            Self::TooManyInformational => "too many informational HTTPS responses",
        }
    }
}

impl fmt::Display for HeaderParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::Incomplete => "response header block is incomplete",
            Self::BadStatusLine => "invalid HTTP response status line",
            Self::BadStatusCode => "invalid HTTP response status code",
            Self::BadHeader => "invalid HTTP response header",
            Self::TooManyHeaders => "too many HTTP response headers",
            Self::UpgradeDenied => "HTTPS protocol upgrades are disabled",
            Self::RedirectDenied => "HTTPS redirects are disabled",
            Self::TooManyInformational => "too many informational HTTP responses",
        };
        f.write_str(message)
    }
}

/// Response headers with their original spelling and case-insensitive lookup.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HeaderCase {
    /// Wire order, server casing preserved.
    entries: Vec<(String, String)>,
}

impl HeaderCase {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            entries: Vec::with_capacity(capacity),
        }
    }

    /// Build from pairs, preserving order and case. Repeated names are kept.
    pub fn from_pairs<I, N, V>(pairs: I) -> Self
    where
        I: IntoIterator<Item = (N, V)>,
        N: Into<String>,
        V: Into<String>,
    {
        Self {
            entries: pairs
                .into_iter()
                .map(|(name, value)| (name.into(), value.into()))
                .collect(),
        }
    }

    /// Rebuild from the lowercased map produced by the older parser. Names
    /// are sorted so iteration is deterministic; the original casing is lost,
    /// which is why [`parse_head`] keeps it.
    pub fn from_lowercase_map(map: &HashMap<String, String>) -> Self {
        let mut entries: Vec<(String, String)> =
            map.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        Self { entries }
    }

    /// First value for `name`, matched without regard to ASCII case.
    pub fn get(&self, name: &str) -> Option<&str> {
        self.entries
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// Every value for `name` in wire order (e.g. several `Set-Cookie`).
    pub fn get_all<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> + 'a {
        self.entries
            .iter()
            .filter(move |(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn contains(&self, name: &str) -> bool {
        self.get(name).is_some()
    }

    /// Replace the first field called `name` (any case), keeping its original
    /// spelling and position and dropping later duplicates. Returns the value
    /// that was replaced.
    pub fn insert(&mut self, name: &str, value: impl Into<String>) -> Option<String> {
        let value = value.into();
        match self
            .entries
            .iter()
            .position(|(k, _)| k.eq_ignore_ascii_case(name))
        {
            Some(at) => {
                let previous = std::mem::replace(&mut self.entries[at].1, value);
                let keep = self.entries[at].0.clone();
                let mut seen = false;
                self.entries.retain(|(k, _)| {
                    if k.eq_ignore_ascii_case(&keep) {
                        let first = !seen;
                        seen = true;
                        first
                    } else {
                        true
                    }
                });
                Some(previous)
            }
            None => {
                self.entries.push((name.to_owned(), value));
                None
            }
        }
    }

    /// Add a field without touching an existing one of the same name.
    pub fn append(&mut self, name: &str, value: impl Into<String>) {
        self.entries.push((name.to_owned(), value.into()));
    }

    /// Remove every field called `name` (any case), returning the first value.
    pub fn remove(&mut self, name: &str) -> Option<String> {
        let mut first = None;
        self.entries.retain(|(k, v)| {
            if k.eq_ignore_ascii_case(name) {
                if first.is_none() {
                    first = Some(v.clone());
                }
                false
            } else {
                true
            }
        });
        first
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Fields in wire order with the server's original casing.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.entries.iter().map(|(k, v)| (k.as_str(), v.as_str()))
    }

    /// Lowercased view for callers that still expect the flat map (last value
    /// wins, matching the previous parser's overwrite behaviour).
    pub fn to_lowercase_map(&self) -> HashMap<String, String> {
        let mut map = HashMap::with_capacity(self.entries.len());
        for (name, value) in &self.entries {
            map.insert(name.to_ascii_lowercase(), value.clone());
        }
        map
    }
}

impl<'a> IntoIterator for &'a HeaderCase {
    type Item = (&'a str, &'a str);
    type IntoIter = Box<dyn Iterator<Item = (&'a str, &'a str)> + 'a>;

    fn into_iter(self) -> Self::IntoIter {
        Box::new(self.iter())
    }
}

/// A parsed response head: status code plus case-insensitive headers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResponseHead {
    pub status_code: u16,
    pub headers: HeaderCase,
}

/// Parse a response head from `input`, returning it with the byte offset where
/// the body starts (just past the terminating `\r\n\r\n`).
///
/// Informational `1xx` responses are surfaced as-is; the caller decides
/// whether to skip them, exactly as `parse_response` in `https.rs` does today.
pub fn parse_head(input: &[u8]) -> Result<(ResponseHead, usize), HeaderParseError> {
    let cap = input.len().min(MAX_RESPONSE_HEAD_BYTES);
    let end = input[..cap]
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or(HeaderParseError::Incomplete)?;
    let head = String::from_utf8_lossy(&input[..end]);
    let body_start = end + 4;

    let mut lines = head.split("\r\n");
    let mut status = lines.next().unwrap_or("").split_ascii_whitespace();
    if !matches!(status.next(), Some("HTTP/1.1" | "HTTP/1.0")) {
        return Err(HeaderParseError::BadStatusLine);
    }
    let status_code = status
        .next()
        .filter(|s| s.len() == 3 && s.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|s| s.parse::<u16>().ok())
        .filter(|code| (100..=599).contains(code))
        .ok_or(HeaderParseError::BadStatusCode)?;

    let mut headers = HeaderCase::new();
    for line in lines {
        if line.starts_with(OWS) {
            // RFC 9110 §5.2 obs-fold: rejected, not silently joined.
            return Err(HeaderParseError::BadHeader);
        }
        let (name, value) = line.split_once(':').ok_or(HeaderParseError::BadHeader)?;
        if name.is_empty() || !name.bytes().all(header_token) {
            return Err(HeaderParseError::BadHeader);
        }
        let value = value.trim_matches(OWS);
        if value.bytes().any(|b| (b < 0x20 && b != b'\t') || b == 0x7f) {
            return Err(HeaderParseError::BadHeader);
        }
        if headers.len() == MAX_RESPONSE_HEADERS {
            return Err(HeaderParseError::TooManyHeaders);
        }
        headers.append(name, value);
    }

    Ok((
        ResponseHead {
            status_code,
            headers,
        },
        body_start,
    ))
}

/// Parse the head the host will actually act on, applying the same policy as
/// `parse_response` in `https.rs`: skip `1xx` informational responses (up to
/// [`MAX_INFORMATIONAL_RESPONSES`]), refuse `101` upgrades, and refuse
/// redirects because the caller re-validates redirect targets against the
/// network policy. Returns the final head and the offset where its body
/// starts.
///
/// The `Transfer-Encoding` field is preserved here rather than dropped: the
/// body is already de-chunked by the transport before this point, so a caller
/// that builds the guest-visible map must decide the policy, exactly as
/// `https.rs` drops the field today. See [`HeaderCase::remove`].
pub fn parse_response_head(input: &[u8]) -> Result<(ResponseHead, usize), HeaderParseError> {
    let mut offset = 0usize;
    for _ in 0..MAX_INFORMATIONAL_RESPONSES {
        let (head, consumed) = parse_head(&input[offset..])?;
        offset += consumed;
        match head.status_code {
            101 => return Err(HeaderParseError::UpgradeDenied),
            301 | 302 | 303 | 305 | 307 | 308 => return Err(HeaderParseError::RedirectDenied),
            code if code < 200 => continue,
            _ => return Ok((head, offset)),
        }
    }
    Err(HeaderParseError::TooManyInformational)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lookup_ignores_ascii_case_in_both_directions() {
        let headers = HeaderCase::from_pairs([
            ("Content-Type", "text/html; charset=utf-8"),
            ("CF-RAY", "a6d187bccdd7e3d8-OTP"),
            ("alt-svc", "h3=\":443\"; ma=86400"),
        ]);
        for name in [
            "content-type",
            "Content-Type",
            "CONTENT-TYPE",
            "cOnTeNt-TyPe",
        ] {
            assert_eq!(
                headers.get(name),
                Some("text/html; charset=utf-8"),
                "{name}"
            );
        }
        for name in ["cf-ray", "CF-Ray", "Cf-RaY"] {
            assert_eq!(headers.get(name), Some("a6d187bccdd7e3d8-OTP"), "{name}");
        }
        assert_eq!(headers.get("ALT-SVC"), Some("h3=\":443\"; ma=86400"));
        assert_eq!(headers.get("missing"), None);
    }

    #[test]
    fn original_server_spelling_survives_parsing() {
        let wire = "HTTP/1.1 200 OK\r\nDate: Sun, 20 Dec 2026 20:52:20 GMT\r\nContent-Type: text/html\r\nCF-RAY: abc-OTP\r\n\r\nbody";
        let (head, offset) = parse_head(wire.as_bytes()).unwrap();
        assert_eq!(head.status_code, 200);
        assert_eq!(offset, wire.find("\r\n\r\n").unwrap() + 4);
        assert_eq!(&wire[offset..], "body");
        assert_eq!(
            head.headers.iter().collect::<Vec<_>>(),
            [
                ("Date", "Sun, 20 Dec 2026 20:52:20 GMT"),
                ("Content-Type", "text/html"),
                ("CF-RAY", "abc-OTP"),
            ]
        );
        assert_eq!(head.headers.get("cf-ray"), Some("abc-OTP"));
    }

    #[test]
    fn repeated_fields_stay_separate_and_reachable() {
        let wire = "HTTP/1.1 200 OK\r\nSet-Cookie: a=1; Path=/\r\nSet-Cookie: b=2; Path=/\r\nContent-Length: 0\r\n\r\n";
        let (head, _) = parse_head(wire.as_bytes()).unwrap();
        assert_eq!(head.headers.len(), 3);
        assert_eq!(head.headers.get("set-cookie"), Some("a=1; Path=/"));
        assert_eq!(
            head.headers.get_all("SET-COOKIE").collect::<Vec<_>>(),
            ["a=1; Path=/", "b=2; Path=/"]
        );
    }

    #[test]
    fn insert_replaces_regardless_of_case_without_duplicating() {
        let mut headers = HeaderCase::from_pairs([("Content-Length", "10"), ("X-Keep", "k")]);
        assert_eq!(headers.insert("content-length", "7"), Some("10".to_owned()));
        assert_eq!(headers.len(), 2);
        assert_eq!(headers.get("CONTENT-LENGTH"), Some("7"));
        assert_eq!(headers.iter().next(), Some(("Content-Length", "7")));
        assert_eq!(headers.insert("X-New", "n"), None);
        assert_eq!(headers.len(), 3);
        assert_eq!(headers.get("x-new"), Some("n"));
    }

    #[test]
    fn remove_and_contains_fold_case() {
        let mut headers = HeaderCase::from_pairs([("X-Token", "t"), ("x-token", "u")]);
        assert!(headers.contains("X-TOKEN"));
        assert_eq!(headers.remove("x-ToKeN"), Some("t".to_owned()));
        assert!(!headers.contains("x-token"));
        assert!(headers.is_empty());
    }

    #[test]
    fn lowercase_map_round_trips_and_last_value_wins() {
        let mut headers =
            HeaderCase::from_pairs([("Content-Type", "a/b"), ("Content-Length", "1")]);
        headers.append("content-type", "c/d");
        let map = headers.to_lowercase_map();
        assert_eq!(map.get("content-type").map(String::as_str), Some("c/d"));
        assert_eq!(map.get("content-length").map(String::as_str), Some("1"));

        let rebuilt = HeaderCase::from_lowercase_map(&map);
        assert_eq!(rebuilt.get("CONTENT-TYPE"), Some("c/d"));
        assert_eq!(rebuilt.iter().next(), Some(("content-length", "1")));
    }

    #[test]
    fn rejects_malformed_heads_instead_of_guessing() {
        let cases = [
            (
                "HTTP/1.1 200 OK\r\nNoColon\r\n\r\n",
                HeaderParseError::BadHeader,
            ),
            (
                "HTTP/1.1 200 OK\r\n Bad: folded\r\n\r\n",
                HeaderParseError::BadHeader,
            ),
            (
                "HTTP/1.1 200 OK\r\nBad Name: x\r\n\r\n",
                HeaderParseError::BadHeader,
            ),
            (
                "HTTP/1.1 200 OK\r\nX: a\u{1}b\r\n\r\n",
                HeaderParseError::BadHeader,
            ),
            ("HTTP/2 200 OK\r\n\r\n", HeaderParseError::BadStatusLine),
            ("garbage\r\n\r\n", HeaderParseError::BadStatusLine),
            ("HTTP/1.1 abc OK\r\n\r\n", HeaderParseError::BadStatusCode),
            ("HTTP/1.1 700 OK\r\n\r\n", HeaderParseError::BadStatusCode),
            ("HTTP/1.1 200 OK\r\nX: y\r\n", HeaderParseError::Incomplete),
        ];
        for (wire, expected) in cases {
            assert_eq!(
                parse_head(wire.as_bytes()).unwrap_err(),
                expected,
                "{wire:?}"
            );
        }
    }

    #[test]
    fn enforces_the_same_header_limits_as_the_transport() {
        let mut wire = String::from("HTTP/1.1 200 OK\r\n");
        for i in 0..=MAX_RESPONSE_HEADERS {
            wire.push_str(&format!("X-{i}: v\r\n"));
        }
        wire.push_str("\r\n");
        assert_eq!(
            parse_head(wire.as_bytes()).unwrap_err(),
            HeaderParseError::TooManyHeaders
        );
    }

    #[test]
    fn tolerates_leading_zeros_rejection_and_ows_trim() {
        let (head, _) = parse_head(b"HTTP/1.1 200 OK\r\nX-Pad:   spaced\t\r\n\r\n").unwrap();
        assert_eq!(
            (head.status_code, head.headers.get("x-pad")),
            (200, Some("spaced"))
        );
        assert_eq!(
            parse_head(b"HTTP/1.1 0200 OK\r\n\r\n").unwrap_err(),
            HeaderParseError::BadStatusCode
        );
    }

    /// End-to-end against a real host: opens a TCP socket, sends a real
    /// HTTP/1.1 GET, parses the real response head, then resolves fields with
    /// deliberately mismatched casing. Opt-in because CI has no network:
    /// `WINEGLASS_NET_TESTS=1 /tmp/wg-build.sh test -p wineglass-host --offline --locked header_case -- --nocapture`
    #[test]
    fn real_host_response_headers_resolve_case_insensitively() {
        if std::env::var_os("WINEGLASS_NET_TESTS").is_none() {
            eprintln!("[header_case] skipped real-host test; set WINEGLASS_NET_TESTS=1");
            return;
        }
        use std::io::{Read, Write};
        use std::net::TcpStream;
        use std::time::Duration;

        let mut stream = TcpStream::connect(("example.com", 80)).expect("connect example.com:80");
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        stream
            .write_all(
                b"GET / HTTP/1.1\r\nHost: example.com\r\nUser-Agent: wineglass-header-test\r\nConnection: close\r\n\r\n",
            )
            .expect("write request");
        let mut bytes = Vec::new();
        let mut chunk = [0u8; 4096];
        while bytes.len() < MAX_RESPONSE_HEAD_BYTES + 1 {
            match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => bytes.extend_from_slice(&chunk[..n]),
                Err(_) => break,
            }
            if bytes.windows(4).any(|w| w == b"\r\n\r\n") {
                break;
            }
        }

        let (head, body_start) = parse_head(&bytes).expect("real head parses");
        assert!(
            (200..400).contains(&head.status_code),
            "unexpected status {}",
            head.status_code
        );
        let content_type = head
            .headers
            .get("content-type")
            .or_else(|| head.headers.get("CONTENT-TYPE"))
            .expect("real response has a content type");
        assert_eq!(head.headers.get("CoNtEnT-TyPe"), Some(content_type));
        let server_casing = head
            .headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
            .map(|(k, _)| k)
            .unwrap();

        eprintln!(
            "[header_case] real host example.com status={} fields={} wire_casing={server_casing:?} body_at={body_start} content_type={content_type:?} ci_lookup=ok",
            head.status_code,
            head.headers.len()
        );
    }
}

#[cfg(test)]
mod policy_tests {
    use super::*;

    #[test]
    fn skips_informational_heads_and_returns_the_final_one() {
        let wire = b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 103 Early Hints\r\nLink: </s.css>; rel=preload\r\n\r\nHTTP/1.1 200 OK\r\nContent-Type: a/b\r\n\r\nbody";
        let (head, body_at) = parse_response_head(wire).unwrap();
        assert_eq!(head.status_code, 200);
        assert_eq!(head.headers.get("content-type"), Some("a/b"));
        assert_eq!(&wire[body_at..], b"body");
        assert_eq!(head.headers.len(), 1);
    }

    #[test]
    fn refuses_upgrades_and_redirects_exactly_as_the_transport_does() {
        for (wire, expected, message) in [
            (
                &b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n\r\n"[..],
                HeaderParseError::UpgradeDenied,
                "HTTPS protocol upgrades are disabled",
            ),
            (
                &b"HTTP/1.1 302 Found\r\nLocation: /x\r\n\r\n"[..],
                HeaderParseError::RedirectDenied,
                "HTTPS redirects are disabled",
            ),
            (
                &b"HTTP/1.1 308 Permanent Redirect\r\nLocation: /x\r\n\r\n"[..],
                HeaderParseError::RedirectDenied,
                "HTTPS redirects are disabled",
            ),
            (
                &b"HTTP/1.1 305 Use Proxy\r\n\r\n"[..],
                HeaderParseError::RedirectDenied,
                "HTTPS redirects are disabled",
            ),
        ] {
            let error = parse_response_head(wire).unwrap_err();
            assert_eq!(error, expected);
            assert_eq!(error.transport_message(), message);
        }
        // 304 is not a redirect and is surfaced as a final response.
        let (head, _) =
            parse_response_head(b"HTTP/1.1 304 Not Modified\r\nETag: \"e\"\r\n\r\n").unwrap();
        assert_eq!(head.status_code, 304);
        assert_eq!(head.headers.get("etag"), Some("\"e\""));
    }

    #[test]
    fn bounds_the_number_of_informational_heads() {
        // The budget is eight heads in total, informational or not, matching
        // the `for _ in 0..8` loop in `https.rs`: seven informational heads
        // plus a final response is accepted, eight informational heads are not
        // even if a final response follows.
        let mut wire = Vec::new();
        for _ in 0..MAX_INFORMATIONAL_RESPONSES {
            wire.extend_from_slice(b"HTTP/1.1 100 Continue\r\n\r\n");
        }
        wire.extend_from_slice(b"HTTP/1.1 200 OK\r\n\r\n");
        assert_eq!(
            parse_response_head(&wire).unwrap_err(),
            HeaderParseError::TooManyInformational
        );

        let mut wire = Vec::new();
        for _ in 0..MAX_INFORMATIONAL_RESPONSES - 1 {
            wire.extend_from_slice(b"HTTP/1.1 100 Continue\r\n\r\n");
        }
        wire.extend_from_slice(b"HTTP/1.1 200 OK\r\n\r\n");
        assert_eq!(parse_response_head(&wire).unwrap().0.status_code, 200);
    }

    #[test]
    fn transport_messages_match_the_shipped_parser_strings() {
        // Every string `https.rs` can log today, pinned so a swap cannot
        // silently change host diagnostics.
        let cases = [
            (
                HeaderParseError::Incomplete,
                "invalid or oversized HTTPS response header",
            ),
            (
                HeaderParseError::BadStatusLine,
                "invalid HTTPS response status line",
            ),
            (
                HeaderParseError::BadStatusCode,
                "invalid HTTPS response status line",
            ),
            (HeaderParseError::BadHeader, "invalid HTTPS response header"),
            (
                HeaderParseError::TooManyHeaders,
                "invalid or oversized HTTPS response header",
            ),
            (
                HeaderParseError::UpgradeDenied,
                "HTTPS protocol upgrades are disabled",
            ),
            (
                HeaderParseError::RedirectDenied,
                "HTTPS redirects are disabled",
            ),
            (
                HeaderParseError::TooManyInformational,
                "too many informational HTTPS responses",
            ),
        ];
        for (error, message) in cases {
            assert_eq!(error.transport_message(), message);
        }
    }

    #[test]
    fn response_head_offset_lands_on_the_body_after_every_skipped_head() {
        let mut wire = Vec::new();
        for code in [100u16, 102, 103] {
            wire.extend_from_slice(format!("HTTP/1.1 {code} X\r\nX-N: {code}\r\n\r\n").as_bytes());
        }
        let body = b"\x00\x01binary\xff";
        wire.extend_from_slice(
            b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-3/9\r\n\r\n",
        );
        let body_at = wire.len();
        wire.extend_from_slice(body);
        let (head, offset) = parse_response_head(&wire).unwrap();
        assert_eq!((head.status_code, offset), (206, body_at));
        assert_eq!(&wire[offset..], body);
        assert_eq!(head.headers.get("content-range"), Some("bytes 0-3/9"));
    }
}
