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
mod epipe;
mod header_case;
mod http_methods;
mod redirects;
mod req_log;
mod request_timeout;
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
///
/// Reached from the guest HTTP route through [`session::execute`]. The redirect
/// chain is walked by [`redirects`] (same status set, method rules and
/// RFC 3986 `Location` resolution the URL loading system uses, cut off at
/// [`redirects::MAX_REDIRECT_HOPS`]), the request's timeout becomes one
/// [`request_timeout::TimeoutBudget`] shared by every hop, and exactly one
/// [`req_log`] record is emitted per call.
pub fn execute_http(
    req: &HttpRequest,
    policy: NetworkPolicy,
) -> Result<HttpResponse, NetworkError> {
    let log = req_log::RequestStart::new(&req.method, &req.url);
    let budget = request_timeout::TimeoutBudget::from_timeout_secs(req.timeout_secs);
    let result = execute_http_with_budget(req, policy, budget);
    match &result {
        Ok(response) => log.finish_ok(response.status_code, response.body.len()),
        Err(error) => log.finish_error(error),
    }
    result
}

fn execute_http_with_budget(
    req: &HttpRequest,
    policy: NetworkPolicy,
    budget: request_timeout::TimeoutBudget,
) -> Result<HttpResponse, NetworkError> {
    let mut current = redirects::Request::new(req.method.to_ascii_uppercase(), req.url.as_str());
    current.headers = req.headers.clone();
    current.body = req.body.clone();

    loop {
        if current
            .url
            .split_once("://")
            .is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case("https"))
        {
            return https::execute(https::Request {
                url: &current.url,
                method: &current.method,
                headers: &current.headers,
                body: &current.body,
                timeout: budget.as_duration(),
                policy,
            });
        }
        let parsed = ParsedUrl::parse(&current.url)?;
        let addrs = validate_target(&parsed.host, parsed.port, policy)?;

        let resp = execute_plain_http(
            &parsed,
            &addrs[0],
            &current.method,
            &current.headers,
            &current.body,
            budget,
        )?;
        if !redirects::is_redirect_status(resp.status_code) {
            return Ok(resp);
        }
        let Some(location) = resp.headers.get("location") else {
            // A 3xx without a target is delivered: there is nothing to follow.
            return Ok(resp);
        };
        if current.hops >= redirects::MAX_REDIRECT_HOPS {
            return Err(NetworkError::TooManyRedirects);
        }
        current = redirects::next_request(&current, resp.status_code, location).map_err(|error| {
            NetworkError::InvalidUrl(format!("bad redirect Location: {error}"))
        })?;
    }
}

fn execute_plain_http(
    url: &ParsedUrl,
    addr: &SocketAddr,
    method: &str,
    headers: &[(String, String)],
    body: &[u8],
    budget: request_timeout::TimeoutBudget,
) -> Result<HttpResponse, NetworkError> {
    // The guest's method is protocol data, not an opaque string: http_methods
    // rejects anything that is not an RFC 9110 token (so a CR/LF or space can
    // never inject a second request line) and owns the request-content rules.
    let plan = http_methods::plan(method, body.len())
        .map_err(|error| NetworkError::InvalidUrl(error.to_string()))?;

    let mut stream = TcpStream::connect_timeout(addr, budget.as_duration())
        .map_err(|e| NetworkError::Io(e.to_string()))?;
    budget
        .arm(&stream)
        .map_err(|e| NetworkError::Io(e.to_string()))?;

    let host_hdr = crate::net::ipv6_url::http_host_header(&url.scheme, &url.host, url.port);
    let mut wire = format!(
        "{}\r\nHost: {host_hdr}\r\nConnection: close\r\n",
        plan.request_line(&url.path_with_query())
    );
    for (k, v) in headers {
        wire.push_str(&format!("{k}: {v}\r\n"));
    }
    if !body.is_empty() {
        wire.push_str(&format!("Content-Length: {}\r\n", body.len()));
    } else if plan.wants_content_length_zero() {
        // A length-less POST/PUT/PATCH is answered 411 by some origins.
        wire.push_str("Content-Length: 0\r\n");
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
    // Response heads are parsed by header_case, the same parser the curl and
    // TLS transports use: field names keep the server's casing, lookups fold
    // case, and a malformed head is refused instead of half-read.
    let (head, body_start) = header_case::parse_head(raw).map_err(|error| {
        NetworkError::Io(format!(
            "malformed HTTP response: {}",
            error.transport_message()
        ))
    })?;
    let status_code = head.status_code;
    let headers = head.headers.to_lowercase_map();
    let body_raw = &raw[body_start..];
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
        // A guest write to a socket whose peer is gone must fail with EPIPE,
        // never raise SIGPIPE: epipe suppresses the signal per call.
        epipe::write_nosigpipe(stream, data).map_err(|e| NetworkError::Io(e.to_string()))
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
    fn relative_redirect_is_followed_through_the_redirect_policy() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            for _ in 0..2 {
                let Ok((mut s, _)) = listener.accept() else {
                    return;
                };
                let mut buf = [0u8; 512];
                let _ = s.read(&mut buf);
                let request = String::from_utf8_lossy(&buf).to_string();
                let resp = if request.starts_with("GET /start ") {
                    "HTTP/1.1 302 Found\r\nLocation: /final\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
                } else {
                    let body = "redirect-final";
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                };
                let _ = s.write_all(resp.as_bytes());
            }
        });

        let req = HttpRequest::get(format!("http://127.0.0.1:{port}/start"));
        let response = execute_http(
            &req,
            NetworkPolicy {
                allow_local_network: true,
            },
        )
        .unwrap();
        assert_eq!(response.status_code, 200);
        assert_eq!(String::from_utf8_lossy(&response.body), "redirect-final");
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
