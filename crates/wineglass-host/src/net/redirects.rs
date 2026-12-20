//! NSURLRequest redirect policy for the mediated host HTTP transport.
//!
//! Foundation never hands a 3xx to the guest that asked for a URL: the URL
//! loading system follows the `Location` chain itself and reports only the
//! final response (or `NSURLErrorHTTPTooManyRedirects`, -1007). This module is
//! the host-side equivalent, kept transport agnostic so the plain HTTP path,
//! the pinned HTTPS path and tests all share one policy:
//!
//! * follows 301, 302, 303, 307 and 308; 300, 304, 305 and 306 are delivered
//!   to the caller untouched (304 in particular is not a redirect),
//! * applies the URL loading system's method rules: 303 becomes `GET` (`HEAD`
//!   stays `HEAD`), 301/302 turn a `POST` into a `GET`, 307/308 keep both the
//!   method and the body,
//! * preserves headers across hops, because they are part of the request and
//!   the URL loading system re-sends them, while dropping the ones that cannot
//!   survive a hop: entity headers when the body is dropped, `Host` (it is
//!   recomputed from the new URL), `Expect`, and the hop-by-hop set from
//!   RFC 7230 section 6.1,
//! * resolves relative, root-relative, protocol-relative, query-only and
//!   fragment-only `Location` values against the current URL per RFC 3986
//!   section 5.2, including dot-segment removal,
//! * stops after [`MAX_REDIRECT_HOPS`] (16, the documented URL loading system
//!   threshold) with [`Error::TooManyHops`], which the caller maps to -1007.
//!
//! Redirect targets are not re-validated here: every transport that dials on
//! behalf of a hop must still re-check `NetworkPolicy`, which is what keeps a
//! redirect from smuggling a request onto a restricted address.

use std::fmt;

/// Redirect hops followed before the request fails with the equivalent of
/// `NSURLErrorHTTPTooManyRedirects` (-1007).
///
/// Apple documents that threshold as 16 for the URL loading system, so the
/// guest sees the same cut-off it would see on iOS.
pub const MAX_REDIRECT_HOPS: usize = 16;

/// A single HTTP request in a redirect chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub url: String,
    pub method: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    /// Redirect hops already taken to reach this request.
    pub hops: usize,
}

impl Request {
    pub fn new(method: impl Into<String>, url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            method: method.into(),
            headers: Vec::new(),
            body: Vec::new(),
            hops: 0,
        }
    }

    pub fn get(url: impl Into<String>) -> Self {
        Self::new("GET", url)
    }

    pub fn post(url: impl Into<String>, body: impl Into<Vec<u8>>) -> Self {
        let mut request = Self::new("POST", url);
        request.body = body.into();
        request
    }

    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    /// Case-insensitive header lookup, last value wins as on the wire.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .rev()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// A response as the redirect policy sees it. Bodies are opaque here; the
/// transport already decoded any transfer or content encoding.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Response {
    pub fn new(status: u16) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: Vec::new(),
        }
    }

    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .rev()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// Policy failures. `TooManyHops` is -1007; `UnsupportedScheme` is -1002
/// (`NSURLErrorUnsupportedURL`); the location failures are -1000
/// (`NSURLErrorBadURL`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    TooManyHops { hops: usize, limit: usize },
    EmptyLocation { base: String },
    MalformedLocation { base: String, location: String },
    UnsupportedScheme { scheme: String },
    NotRedirect { status: u16 },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooManyHops { hops, limit } => {
                write!(f, "too many HTTP redirects ({hops} >= {limit})")
            }
            Self::EmptyLocation { base } => {
                write!(f, "empty redirect location from {base}")
            }
            Self::MalformedLocation { base, location } => {
                write!(
                    f,
                    "cannot resolve redirect location {location:?} against {base}"
                )
            }
            Self::UnsupportedScheme { scheme } => {
                write!(f, "redirect to unsupported scheme {scheme:?}")
            }
            Self::NotRedirect { status } => write!(f, "status {status} is not a redirect"),
        }
    }
}

