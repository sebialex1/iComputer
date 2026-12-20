//! IPv6 literal URL handling for the in-guest curl parser.
//!
//! libcurl 7.48 (the curl the guest apps ship) splits a URL with `sscanf` and
//! keeps the address bytes verbatim, so a bracketed IPv6 literal reaches the
//! host layer as `[2001:db8::1]` with an optional `:port`. Two things then go
//! wrong if nobody normalises it:
//!
//! - the address must be parsed without DNS and turned into a `SocketAddr`
//!   ([`Ipv6Target::socket_addr`]), and
//! - the HTTP `Host` header must keep the brackets, because the colon inside a
//!   bare IPv6 address is indistinguishable from a port separator
//!   ([`Ipv6Target::host_header`]).
//!
//! This module does exactly that and nothing else: it refuses anything that is
//! not an unambiguous bracketed IPv6 literal (bare `::1`, unclosed `[`, zone
//! ids such as `%25eth0`, garbage ports) so a malformed guest URL fails as a
//! parse error instead of being guessed at. The request bytes are built here
//! too, because a URL is attacker-controlled guest data and CR/LF must never
//! reach the wire.

use std::fmt;
use std::io::{self, Write};
use std::net::{Ipv6Addr, SocketAddr, SocketAddrV6, TcpStream};
use std::time::Duration;

/// Longest URL this parser accepts. Guest URLs are short; a longer one is a
/// bug or an attack, not a legitimate request.
pub const MAX_URL: usize = 8 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ipv6UrlError {
    /// No `scheme://` at the front.
    MissingScheme,
    /// Scheme was present but is not http/https.
    UnsupportedScheme,
    /// Nothing between `://` and the path.
    EmptyAuthority,
    /// Authorization userinfo (`user:pass@`) is not forwarded by the guest
    /// transport, so a URL carrying it cannot be honoured faithfully.
    UserInfoUnsupported,
    /// Authority does not start with `[`, so an IPv6 literal is ambiguous.
    UnbracketedHost,
    /// `[` without a closing `]`.
    UnclosedBracket,
    /// Brackets present but the contents are not an IPv6 address.
    NotAnIpv6Literal,
    /// `%25` style zone id; a scope cannot be expressed in a Host header.
    ZoneIdUnsupported,
    /// Empty or non-numeric port, or port outside 1..=65535.
    BadPort,
    /// Characters after the closing bracket that are not `:port`.
    TrailingAuthority,
    /// Whitespace or control character inside the URL (request splitting).
    IllegalCharacter,
    /// URL longer than [`MAX_URL`].
    TooLong,
}

impl fmt::Display for Ipv6UrlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self {
            Self::MissingScheme => "missing scheme",
            Self::UnsupportedScheme => "unsupported scheme",
            Self::EmptyAuthority => "empty authority",
            Self::UserInfoUnsupported => "userinfo in URL is not supported",
            Self::UnbracketedHost => "IPv6 literal must be bracketed",
            Self::UnclosedBracket => "unclosed IPv6 literal",
            Self::NotAnIpv6Literal => "bracketed host is not an IPv6 literal",
            Self::ZoneIdUnsupported => "IPv6 zone id is not supported",
            Self::BadPort => "invalid port",
            Self::TrailingAuthority => "unexpected data after IPv6 literal",
            Self::IllegalCharacter => "illegal character in URL",
            Self::TooLong => "URL too long",
        };
        f.write_str(text)
    }
}

impl std::error::Error for Ipv6UrlError {}

/// A parsed URL whose host is an IPv6 literal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ipv6Target {
    scheme: String,
    addr: Ipv6Addr,
    port: u16,
    path_and_query: String,
}

