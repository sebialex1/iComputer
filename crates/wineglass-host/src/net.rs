//! Mediated host networking (HTTP/1.1, HTTPS via host TLS, and BSD sockets).
//!
//! Security policy (default-deny for local networks):
//! - Targets resolving to `localhost`, loopback (`127.0.0.0/8`, `::1`),
//!   RFC1918 private (`10/8`, `172.16/12`, `192.168/16`), link-local
//!   (`169.254/16`, `fe80::/10`), multicast, or unspecified addresses are
//!   BLOCKED unless `NetworkPolicy::allow_local_network` is explicitly enabled
//!   (CLI flag `--allow-local-network`).
//! - Plain HTTP redirect targets are re-validated against `NetworkPolicy` on every hop.
//! - HTTPS pins the policy-validated destination, verifies certificates, and rejects redirects.

mod readiness;
pub use readiness::TcpReady;
mod tcp;
pub use tcp::{BoundedTcp, DarwinNetError, TcpAccess, TcpFamily, TcpStatus, TCP_IO_MAX};
mod body_bound;
mod chunked;
mod addrinfo_flags;
mod alpn;
mod auth_basic;
mod conn_reuse;
mod cookie_store;
mod dns_cache;
mod sni_check;
mod socket_timeout;
mod urlcache;
pub mod session;
#[cfg(target_os = "android")]
mod tls_resume;

use std::collections::HashMap;
use std::fmt;
use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs};
pub mod bounded_dns;
pub mod gzip_decode;
mod https;
#[cfg(target_os = "android")]
mod https_tls;
pub mod ipv6_url;
pub mod public_access;
pub mod public_route;
use std::time::Duration;

#[derive(Debug, Clone, Copy, Default)]
pub struct NetworkPolicy {
    pub allow_local_network: bool,
}

#[derive(Debug, Clone)]
pub struct HttpRequest {
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub timeout_secs: u64,
}

impl HttpRequest {
    pub fn get(url: impl Into<String>) -> Self {
        Self {
            method: "GET".into(),
            url: url.into(),
            headers: Vec::new(),
            body: Vec::new(),
            timeout_secs: 15,
        }
    }
}

#[derive(Debug, Clone)]
pub struct HttpResponse {
    pub status_code: u16,
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NetworkError {
    BlockedByPolicy(String),
    InvalidUrl(String),
    TlsUnavailable(String),
    Io(String),
    TooManyRedirects,
}

impl fmt::Display for NetworkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BlockedByPolicy(m) => write!(f, "network blocked by policy: {m}"),
            Self::InvalidUrl(m) => write!(f, "invalid URL: {m}"),
            Self::TlsUnavailable(m) => write!(f, "TLS client unavailable: {m}"),
            Self::Io(m) => write!(f, "network I/O error: {m}"),
            Self::TooManyRedirects => write!(f, "too many HTTP redirects"),
        }
    }
}
impl std::error::Error for NetworkError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedUrl {
    pub scheme: String,
    pub host: String,
    pub port: u16,
    pub path: String,
    pub query: String,
}