impl std::error::Error for Error {}

/// The statuses the URL loading system follows. 304 is deliberately absent: it
/// is a cache validation reply, not a redirect, despite carrying Location.
pub fn is_redirect_status(status: u16) -> bool {
    matches!(status, 301 | 302 | 303 | 307 | 308)
}

/// Headers that describe this connection only and must not be replayed
/// (RFC 7230 section 6.1), plus `Expect` whose 100-continue handshake belongs
/// to the hop that already happened.
fn is_hop_by_hop(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "connection"
            | "keep-alive"
            | "proxy-connection"
            | "proxy-authorization"
            | "proxy-authenticate"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
            | "expect"
    )
}

/// Entity headers that are meaningless once the body is gone.
fn is_entity_header(name: &str) -> bool {
    name.to_ascii_lowercase().starts_with("content-")
}

/// Computes the request for the next hop of a redirect chain.
///
/// `location` is the raw `Location` value; relative references are resolved
/// against `current.url`.
pub fn next_request(current: &Request, status: u16, location: &str) -> Result<Request, Error> {
    if !is_redirect_status(status) {
        return Err(Error::NotRedirect { status });
    }
    let url = resolve_reference(&current.url, location)?;
    let keep_method = match status {
        303 => current.method.eq_ignore_ascii_case("HEAD"),
        301 | 302 => !current.method.eq_ignore_ascii_case("POST"),
        _ => true,
    };
    let (method, body) = if keep_method {
        (current.method.clone(), current.body.clone())
    } else {
        ("GET".to_string(), Vec::new())
    };
    let body_dropped = body.is_empty() && !current.body.is_empty();
    let headers: Vec<(String, String)> = current
        .headers
        .iter()
        .filter(|(name, _)| {
            !name.eq_ignore_ascii_case("host")
                && !is_hop_by_hop(name)
                && !(body_dropped && is_entity_header(name))
        })
        .cloned()
        .collect();
    Ok(Request {
        url,
        method,
        headers,
        body,
        hops: current.hops + 1,
    })
}