impl Ipv6Target {
    /// Parse `http://[2001:db8::1]:8080/a?b=c`.
    ///
    /// Only bracketed IPv6 literals are accepted. Anything else is an error;
    /// in particular a bracketed name (`[example.com]`) is rejected rather
    /// than silently treated as a hostname.
    pub fn parse(raw: &str) -> Result<Self, Ipv6UrlError> {
        if raw.len() > MAX_URL {
            return Err(Ipv6UrlError::TooLong);
        }
        if raw
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == '\\')
        {
            return Err(Ipv6UrlError::IllegalCharacter);
        }
        let (scheme, rest) = raw.split_once("://").ok_or(Ipv6UrlError::MissingScheme)?;
        let scheme = scheme.to_ascii_lowercase();
        let default_port = match scheme.as_str() {
            "http" => 80,
            "https" => 443,
            _ => return Err(Ipv6UrlError::UnsupportedScheme),
        };
        if rest.is_empty() {
            return Err(Ipv6UrlError::EmptyAuthority);
        }

        let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let authority = &rest[..end];
        let path_and_query = &rest[end..];
        if authority.is_empty() {
            return Err(Ipv6UrlError::EmptyAuthority);
        }
        if authority.contains('@') {
            return Err(Ipv6UrlError::UserInfoUnsupported);
        }
        if !authority.starts_with('[') {
            return Err(Ipv6UrlError::UnbracketedHost);
        }
        let inner_end = authority.find(']').ok_or(Ipv6UrlError::UnclosedBracket)?;
        let inner = &authority[1..inner_end];
        if inner.is_empty() {
            return Err(Ipv6UrlError::EmptyAuthority);
        }
        if inner.contains('%') {
            return Err(Ipv6UrlError::ZoneIdUnsupported);
        }
        let addr: Ipv6Addr = inner.parse().map_err(|_| Ipv6UrlError::NotAnIpv6Literal)?;

        let after = &authority[inner_end + 1..];
        let port = if after.is_empty() {
            default_port
        } else {
            let digits = after
                .strip_prefix(':')
                .ok_or(Ipv6UrlError::TrailingAuthority)?;
            if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
                return Err(Ipv6UrlError::BadPort);
            }
            match digits.parse::<u16>() {
                Ok(0) | Err(_) => return Err(Ipv6UrlError::BadPort),
                Ok(p) => p,
            }
        };

        // A fragment never goes on the wire (RFC 3986 section 4.3: it is
        // client-side), so drop it the way libcurl does rather than send it.
        let path_and_query = path_and_query.split('#').next().unwrap_or("");
        // `http://[::1]?a=b` has no path, and an empty path is `/` on the
        // wire, so a leading `?` keeps its query but gains the slash.
        let path_and_query = if path_and_query.is_empty() {
            "/".to_string()
        } else if path_and_query.starts_with('/') {
            path_and_query.to_string()
        } else {
            format!("/{path_and_query}")
        };
        Ok(Self {
            scheme,
            addr,
            port,
            path_and_query,
        })
    }

    pub fn scheme(&self) -> &str {
        &self.scheme
    }

    pub fn address(&self) -> Ipv6Addr {
        self.addr
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// Path plus query exactly as received (`/` when the URL had neither).
    pub fn request_target(&self) -> &str {
        &self.path_and_query
    }

    /// Value for the HTTP `Host` header. The brackets are mandatory: without
    /// them `2001:db8::1:8080` would read as an address, not an address+port.
    /// The default port for the scheme is omitted, as RFC 7230 permits and
    /// every server expects.
    pub fn host_header(&self) -> String {
        let default = if self.scheme == "https" { 443 } else { 80 };
        if self.port == default {
            format!("[{}]", self.addr)
        } else {
            format!("[{}]:{}", self.addr, self.port)
        }
    }

    /// Numeric socket address. No DNS lookup happens here, by construction:
    /// the guest already resolved the literal and the host only dials it.
    pub fn socket_addr(&self) -> SocketAddr {
        SocketAddr::V6(SocketAddrV6::new(self.addr, self.port, 0, 0))
    }

    /// Dial the literal with a bounded connect timeout.
    pub fn dial(&self, timeout: Duration) -> io::Result<TcpStream> {
        TcpStream::connect_timeout(&self.socket_addr(), timeout)
    }

    /// Request line and mandatory headers for one HTTP/1.1 request.
    ///
    /// `extra_headers` are rejected if they contain CR, LF or a colon in the
    /// name, so guest-supplied header text can never split the request.
    pub fn request_head(
        &self,
        method: &str,
        extra_headers: &[(&str, &str)],
    ) -> Result<String, Ipv6UrlError> {
        if method.is_empty()
            || !method
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'-')
        {
            return Err(Ipv6UrlError::IllegalCharacter);
        }
        let mut head = format!(
            "{method} {} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n",
            self.path_and_query,
            self.host_header()
        );
        for (name, value) in extra_headers {
            let bad = name.is_empty()
                || name.contains(':')
                || name
                    .chars()
                    .chain(value.chars())
                    .any(|c| c == '\r' || c == '\n' || c.is_control());
            if bad {
                return Err(Ipv6UrlError::IllegalCharacter);
            }
            head.push_str(name);
            head.push_str(": ");
            head.push_str(value);
            head.push_str("\r\n");
        }
        head.push_str("\r\n");
        Ok(head)
    }
}