impl ParsedUrl {
    pub fn parse(raw: &str) -> Result<Self, NetworkError> {
        let Some((scheme, rest)) = raw.split_once("://") else {
            return Err(NetworkError::InvalidUrl(format!(
                "missing scheme in {raw:?}"
            )));
        };
        let scheme = scheme.to_ascii_lowercase();
        if scheme != "http" && scheme != "https" {
            return Err(NetworkError::InvalidUrl(format!(
                "unsupported scheme {scheme:?}"
            )));
        }
        let default_port = if scheme == "https" { 443 } else { 80 };
        let (authority, path_and_query) = match rest.find('/') {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, "/"),
        };
        let (host, port) = if let Some(stripped) = authority.strip_prefix('[') {
            // IPv6 literal [::1]:8080
            let Some((h, after)) = stripped.split_once(']') else {
                return Err(NetworkError::InvalidUrl("unclosed IPv6 literal".into()));
            };
            let p = if let Some(ps) = after.strip_prefix(':') {
                ps.parse::<u16>()
                    .map_err(|_| NetworkError::InvalidUrl("bad port".into()))?
            } else {
                default_port
            };
            (h.to_string(), p)
        } else if let Some((h, ps)) = authority.rsplit_once(':') {
            let p = ps
                .parse::<u16>()
                .map_err(|_| NetworkError::InvalidUrl("bad port".into()))?;
            (h.to_string(), p)
        } else {
            (authority.to_string(), default_port)
        };
        if host.is_empty() {
            return Err(NetworkError::InvalidUrl("empty host".into()));
        }
        let (path, query) = match path_and_query.split_once('?') {
            Some((p, q)) => (p.to_string(), q.to_string()),
            None => (path_and_query.to_string(), String::new()),
        };
        Ok(Self {
            scheme,
            host,
            port,
            path,
            query,
        })
    }

    pub fn path_with_query(&self) -> String {
        if self.query.is_empty() {
            self.path.clone()
        } else {
            format!("{}?{}", self.path, self.query)
        }
    }
}

pub fn is_restricted_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_multicast()
                || v4.is_unspecified()
                || v4.is_broadcast()
        }
        IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (v6.segments()[0] & 0xfe00) == 0xfc00 // unique local
                || (v6.segments()[0] & 0xffc0) == 0xfe80 // link-local
        }
    }
}

pub fn validate_target(
    host: &str,
    port: u16,
    policy: NetworkPolicy,
) -> Result<Vec<SocketAddr>, NetworkError> {
    if !policy.allow_local_network && host.eq_ignore_ascii_case("localhost") {
        return Err(NetworkError::BlockedByPolicy(
            "localhost blocked (pass --allow-local-network for local dev fixtures)".into(),
        ));
    }
    let addrs: Vec<SocketAddr> = (host, port)
        .to_socket_addrs()
        .map_err(|e| NetworkError::Io(e.to_string()))?
        .collect();
    if addrs.is_empty() {
        return Err(NetworkError::Io(format!(
            "no addresses resolved for {host}"
        )));
    }
    if !policy.allow_local_network {
        for addr in &addrs {
            if is_restricted_ip(addr.ip()) {
                return Err(NetworkError::BlockedByPolicy(format!(
                    "{host} resolved to restricted address {} (pass --allow-local-network to permit)",
                    addr.ip()
                )));
            }
        }
    }
    Ok(addrs)
}

/// Strict opt-in guest web transport: HTTPS only, with the public route
/// verified before dialing. Never enters legacy HTTP or redirect handling.
pub fn execute_public_https(req: &HttpRequest) -> Result<HttpResponse, NetworkError> {
    execute_public_https_with_host_policy(req, |_, _| true)
}

/// Public HTTPS with a caller-provided, pre-DNS canonical hostname/port gate.
pub fn execute_public_https_with_host_policy(
    req: &HttpRequest,
    authorize_host: impl FnOnce(&str, u16) -> bool,
) -> Result<HttpResponse, NetworkError> {
    if !req
        .url
        .split_once("://")
        .is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case("https"))
    {
        return Err(NetworkError::BlockedByPolicy(
            "public guest web transport requires HTTPS".into(),
        ));
    }
    https::execute_scoped(
        https::Request {
            url: &req.url,
            method: &req.method,
            headers: &req.headers,
            body: &req.body,
            timeout: Duration::from_secs(req.timeout_secs),
            policy: NetworkPolicy::default(),
        },
        authorize_host,
    )
}