/// True when both URLs share scheme, host and port. Used to report credential
/// forwarding across origins, which the URL loading system does by default.
pub fn origins_match(a: &str, b: &str) -> bool {
    fn origin(url: &str) -> Option<(String, String, u16)> {
        let (scheme, rest) = split_scheme(url)?;
        let (authority, _) = split_authority(rest);
        let (host, port) = split_host_port(&authority, scheme)?;
        Some((scheme.to_ascii_lowercase(), host.to_ascii_lowercase(), port))
    }
    match (origin(a), origin(b)) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

/// Resolves an RFC 3986 reference against a base URL, dropping any fragment
/// (fragments are never sent on the wire).
pub fn resolve_reference(base: &str, reference: &str) -> Result<String, Error> {
    let reference = reference.trim();
    if reference.is_empty() {
        return Err(Error::EmptyLocation {
            base: base.to_string(),
        });
    }
    let (base_scheme, base_rest) = split_scheme(base).ok_or_else(|| Error::MalformedLocation {
        base: base.to_string(),
        location: reference.to_string(),
    })?;
    if !is_web_scheme(base_scheme) {
        return Err(Error::UnsupportedScheme {
            scheme: base_scheme.to_ascii_lowercase(),
        });
    }
    let (base_authority, base_tail) = split_authority(base_rest);
    let (base_path, _base_query) = split_path_query(base_tail);

    // Absolute reference: keep it verbatim apart from normalisation.
    if let Some((scheme, rest)) = split_scheme(reference) {
        if !is_web_scheme(scheme) {
            return Err(Error::UnsupportedScheme {
                scheme: scheme.to_ascii_lowercase(),
            });
        }
        let (authority, tail) = split_authority(rest);
        if authority.is_empty() {
            return Err(Error::MalformedLocation {
                base: base.to_string(),
                location: reference.to_string(),
            });
        }
        let (path, query) = split_path_query(tail);
        let path = normalise_path(path);
        return Ok(assemble(scheme, &authority, &path, query));
    }

    // Opaque absolute URIs (data:, mailto:, javascript:) carry a scheme but no
    // authority; they are absolute, and unsupported.
    if let Some(scheme) = opaque_scheme(reference) {
        return Err(Error::UnsupportedScheme {
            scheme: scheme.to_ascii_lowercase(),
        });
    }

    // Network-path reference (//host/path) inherits the base scheme.
    if let Some(rest) = reference.strip_prefix("//") {
        let (authority, tail) = split_authority(rest);
        if authority.is_empty() {
            return Err(Error::MalformedLocation {
                base: base.to_string(),
                location: reference.to_string(),
            });
        }
        let (path, query) = split_path_query(tail);
        let path = normalise_path(path);
        return Ok(assemble(base_scheme, &authority, &path, query));
    }

    // Fragment-only reference: same document.
    if reference.starts_with('#') {
        return Ok(strip_fragment(base).to_string());
    }

    // Query-only reference replaces the query, keeps the path.
    if let Some(query) = reference.strip_prefix('?') {
        return Ok(assemble(
            base_scheme,
            &base_authority,
            &normalise_path(base_path),
            Some(strip_fragment(query)),
        ));
    }

    let (ref_path, ref_query) = split_path_query(reference);
    if ref_path.starts_with('/') {
        return Ok(assemble(
            base_scheme,
            &base_authority,
            &normalise_path(ref_path),
            ref_query,
        ));
    }

    // Relative path: merge with the base directory, then remove dot segments.
    let directory = match base_path.rfind('/') {
        Some(index) => &base_path[..=index],
        None => "/",
    };
    let merged = format!("{directory}{ref_path}");
    Ok(assemble(
        base_scheme,
        &base_authority,
        &normalise_path(&merged),
        ref_query,
    ))
}

/// Follows the whole redirect chain, delegating every hop to `send`.
///
/// Each hop emits one `[wineglass:net-redirect]` line so device logs show the
/// chain and the header policy in action.
pub fn execute<F, E>(initial: Request, mut send: F) -> Result<Outcome, Failure<E>>
where
    F: FnMut(&Request) -> Result<Response, E>,
{
    let mut request = initial;
    let mut redirects = 0usize;
    loop {
        let response = send(&request).map_err(Failure::Transport)?;
        let location = if is_redirect_status(response.status) {
            response.header("location").map(str::to_string)
        } else {
            None
        };
        let Some(location) = location else {
            return Ok(Outcome {
                response,
                request,
                redirects,
            });
        };
        // A 3xx with a blank Location has nowhere to go. Deliver the response
        // rather than failing the task: there is nothing to follow, and
        // inventing a target would be worse.
        if location.trim().is_empty() {
            eprintln!(
                "[wineglass:net-redirect] empty-location status={} url={}",
                response.status, request.url
            );
            return Ok(Outcome {
                response,
                request,
                redirects,
            });
        }
        if redirects >= MAX_REDIRECT_HOPS {
            eprintln!(
                "[wineglass:net-redirect] limit hops={redirects} status={} url={}",
                response.status, request.url
            );
            return Err(Failure::Policy(Error::TooManyHops {
                hops: redirects,
                limit: MAX_REDIRECT_HOPS,
            }));
        }
        let next = next_request(&request, response.status, &location).map_err(Failure::Policy)?;
        let body = match (request.body.is_empty(), next.body.is_empty()) {
            (true, true) => "absent",
            (false, true) => "dropped",
            _ => "kept",
        };
        eprintln!(
            "[wineglass:net-redirect] hop={} status={} from={} to={} method={} body={body} cross_origin={}",
            redirects + 1,
            response.status,
            request.url,
            next.url,
            next.method,
            !origins_match(&request.url, &next.url),
        );
        redirects += 1;
        request = next;
    }
}

/// Final state of a redirect chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    pub response: Response,
    pub request: Request,
    /// Number of redirects that were followed.
    pub redirects: usize,
}