/// True when the string looks like an absolute URL with a bracketed IPv6 host.
/// Used to route guest curl URLs into this parser before DNS is attempted.
pub fn is_ipv6_literal_url(raw: &str) -> bool {
    match raw.split_once("://") {
        Some((_, rest)) => rest.starts_with('['),
        None => false,
    }
}

/// Put brackets back around a bare IPv6 host so it can appear in an authority.
///
/// The rest of the host layer stores a parsed host without its brackets
/// (`net::ParsedUrl::host` is `::1`, not `[::1]`), which is right for
/// `getaddrinfo` but wrong for anything written back out as a URI authority.
/// A non-IPv6 host is returned unchanged, so this is safe to call on hostnames
/// and IPv4 literals too.
pub fn bracket_host(host: &str) -> String {
    match host.parse::<Ipv6Addr>() {
        Ok(addr) => format!("[{addr}]"),
        Err(_) => host.to_string(),
    }
}

/// `Host` header value for a scheme/host/port triple, with the IPv6 brackets
/// restored and the scheme's default port omitted.
pub fn http_host_header(scheme: &str, host: &str, port: u16) -> String {
    let host = bracket_host(host);
    let default = if scheme.eq_ignore_ascii_case("https") {
        443
    } else {
        80
    };
    if port == default {
        host
    } else {
        format!("{host}:{port}")
    }
}