/// Execute a mediated HTTP or HTTPS request (GET/POST, headers, body, redirects).
pub fn execute_http(
    req: &HttpRequest,
    policy: NetworkPolicy,
) -> Result<HttpResponse, NetworkError> {
    let mut current_url = req.url.clone();
    let mut method = req.method.to_ascii_uppercase();
    let mut body = req.body.clone();
    let timeout = Duration::from_secs(req.timeout_secs.max(1));

    for _hop in 0..=5 {
        if current_url
            .split_once("://")
            .is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case("https"))
        {
            return https::execute(https::Request {
                url: &current_url,
                method: &method,
                headers: &req.headers,
                body: &body,
                timeout,
                policy,
            });
        }
        let parsed = ParsedUrl::parse(&current_url)?;
        let addrs = validate_target(&parsed.host, parsed.port, policy)?;

        let resp = execute_plain_http(&parsed, &addrs[0], &method, &req.headers, &body, timeout)?;
        if matches!(resp.status_code, 301 | 302 | 303 | 307 | 308) {
            if let Some(loc) = resp.headers.get("location") {
                current_url = if loc.starts_with("http://") || loc.starts_with("https://") {
                    loc.clone()
                } else {
                    format!(
                        "http://{}:{}{}",
                        crate::net::ipv6_url::bracket_host(&parsed.host),
                        parsed.port,
                        loc
                    )
                };
                if resp.status_code == 303 {
                    method = "GET".into();
                    body.clear();
                }
                continue;
            }
        }
        return Ok(resp);
    }
    Err(NetworkError::TooManyRedirects)
}

fn execute_plain_http(
    url: &ParsedUrl,
    addr: &SocketAddr,
    method: &str,
    headers: &[(String, String)],
    body: &[u8],
    timeout: Duration,
) -> Result<HttpResponse, NetworkError> {
    let mut stream =
        TcpStream::connect_timeout(addr, timeout).map_err(|e| NetworkError::Io(e.to_string()))?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));

    let host_hdr = crate::net::ipv6_url::http_host_header(&url.scheme, &url.host, url.port);
    let mut wire = format!(
        "{method} {} HTTP/1.1\r\nHost: {host_hdr}\r\nConnection: close\r\n",
        url.path_with_query()
    );
    for (k, v) in headers {
        wire.push_str(&format!("{k}: {v}\r\n"));
    }
    if !body.is_empty() {
        wire.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    wire.push_str("\r\n");
    stream
        .write_all(wire.as_bytes())
        .map_err(|e| NetworkError::Io(e.to_string()))?;
    if !body.is_empty() {
        stream
            .write_all(body)
            .map_err(|e| NetworkError::Io(e.to_string()))?;
    }

    let (head, leftover) = body_bound::read_head(&mut stream, body_bound::MAX_HEAD_BYTES)
        .map_err(|e| NetworkError::Io(e.to_string()))?;
    let declared = body_bound::declared_length(&head);
    let mut reader = std::io::Cursor::new(leftover).chain(&mut stream);
    let bounded = body_bound::read_bounded(&mut reader, body_bound::MAX_BODY_BYTES, declared)
        .map_err(|e| NetworkError::Io(e.to_string()))?;
    if !bounded.deliverable() {
        return Err(NetworkError::Io(
            bounded
                .fault()
                .unwrap_or_else(|| "unusable response body".into()),
        ));
    }
    let mut raw = head;
    raw.extend_from_slice(bounded.bytes());
    parse_http_response(&raw)
}

fn parse_http_response(raw: &[u8]) -> Result<HttpResponse, NetworkError> {
    let sep = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| NetworkError::Io("malformed HTTP response (missing header end)".into()))?;
    let head = String::from_utf8_lossy(&raw[..sep]);
    let mut lines = head.lines();
    let status_line = lines.next().unwrap_or("");
    let status_code = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    let body_raw = &raw[sep + 4..];
    let body = if headers
        .get("transfer-encoding")
        .is_some_and(|value| chunked::is_chunked(value))
    {
        chunked::decode(body_raw, chunked::DEFAULT_MAX_BODY)
            .map_err(|error| NetworkError::Io(format!("malformed chunked HTTP response: {error}")))?
            .body
    } else {
        body_raw.to_vec()
    };
    let mut response = HttpResponse {
        status_code,
        headers,
        body,
    };
    gzip_decode::decode_response(&mut response.headers, &mut response.body)
        .map_err(|error| NetworkError::Io(format!("invalid encoded HTTP response: {error}")))?;
    Ok(response)
}