/// Either the policy refused the chain or the transport failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure<E> {
    Policy(Error),
    Transport(E),
}

impl<E: fmt::Display> fmt::Display for Failure<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Policy(error) => write!(f, "{error}"),
            Self::Transport(error) => write!(f, "{error}"),
        }
    }
}

fn is_web_scheme(scheme: &str) -> bool {
    scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")
}

fn split_scheme(url: &str) -> Option<(&str, &str)> {
    let index = url.find("://")?;
    let scheme = &url[..index];
    let mut bytes = scheme.bytes();
    if !bytes.next().is_some_and(|b| b.is_ascii_alphabetic()) {
        return None;
    }
    if !bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.')) {
        return None;
    }
    Some((scheme, &url[index + 3..]))
}

/// Detects an opaque absolute URI (`data:`, `mailto:`, `javascript:`): a scheme
/// followed by ':' that appears before any '/', '?' or '#' in the reference.
fn opaque_scheme(reference: &str) -> Option<&str> {
    let colon = reference.find(':')?;
    let scheme = &reference[..colon];
    if reference[..colon].contains(['/', '?', '#']) {
        return None;
    }
    let mut bytes = scheme.bytes();
    if !bytes.next().is_some_and(|b| b.is_ascii_alphabetic()) {
        return None;
    }
    if !bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.')) {
        return None;
    }
    Some(scheme)
}

fn split_authority(rest: &str) -> (String, &str) {
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    (rest[..end].to_string(), &rest[end..])
}

fn split_host_port(authority: &str, scheme: &str) -> Option<(String, u16)> {
    let default_port = if scheme.eq_ignore_ascii_case("https") {
        443
    } else {
        80
    };
    let host_port = authority
        .rsplit_once('@')
        .map_or(authority, |(_, rest)| rest);
    if let Some(stripped) = host_port.strip_prefix('[') {
        let (host, after) = stripped.split_once(']')?;
        let port = match after.strip_prefix(':') {
            Some(digits) => digits.parse().ok()?,
            None => default_port,
        };
        return Some((host.to_string(), port));
    }
    match host_port.rsplit_once(':') {
        Some((host, digits)) => Some((host.to_string(), digits.parse().ok()?)),
        None => Some((host_port.to_string(), default_port)),
    }
}

fn strip_fragment(value: &str) -> &str {
    value.split('#').next().unwrap_or("")
}

fn split_path_query(tail: &str) -> (&str, Option<&str>) {
    let tail = strip_fragment(tail);
    match tail.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (tail, None),
    }
}

fn assemble(scheme: &str, authority: &str, path: &str, query: Option<&str>) -> String {
    // An empty path stays empty, as RFC 3986 section 5.3 recomposition
    // requires ("//g" resolves to "http://g"). The transport sends "/" on the
    // wire for an empty path.
    match query {
        Some(query) => format!("{scheme}://{authority}{path}?{query}"),
        None => format!("{scheme}://{authority}{path}"),
    }
}