/// Write the request head and body to a stream in one place so callers cannot
/// accidentally send the head without the termination blank line.
pub fn send_request(
    stream: &mut TcpStream,
    target: &Ipv6Target,
    method: &str,
    extra_headers: &[(&str, &str)],
    body: &[u8],
) -> io::Result<()> {
    let mut head = target
        .request_head(method, extra_headers)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    if !body.is_empty() {
        head.push_str("Content-Length: ");
        head.push_str(&body.len().to_string());
        head.push_str("\r\n\r\n");
    }
    stream.write_all(head.as_bytes())?;
    if !body.is_empty() {
        stream.write_all(body)?;
    }
    stream.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read};
    use std::net::TcpListener;

    #[test]
    fn parses_bracketed_literal_with_port_and_query() {
        let t = Ipv6Target::parse("http://[::1]:8080/a/b?x=1").unwrap();
        assert_eq!(t.scheme(), "http");
        assert_eq!(t.address(), "::1".parse::<Ipv6Addr>().unwrap());
        assert_eq!(t.port(), 8080);
        assert_eq!(t.request_target(), "/a/b?x=1");
        assert_eq!(t.host_header(), "[::1]:8080");
        assert_eq!(t.socket_addr().to_string(), "[::1]:8080");
    }

    #[test]
    fn omits_default_port_and_defaults_path_to_slash() {
        let t = Ipv6Target::parse("https://[2001:db8::1]").unwrap();
        assert_eq!(t.port(), 443);
        assert_eq!(t.request_target(), "/");
        assert_eq!(t.host_header(), "[2001:db8::1]");
        let t = Ipv6Target::parse("http://[2001:db8::1]:80/").unwrap();
        assert_eq!(t.host_header(), "[2001:db8::1]");
    }

    #[test]
    fn canonicalises_every_accepted_spelling() {
        // Same address written long, upper case and compressed must produce a
        // single canonical Host header, otherwise caches see two resources.
        for raw in [
            "http://[2001:0DB8:0000:0000:0000:0000:0000:0001]/",
            "http://[2001:db8::1]/",
            "http://[2001:DB8:0:0::0:1]:80/",
        ] {
            let t = Ipv6Target::parse(raw).unwrap();
            assert_eq!(t.host_header(), "[2001:db8::1]", "input {raw}");
        }
    }

    #[test]
    fn fragment_is_never_sent_to_the_server() {
        let t = Ipv6Target::parse("http://[::1]:8080/a?b=1#frag").unwrap();
        assert_eq!(t.request_target(), "/a?b=1");
        let t = Ipv6Target::parse("http://[::1]#frag").unwrap();
        assert_eq!(t.request_target(), "/");
    }

    #[test]
    fn query_only_url_gets_an_empty_path() {
        let t = Ipv6Target::parse("http://[::1]:9?q=1").unwrap();
        assert_eq!(t.request_target(), "/?q=1");
    }

    #[test]
    fn ipv4_mapped_literal_is_a_valid_ipv6_address() {
        let t = Ipv6Target::parse("http://[::ffff:192.0.2.1]:81/").unwrap();
        // Rust keeps the dotted-quad form for IPv4-mapped addresses.
        assert_eq!(t.host_header(), "[::ffff:192.0.2.1]:81");
    }

    #[test]
    fn rejects_ambiguous_or_malformed_authorities() {
        use Ipv6UrlError::*;
        let cases = [
            ("http://::1/", UnbracketedHost),
            ("http://[::1/", UnclosedBracket),
            ("http://[]/", EmptyAuthority),
            ("http://[::1]:/", BadPort),
            ("http://[::1]:0/", BadPort),
            ("http://[::1]:65536/", BadPort),
            ("http://[::1]:8o/", BadPort),
            ("http://[::1]x/", TrailingAuthority),
            ("http://[fe80::1%25eth0]/", ZoneIdUnsupported),
            ("http://user:pw@[::1]/", UserInfoUnsupported),
            ("http://[example.com]/", NotAnIpv6Literal),
            ("http://[1.2.3.4]/", NotAnIpv6Literal),
            ("http://[::1]/\r\nHost: evil", IllegalCharacter),
            ("http://[::1]/ /", IllegalCharacter),
            ("ftp://[::1]/", UnsupportedScheme),
            ("[::1]/", MissingScheme),
            ("http:///path", EmptyAuthority),
        ];
        for (raw, want) in cases {
            assert_eq!(Ipv6Target::parse(raw).unwrap_err(), want, "input {raw:?}");
        }
    }

    #[test]
    fn request_head_keeps_brackets_and_refuses_header_splitting() {
        let t = Ipv6Target::parse("http://[::1]:8080/x").unwrap();
        let head = t.request_head("GET", &[("Accept", "text/plain")]).unwrap();
        assert_eq!(
            head,
            "GET /x HTTP/1.1\r\nHost: [::1]:8080\r\nConnection: close\r\nAccept: text/plain\r\n\r\n"
        );
        assert_eq!(
            t.request_head("GET", &[("X", "a\r\nInjected: 1")]),
            Err(Ipv6UrlError::IllegalCharacter)
        );
        assert_eq!(
            t.request_head("GET", &[("Bad:Name", "v")]),
            Err(Ipv6UrlError::IllegalCharacter)
        );
        assert_eq!(
            t.request_head("GET /", &[]),
            Err(Ipv6UrlError::IllegalCharacter)
        );
    }

    #[test]
    fn recognises_ipv6_literal_urls_for_routing() {
        assert!(is_ipv6_literal_url("http://[::1]/"));
        assert!(is_ipv6_literal_url("HTTPS://[2001:db8::1]:443/"));
        assert!(!is_ipv6_literal_url("http://example.com/[::1]"));
        assert!(!is_ipv6_literal_url("::1"));
    }

    #[test]
    fn restores_brackets_for_a_bare_parsed_host() {
        assert_eq!(bracket_host("::1"), "[::1]");
        assert_eq!(bracket_host("2001:0DB8::1"), "[2001:db8::1]");
        assert_eq!(bracket_host("example.com"), "example.com");
        assert_eq!(bracket_host("93.184.216.34"), "93.184.216.34");
    }

    #[test]
    fn host_header_matches_the_url_parser_for_every_host_kind() {
        // The two producers of a Host header (this module and the generic
        // ParsedUrl path) must agree, IPv6 included.
        assert_eq!(http_host_header("http", "::1", 80), "[::1]");
        assert_eq!(http_host_header("http", "::1", 8080), "[::1]:8080");
        assert_eq!(
            http_host_header("https", "2001:db8::1", 443),
            "[2001:db8::1]"
        );
        assert_eq!(
            http_host_header("https", "2001:db8::1", 8443),
            "[2001:db8::1]:8443"
        );
        assert_eq!(http_host_header("http", "example.com", 80), "example.com");
        assert_eq!(
            http_host_header("http", "example.com", 8080),
            "example.com:8080"
        );
        assert_eq!(
            http_host_header("http", "93.184.216.34", 81),
            "93.184.216.34:81"
        );

        let t = Ipv6Target::parse("http://[2001:db8::1]:8080/x").unwrap();
        assert_eq!(
            http_host_header(t.scheme(), &t.address().to_string(), t.port()),
            t.host_header()
        );
    }

    /// End to end against a real host: an actual IPv6 TCP listener on the
    /// loopback interface answers a real request built by this module, and the
    /// server-side view of the request is asserted, so the brackets on the wire
    /// are measured rather than assumed.
    #[test]
    fn talks_to_a_real_ipv6_host_end_to_end() {
        let listener = match TcpListener::bind("[::1]:0") {
            Ok(l) => l,
            Err(e) => {
                eprintln!("skipping: no IPv6 loopback on this host ({e})");
                return;
            }
        };
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut s, peer) = listener.accept().unwrap();
            let mut reader = BufReader::new(s.try_clone().unwrap());
            let mut seen = Vec::new();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap() == 0 {
                    break;
                }
                if line == "\r\n" {
                    break;
                }
                seen.push(line);
            }
            let body = "ipv6-ok";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            s.write_all(resp.as_bytes()).unwrap();
            (peer, seen)
        });

        let url = format!("http://[::1]:{port}/probe?q=v6");
        let target = Ipv6Target::parse(&url).unwrap();
        let mut stream = target.dial(Duration::from_secs(5)).unwrap();
        send_request(&mut stream, &target, "GET", &[], &[]).unwrap();
        let mut raw = String::new();
        stream.read_to_string(&mut raw).unwrap();

        assert!(raw.starts_with("HTTP/1.1 200 OK\r\n"), "response {raw:?}");
        assert!(raw.ends_with("ipv6-ok"));

        let (peer, seen) = server.join().unwrap();
        assert!(peer.is_ipv6(), "dialled {peer}");
        assert_eq!(seen[0], "GET /probe?q=v6 HTTP/1.1\r\n", "request {seen:?}");
        assert!(
            seen.iter()
                .any(|l| l == "Host: [::1]\r\n" || l == &format!("Host: [::1]:{port}\r\n")),
            "host header in {seen:?}"
        );
    }
}