/// Mediated guest BSD socket table.
#[derive(Default)]
pub struct SocketTable {
    next_fd: i32,
    sockets: HashMap<i32, Option<TcpStream>>,
    pub policy: NetworkPolicy,
}

impl SocketTable {
    pub fn new(policy: NetworkPolicy) -> Self {
        Self {
            next_fd: 100,
            sockets: HashMap::new(),
            policy,
        }
    }

    pub fn socket(&mut self) -> i32 {
        let fd = self.next_fd;
        self.next_fd += 1;
        self.sockets.insert(fd, None);
        fd
    }

    pub fn connect_host(&mut self, fd: i32, host: &str, port: u16) -> Result<(), NetworkError> {
        let addrs = validate_target(host, port, self.policy)?;
        let stream = TcpStream::connect_timeout(&addrs[0], Duration::from_secs(10))
            .map_err(|e| NetworkError::Io(e.to_string()))?;
        let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
        self.sockets.insert(fd, Some(stream));
        Ok(())
    }

    pub fn send(&mut self, fd: i32, data: &[u8]) -> Result<usize, NetworkError> {
        let Some(Some(stream)) = self.sockets.get_mut(&fd) else {
            return Err(NetworkError::Io("bad or unconnected socket fd".into()));
        };
        stream
            .write(data)
            .map_err(|e| NetworkError::Io(e.to_string()))
    }

    pub fn recv(&mut self, fd: i32, buf: &mut [u8]) -> Result<usize, NetworkError> {
        let Some(Some(stream)) = self.sockets.get_mut(&fd) else {
            return Err(NetworkError::Io("bad or unconnected socket fd".into()));
        };
        stream
            .read(buf)
            .map_err(|e| NetworkError::Io(e.to_string()))
    }

    pub fn close(&mut self, fd: i32) -> i32 {
        if self.sockets.remove(&fd).is_some() {
            0
        } else {
            -1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn public_guest_web_entry_never_enters_plain_http_or_other_schemes() {
        for url in [
            "http://127.0.0.1:1/",
            "HtTp://93.184.216.34/",
            "file:///test",
            "ftp://93.184.216.34/",
            "not a URL",
        ] {
            assert_eq!(
                execute_public_https(&HttpRequest::get(url)).unwrap_err(),
                NetworkError::BlockedByPolicy("public guest web transport requires HTTPS".into()),
            );
        }
        // Allowed scheme gets the strict HTTPS validator, not a bypass.
        assert!(matches!(
            execute_public_https(&HttpRequest::get("HTTPS://127.0.0.1/")),
            Err(NetworkError::BlockedByPolicy(_))
        ));
    }

    #[test]
    fn blocks_localhost_by_default_and_allows_with_flag() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            if let Ok((mut s, _)) = listener.accept() {
                let mut buf = [0u8; 512];
                let _ = s.read(&mut buf);
                let body = "hello-local-net";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes());
            }
        });

        let req = HttpRequest::get(format!("http://127.0.0.1:{port}/ping"));
        let blocked = execute_http(
            &req,
            NetworkPolicy {
                allow_local_network: false,
            },
        );
        assert!(matches!(blocked, Err(NetworkError::BlockedByPolicy(_))));

        let ok = execute_http(
            &req,
            NetworkPolicy {
                allow_local_network: true,
            },
        )
        .unwrap();
        assert_eq!(ok.status_code, 200);
        assert_eq!(String::from_utf8_lossy(&ok.body), "hello-local-net");
        let _ = handle.join();
    }

    #[test]
    fn rejects_private_and_link_local_ips() {
        assert!(is_restricted_ip("127.0.0.1".parse().unwrap()));
        assert!(is_restricted_ip("10.0.0.1".parse().unwrap()));
        assert!(is_restricted_ip("192.168.1.5".parse().unwrap()));
        assert!(is_restricted_ip("169.254.1.2".parse().unwrap()));
        assert!(is_restricted_ip("::1".parse().unwrap()));
        assert!(!is_restricted_ip("93.184.216.34".parse().unwrap()));
    }
}