fn normalise_path(path: &str) -> String {
    if path.is_empty() {
        return String::new();
    }
    let absolute = path.starts_with('/');
    let trailing_slash = path.ends_with('/') || path.ends_with("/.") || path.ends_with("/..");
    let mut segments: Vec<&str> = Vec::new();
    for segment in path.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                segments.pop();
            }
            other => segments.push(other),
        }
    }
    let mut out = String::new();
    if absolute {
        out.push('/');
    }
    out.push_str(&segments.join("/"));
    if trailing_slash && !out.ends_with('/') {
        out.push('/');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc;

    fn resolve(base: &str, reference: &str) -> String {
        resolve_reference(base, reference).expect("reference resolves")
    }

    #[test]
    fn follows_only_the_statuses_the_url_loading_system_follows() {
        for status in [301, 302, 303, 307, 308] {
            assert!(is_redirect_status(status), "{status} is a redirect");
        }
        for status in [0, 200, 204, 300, 304, 305, 306, 400, 404, 500] {
            assert!(!is_redirect_status(status), "{status} is not a redirect");
        }
    }

    #[test]
    fn three_oh_three_rewrites_post_to_get_and_drops_entity_headers() {
        let current = Request::post("https://example.com/form", b"a=1".to_vec())
            .with_header("Content-Type", "application/x-www-form-urlencoded")
            .with_header("Content-Length", "3")
            .with_header("Authorization", "Bearer token")
            .with_header("X-Trace", "abc");
        let next = next_request(&current, 303, "/done").expect("resolves");
        assert_eq!(next.method, "GET");
        assert!(next.body.is_empty());
        assert_eq!(next.url, "https://example.com/done");
        assert_eq!(next.header("authorization"), Some("Bearer token"));
        assert_eq!(next.header("x-trace"), Some("abc"));
        assert_eq!(next.header("content-type"), None);
        assert_eq!(next.header("content-length"), None);
        assert_eq!(next.hops, 1);
    }

    #[test]
    fn three_oh_seven_and_eight_keep_method_and_body() {
        let current = Request::post("https://example.com/upload", b"payload".to_vec())
            .with_header("Content-Type", "application/octet-stream");
        for status in [307, 308] {
            let next = next_request(&current, status, "https://example.com/upload2").unwrap();
            assert_eq!(next.method, "POST", "{status} keeps POST");
            assert_eq!(next.body, b"payload");
            assert_eq!(
                next.header("content-type"),
                Some("application/octet-stream")
            );
        }
    }

    #[test]
    fn three_oh_one_and_two_downgrade_only_post() {
        let post = Request::post("http://example.com/p", b"x".to_vec());
        let next = next_request(&post, 301, "/q").unwrap();
        assert_eq!((next.method.as_str(), next.body.len()), ("GET", 0));

        let put = Request::new("PUT", "http://example.com/p");
        let next = next_request(&put, 302, "/q").unwrap();
        assert_eq!(next.method, "PUT");

        let head = Request::new("HEAD", "http://example.com/p");
        let next = next_request(&head, 303, "/q").unwrap();
        assert_eq!(next.method, "HEAD");
    }

    #[test]
    fn drops_host_and_hop_by_hop_headers_but_preserves_the_rest() {
        let current = Request::get("https://example.com/a")
            .with_header("Host", "example.com")
            .with_header("Connection", "keep-alive")
            .with_header("Transfer-Encoding", "chunked")
            .with_header("Expect", "100-continue")
            .with_header("Cookie", "sid=1")
            .with_header("Accept", "application/json")
            .with_header("User-Agent", "Guest/1.0");
        let next = next_request(&current, 302, "https://cdn.example.net/b").unwrap();
        assert_eq!(next.header("host"), None);
        assert_eq!(next.header("connection"), None);
        assert_eq!(next.header("transfer-encoding"), None);
        assert_eq!(next.header("expect"), None);
        assert_eq!(next.header("cookie"), Some("sid=1"));
        assert_eq!(next.header("accept"), Some("application/json"));
        assert_eq!(next.header("user-agent"), Some("Guest/1.0"));
    }

    #[test]
    fn resolves_every_location_form_against_the_base_url() {
        let base = "https://example.com/a/b?q=1#frag";
        assert_eq!(resolve(base, "/x"), "https://example.com/x");
        assert_eq!(resolve(base, "c"), "https://example.com/a/c");
        assert_eq!(resolve(base, "../c"), "https://example.com/c");
        assert_eq!(resolve(base, "./c/"), "https://example.com/a/c/");
        assert_eq!(resolve(base, "c?k=v"), "https://example.com/a/c?k=v");
        assert_eq!(resolve(base, "?z=2"), "https://example.com/a/b?z=2");
        assert_eq!(
            resolve(base, "//other.example/y"),
            "https://other.example/y"
        );
        assert_eq!(
            resolve(base, "http://plain.example/z"),
            "http://plain.example/z"
        );
        assert_eq!(resolve(base, "/a/./b/../c"), "https://example.com/a/c");
        assert_eq!(
            resolve(base, "#only-fragment"),
            "https://example.com/a/b?q=1"
        );
        assert_eq!(resolve("https://example.com", "x"), "https://example.com/x");
        assert_eq!(
            resolve("http://example.com:8080/a/b", "c"),
            "http://example.com:8080/a/c"
        );
    }

    #[test]
    fn refuses_locations_that_are_not_http_or_https() {
        for reference in [
            "ftp://example.com/x",
            "file:///etc/passwd",
            "data:text/plain,x",
        ] {
            let error = resolve_reference("https://example.com/a", reference).unwrap_err();
            assert!(
                matches!(error, Error::UnsupportedScheme { .. }),
                "{reference} -> {error:?}"
            );
        }
        let error = resolve_reference("https://example.com/a", "   ").unwrap_err();
        assert!(matches!(error, Error::EmptyLocation { .. }));
        let error = resolve_reference("https://example.com/a", "http:///nohost").unwrap_err();
        assert!(matches!(error, Error::MalformedLocation { .. }));
    }

    #[test]
    fn refuses_to_advance_on_a_non_redirect_status() {
        let current = Request::get("https://example.com/a");
        assert_eq!(
            next_request(&current, 304, "/b").unwrap_err(),
            Error::NotRedirect { status: 304 }
        );
    }

    #[test]
    fn stops_after_the_hop_limit_instead_of_looping() {
        let mut sends = 0usize;
        let outcome: Result<Outcome, Failure<()>> =
            execute(Request::get("https://loop.example/0"), |request| {
                sends += 1;
                assert_eq!(request.hops, sends - 1);
                Ok(Response::new(302).with_header("Location", "/next"))
            });
        assert_eq!(
            outcome.unwrap_err(),
            Failure::Policy(Error::TooManyHops {
                hops: MAX_REDIRECT_HOPS,
                limit: MAX_REDIRECT_HOPS
            })
        );
        assert_eq!(sends, MAX_REDIRECT_HOPS + 1, "limit + the first request");
    }

    #[test]
    fn delivers_a_cache_validation_reply_with_a_location_untouched() {
        let outcome = execute(Request::get("https://example.com/a"), |_| {
            Ok::<Response, ()>(Response::new(304).with_header("Location", "/elsewhere"))
        })
        .expect("no redirect followed");
        assert_eq!(outcome.response.status, 304);
        assert_eq!(outcome.redirects, 0);
        assert_eq!(outcome.request.url, "https://example.com/a");
    }

    #[test]
    fn reports_a_transport_error_without_swallowing_it() {
        let outcome: Result<Outcome, Failure<&str>> =
            execute(Request::get("https://example.com/a"), |_| {
                Err("tls handshake failed")
            });
        assert_eq!(
            outcome.unwrap_err(),
            Failure::Transport("tls handshake failed")
        );
    }

    #[test]
    fn matches_the_rfc_3986_reference_resolution_examples() {
        // RFC 3986 section 5.4.1 normal examples, base http://a/b/c/d;p?q.
        // Fragments are stripped because they are never sent on the wire, and
        // the empty reference (which RFC 3986 resolves to the base) is refused
        // by the resolver as a redirect with nowhere to go.
        let base = "http://a/b/c/d;p?q";
        for (reference, expected) in [
            ("g", "http://a/b/c/g"),
            ("./g", "http://a/b/c/g"),
            ("g/", "http://a/b/c/g/"),
            ("/g", "http://a/g"),
            ("//g", "http://g"),
            ("?y", "http://a/b/c/d;p?y"),
            ("g?y", "http://a/b/c/g?y"),
            ("#s", "http://a/b/c/d;p?q"),
            ("g#s", "http://a/b/c/g"),
            ("g?y#s", "http://a/b/c/g?y"),
            (";x", "http://a/b/c/;x"),
            ("g;x", "http://a/b/c/g;x"),
            ("g;x?y#s", "http://a/b/c/g;x?y"),
            (".", "http://a/b/c/"),
            ("..", "http://a/b/"),
            ("../g", "http://a/b/g"),
            ("../..", "http://a/"),
            ("../../", "http://a/"),
            ("../../g", "http://a/g"),
        ] {
            assert_eq!(
                resolve(base, reference),
                expected,
                "reference {reference:?}"
            );
        }
        // RFC 3986 section 5.4.2 abnormal examples.
        for (reference, expected) in [
            ("../../../g", "http://a/g"),
            ("../../../../g", "http://a/g"),
            ("/./g", "http://a/g"),
            ("/../g", "http://a/g"),
            ("g.", "http://a/b/c/g."),
            (".g", "http://a/b/c/.g"),
            ("g..", "http://a/b/c/g.."),
            ("..g", "http://a/b/c/..g"),
            ("./../g", "http://a/b/g"),
            ("./g/.", "http://a/b/c/g/"),
            ("g/./h", "http://a/b/c/g/h"),
            ("g/../h", "http://a/b/c/h"),
            ("g;x=1/./y", "http://a/b/c/g;x=1/y"),
            ("g;x=1/../y", "http://a/b/c/y"),
            ("g?y/./x", "http://a/b/c/g?y/./x"),
            ("g?y/../x", "http://a/b/c/g?y/../x"),
        ] {
            assert_eq!(
                resolve(base, reference),
                expected,
                "reference {reference:?}"
            );
        }
    }

    #[test]
    fn delivers_a_redirect_with_a_blank_location_instead_of_failing() {
        let outcome = execute(Request::get("https://example.com/a"), |_| {
            Ok::<Response, ()>(Response::new(302).with_header("Location", "  "))
        })
        .expect("blank location is not an error");
        assert_eq!(outcome.response.status, 302);
        assert_eq!(outcome.redirects, 0);
    }

    #[test]
    fn compares_origins_including_the_default_port() {
        assert!(origins_match(
            "https://example.com/a",
            "https://example.com:443/b"
        ));
        assert!(!origins_match(
            "https://example.com/a",
            "http://example.com/a"
        ));
        assert!(!origins_match(
            "https://example.com/a",
            "https://cdn.example.net/a"
        ));
    }

    /// Minimal HTTP/1.1 client used by the socket tests below. It is test-only
    /// on purpose: production hops go through the mediated transports.
    fn socket_get(request: &Request) -> Result<Response, String> {
        let (scheme, rest) = split_scheme(&request.url).ok_or("bad url")?;
        assert_eq!(scheme, "http", "the socket test uses plain HTTP");
        let (authority, tail) = split_authority(rest);
        let (path, query) = split_path_query(tail);
        let target = match query {
            Some(query) => format!("{path}?{query}"),
            None => path.to_string(),
        };
        let addr = if authority.contains(':') {
            authority.clone()
        } else {
            format!("{authority}:80")
        };
        let mut stream =
            std::net::TcpStream::connect(&addr).map_err(|e| format!("connect {addr}: {e}"))?;
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .ok();
        let mut wire = format!(
            "{} {target} HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n",
            request.method
        );
        for (name, value) in &request.headers {
            wire.push_str(&format!("{name}: {value}\r\n"));
        }
        wire.push_str("\r\n");
        stream
            .write_all(wire.as_bytes())
            .map_err(|e| format!("write: {e}"))?;
        let mut raw = Vec::new();
        stream
            .read_to_end(&mut raw)
            .map_err(|e| format!("read: {e}"))?;
        let split = raw
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .ok_or("no header terminator")?;
        let head = String::from_utf8_lossy(&raw[..split]).to_string();
        let mut lines = head.lines();
        let status = lines
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .and_then(|code| code.parse::<u16>().ok())
            .ok_or("bad status line")?;
        let mut response = Response::new(status);
        for line in lines {
            if let Some((name, value)) = line.split_once(':') {
                response
                    .headers
                    .push((name.trim().to_string(), value.trim().to_string()));
            }
        }
        response.body = raw[split + 4..].to_vec();
        response.body = String::from_utf8_lossy(&response.body)
            .trim_end()
            .as_bytes()
            .to_vec();
        Ok(response)
    }

    #[test]
    fn follows_a_relative_redirect_against_a_real_socket_server() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = mpsc::channel::<String>();

        let server = std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut socket, _) = listener.accept().expect("accept");
                let mut buf = [0u8; 4096];
                let read = socket.read(&mut buf).expect("read request");
                let text = String::from_utf8_lossy(&buf[..read]).to_string();
                let request_line = text.lines().next().unwrap_or("").to_string();
                if request_line.starts_with("GET /start ") {
                    let _ = socket.write_all(
                        b"HTTP/1.1 302 Found\r\nLocation: /final\r\nContent-Length: 0\r\n\r\n",
                    );
                } else {
                    // Echo the preserved custom header so the client can prove
                    // it survived the hop.
                    let seen = text
                        .lines()
                        .find(|line| line.to_ascii_lowercase().starts_with("x-wineglass-test:"))
                        .map(|line| {
                            line.split_once(':')
                                .map_or("", |(_, v)| v.trim())
                                .to_string()
                        })
                        .unwrap_or_else(|| "missing".to_string());
                    tx.send(seen.clone()).ok();
                    let body = seen.into_bytes();
                    let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len());
                    let _ = socket.write_all(head.as_bytes());
                    let _ = socket.write_all(&body);
                }
            }
        });

        let start = format!("http://127.0.0.1:{port}/start");
        let request = Request::get(&start).with_header("X-Wineglass-Test", "header-kept");
        let outcome = execute(request, socket_get).expect("redirect chain completes");
        assert_eq!(outcome.response.status, 200);
        assert_eq!(outcome.redirects, 1);
        assert_eq!(
            outcome.request.url,
            format!("http://127.0.0.1:{port}/final")
        );
        assert_eq!(
            String::from_utf8_lossy(&outcome.response.body),
            "header-kept",
            "the custom header reached the redirect target"
        );
        assert_eq!(
            rx.recv().expect("server recorded the second hop"),
            "header-kept"
        );
        server.join().expect("server thread");
    }

    /// Live check against a real public host. Ignored by default because it
    /// needs outbound network; run with `-- --ignored`.
    #[test]
    #[ignore = "needs outbound network to httpbin.org"]
    fn follows_a_public_redirect_chain_and_preserves_headers() {
        let url = "http://httpbin.org/redirect-to?url=/headers";
        let request = Request::get(url).with_header("X-Wineglass-Redirect", "t008");
        let outcome = execute(request, socket_get).expect("public redirect chain completes");
        assert_eq!(outcome.redirects, 1, "httpbin redirects once");
        assert_eq!(outcome.response.status, 200);
        assert!(outcome.request.url.contains("httpbin.org"));
        let body = String::from_utf8_lossy(&outcome.response.body).to_ascii_lowercase();
        assert!(
            body.contains("wineglass-redirect"),
            "final response echoed the preserved header: {body}"
        );
        assert!(body.contains("t008"), "header value survived the hop");
    }
}
