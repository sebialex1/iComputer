//! Single HTTPS hop. A checked address pins the connection while the URL
//! hostname remains authoritative for TLS verification. The hop is completed
//! by OS curl, or by an in-process TLS client on platforms without curl.
#![cfg_attr(target_os = "android", allow(dead_code, unused_imports))]
use super::{HttpResponse, NetworkError, NetworkPolicy};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, ToSocketAddrs};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};
use url::{Host, Url};

const MAX_URL: usize = 8 * 1024;
const MAX_REQUEST_BODY: usize = 64 * 1024;
const MAX_HEADERS: usize = 64;
const MAX_REQUEST_HEADERS_BYTES: usize = 16 * 1024;
pub(super) const MAX_RESPONSE_HEADERS_BYTES: usize = 64 * 1024;
pub(super) const MAX_RESPONSE_BODY: usize = 8 * 1024 * 1024;
const MAX_TIME: Duration = Duration::from_secs(30);
const MAX_DNS_TIME: Duration = Duration::from_secs(5);
const MAX_DNS_ANSWERS: usize = 32;
const MAX_DNS_WORKERS: usize = 4;
static DNS_WORKERS: AtomicUsize = AtomicUsize::new(0);

pub(super) struct Request<'a> {
    pub url: &'a str,
    pub method: &'a str,
    pub headers: &'a [(String, String)],
    pub body: &'a [u8],
    pub timeout: Duration,
    pub policy: NetworkPolicy,
}

/// One validated HTTPS hop: the URL the guest asked for, the pinned numeric
/// address that was DNS-checked and route-authorized, and the exact request
/// bytes to send. Both the OS curl transport and the pure-Rust TLS transport
/// consume this, so they act on identical, already-vetted inputs.
pub(super) struct Hop {
    pub url: Url,
    pub port: u16,
    pub name: Option<String>,
    pub address: IpAddr,
    pub method: String,
    pub headers: Vec<(String, String)>,
    pub body: String,
    pub time: Duration,
}

pub(super) fn execute(request: Request<'_>) -> Result<HttpResponse, NetworkError> {
    execute_scoped(request, |_, _| true)
}

pub(super) fn execute_scoped(
    request: Request<'_>,
    authorize_host: impl FnOnce(&str, u16) -> bool,
) -> Result<HttpResponse, NetworkError> {
    execute_with_route(
        request,
        authorize_host,
        resolve_host,
        super::public_route::authorize,
        https_transport,
    )
}

/// Android ships no OS curl, so its HTTPS hop is completed in-process by a
/// pure-Rust TLS client. Everywhere else keeps the existing curl transport.
#[cfg(target_os = "android")]
fn https_transport(hop: Hop) -> Result<Vec<u8>, NetworkError> {
    super::https_tls::run(hop)
}

#[cfg(not(target_os = "android"))]
fn https_transport(hop: Hop) -> Result<Vec<u8>, NetworkError> {
    run_curl(hop)
}

fn io(message: &'static str) -> NetworkError {
    NetworkError::Io(message.into())
}

fn invalid(message: &'static str) -> NetworkError {
    NetworkError::InvalidUrl(message.into())
}

fn denied(message: &'static str) -> NetworkError {
    NetworkError::BlockedByPolicy(message.into())
}

fn remaining(until: Instant) -> Result<Duration, NetworkError> {
    let time = until.saturating_duration_since(Instant::now());
    if time < Duration::from_millis(1) {
        Err(io("HTTPS request deadline exceeded"))
    } else {
        Ok(time)
    }
}

fn execute_with_route<H, R, A, T>(
    req: Request<'_>,
    authorize_host: H,
    resolve: R,
    authorize: A,
    transport: T,
) -> Result<HttpResponse, NetworkError>
where
    H: FnOnce(&str, u16) -> bool,
    R: FnOnce(&str, u16, Duration) -> Result<Vec<SocketAddr>, NetworkError>,
    A: FnOnce(SocketAddr) -> bool,
    T: FnOnce(Hop) -> Result<Vec<u8>, NetworkError>,
{
    let deadline = Instant::now() + req.timeout.clamp(Duration::from_secs(1), MAX_TIME);
    let url = parse_url(req.url)?;
    let method = request_method(req.method, req.body)?;
    let body = checked_body(req.body)?;
    validate_headers(req.headers)?;
    let port = url
        .port_or_known_default()
        .ok_or_else(|| invalid("bad HTTPS port"))?;
    let host = url.host().ok_or_else(|| invalid("missing HTTPS host"))?;
    let canonical = match host {
        Host::Domain(name) => name.trim_end_matches('.').to_owned(),
        Host::Ipv4(ip) => ip.to_string(),
        Host::Ipv6(ip) => ip.to_string(),
    };
    if !authorize_host(&canonical, port) {
        return Err(denied("HTTPS host is not approved by the launch policy"));
    }
    let (pin_name, address) = match host {
        Host::Domain(host) => {
            if !req.policy.allow_local_network {
                let key = host.trim_end_matches('.');
                if key == "localhost" || key.ends_with(".localhost") || key.ends_with(".local") {
                    return Err(denied("local HTTPS host is not allowed"));
                }
            }
            let answers = resolve(host, port, remaining(deadline)?.min(MAX_DNS_TIME))?;
            if answers.is_empty() || answers.len() > MAX_DNS_ANSWERS {
                return Err(io("HTTPS resolution produced no bounded route"));
            }
            for answer in &answers {
                if answer.port() != port
                    || matches!(answer, SocketAddr::V6(v6) if v6.scope_id() != 0)
                {
                    return Err(denied("invalid HTTPS route"));
                }
                check_ip(answer.ip(), req.policy)?;
            }
            (Some(host), answers[0].ip())
        }
        // Literal addresses have no second DNS decision to pin; the canonical
        // URL still requires an appropriate certificate for that literal.
        Host::Ipv4(ip) => (None, IpAddr::V4(ip)),
        Host::Ipv6(ip) => (None, IpAddr::V6(ip)),
    };
    check_ip(address, req.policy)?;
    // An apparently public address can still name an on-link service through
    // the host routing table. Check the exact pinned numeric endpoint, and
    // fail closed even if OS route information is unavailable.
    let route_address = match address {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(address),
        _ => address,
    };
    if !authorize(SocketAddr::new(route_address, port)) {
        return Err(denied("HTTPS route is not an authorized public route"));
    }
    let pinned_name = pin_name.map(str::to_owned);
    let hop = Hop {
        url,
        port,
        name: pinned_name,
        address,
        method: method.to_owned(),
        headers: req.headers.to_vec(),
        body: body.to_owned(),
        time: remaining(deadline)?,
    };
    parse_response(&transport(hop)?)
}

fn parse_url(input: &str) -> Result<Url, NetworkError> {
    let (scheme, tail) = input
        .split_once("://")
        .ok_or_else(|| invalid("missing HTTPS scheme"))?;
    let authority = tail.split(['/', '?', '#']).next().unwrap_or("");
    if input.len() > MAX_URL
        || !scheme.eq_ignore_ascii_case("https")
        || authority.is_empty()
        || authority.contains(['@', '%'])
        || input.contains(['\\', '#'])
        || input.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(invalid("invalid HTTPS URL or authority"));
    }
    let url = Url::parse(input).map_err(|_| invalid("invalid HTTPS URL or authority"))?;
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
        || url.port_or_known_default() == Some(0)
        || url.host().is_none()
    {
        return Err(invalid("invalid HTTPS URL or authority"));
    }
    if let Some(Host::Domain(host)) = url.host() {
        let domain = host.strip_suffix('.').unwrap_or(host);
        if domain.is_empty()
            || domain.len() > 253
            || !domain.split('.').all(|label| {
                !label.is_empty()
                    && label.len() <= 63
                    && !label.starts_with('-')
                    && !label.ends_with('-')
                    && label
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || c == b'-')
            })
        {
            return Err(invalid("invalid HTTPS hostname"));
        }
    }
    Ok(url)
}

fn public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !(a == 0
        || a == 10
        || a == 127
        || a >= 224
        || (a == 100 && (64..=127).contains(&b)) // shared CGNAT space
        || (a == 169 && b == 254)
        || (a == 172 && (16..=31).contains(&b))
        || (a == 192 && (
            (b == 0 && (c == 0 || c == 2))
            || b == 168
            || (b == 88 && c == 99)
        ))
        || (a == 198 && (b == 18 || b == 19 || (b == 51 && c == 100)))
        || (a == 203 && b == 0 && c == 113))
}

fn check_ip(ip: IpAddr, policy: NetworkPolicy) -> Result<(), NetworkError> {
    // Mapped IPv4 must be subject to the same policy as native IPv4.
    let ip = match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(ip),
        IpAddr::V4(_) => ip,
    };
    if ip.is_unspecified() || ip.is_multicast() || ip == IpAddr::V4(Ipv4Addr::BROADCAST) {
        return Err(denied("HTTPS destination is not unicast"));
    }
    let public = match ip {
        IpAddr::V4(v4) => public_v4(v4),
        IpAddr::V6(v6) => {
            let [a, b, ..] = v6.segments();
            // Exclude non-global and address-embedding transition prefixes.
            a & 0xe000 == 0x2000
                && !(a == 0x2001 && (b <= 0x1ff || b == 0xdb8))
                && a != 0x2002
                && !(a == 0x3fff && b <= 0x0fff)
        }
    };
    if !public && !policy.allow_local_network {
        return Err(denied("restricted HTTPS destination"));
    }
    Ok(())
}

struct DnsLease;

impl Drop for DnsLease {
    fn drop(&mut self) {
        DNS_WORKERS.fetch_sub(1, Ordering::Release);
    }
}

fn resolve_host(host: &str, port: u16, wait: Duration) -> Result<Vec<SocketAddr>, NetworkError> {
    // A timed-out OS resolver can continue internally; keep its outstanding
    // worker count bounded while promptly returning the caller's timeout.
    let start = Instant::now();
    let count = DNS_WORKERS.fetch_add(1, Ordering::AcqRel);
    let lease = DnsLease;
    if count >= MAX_DNS_WORKERS {
        return Err(io("HTTPS resolver is busy"));
    }
    // Use an absolute lookup name to avoid private host DNS search suffixes.
    let host = format!("{}.", host.trim_end_matches('.'));
    let (send, receive) = mpsc::sync_channel(1);
    thread::Builder::new()
        .name("wineglass-dns".into())
        .spawn(move || {
            let _lease = lease;
            let resolved = (host.as_str(), port)
                .to_socket_addrs()
                .map(|addrs| addrs.take(MAX_DNS_ANSWERS + 1).collect::<Vec<_>>());
            let _ = send.send(resolved);
        })
        .map_err(|_| io("could not start HTTPS resolver"))?;
    receive
        .recv_timeout(wait.saturating_sub(start.elapsed()))
        .map_err(|_| io("HTTPS resolution deadline exceeded"))?
        .map_err(|_| io("HTTPS resolution failed"))
}

fn request_method(input: &str, body: &[u8]) -> Result<String, NetworkError> {
    if input.len() > 8 {
        return Err(invalid("unsupported HTTPS method"));
    }
    let verb = input.to_ascii_uppercase();
    if !matches!(
        verb.as_str(),
        "GET" | "HEAD" | "POST" | "PUT" | "PATCH" | "DELETE" | "OPTIONS"
    ) {
        return Err(invalid("unsupported HTTPS method"));
    }
    if body.len() > MAX_REQUEST_BODY
        || (!body.is_empty() && matches!(verb.as_str(), "GET" | "HEAD"))
    {
        return Err(invalid("unsupported HTTPS request body"));
    }
    Ok(verb)
}

fn checked_body(bytes: &[u8]) -> Result<&str, NetworkError> {
    let body = std::str::from_utf8(bytes).map_err(|_| invalid("HTTPS upload must be UTF-8"))?;
    if body
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\r' | '\n' | '\t'))
    {
        return Err(invalid("unsupported control byte in HTTPS upload"));
    }
    Ok(body)
}

fn header_token(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_".contains(&b) || matches!(b, 0x60 | b'|' | b'~')
}

fn validate_headers(headers: &[(String, String)]) -> Result<(), NetworkError> {
    if headers.len() > MAX_HEADERS {
        return Err(invalid("too many HTTPS headers"));
    }
    let mut total = 0usize;
    for (name, value) in headers {
        total = total.saturating_add(name.len()).saturating_add(value.len());
        let stripped = name.to_ascii_lowercase();
        if total > MAX_REQUEST_HEADERS_BYTES
            || name.is_empty()
            || !name.bytes().all(header_token)
            || value.bytes().any(|b| (b < 0x20 && b != b'\t') || b == 0x7f)
            || stripped.starts_with("proxy-")
            || matches!(
                stripped.as_str(),
                "host"
                    | "connection"
                    | "content-length"
                    | "transfer-encoding"
                    | "te"
                    | "trailer"
                    | "upgrade"
                    | "expect"
                    | "accept-encoding"
            )
        {
            return Err(invalid("unsupported HTTPS request header"));
        }
    }
    Ok(())
}

fn add_option(config: &mut String, option: &str, value: &str) {
    config.push_str(option);
    config.push_str(" = \"");
    for c in value.chars() {
        match c {
            '"' => config.push_str("\\\""),
            '\\' => config.push_str("\\\\"),
            '\t' => config.push_str("\\t"),
            '\r' => config.push_str("\\r"),
            '\n' => config.push_str("\\n"),
            _ => config.push(c),
        }
    }
    config.push_str("\"\n");
}

/// One HTTP/1.1 request with `Connection: close`, so the response arrives as a
/// complete byte stream that the shared response parser can read unchanged.
pub(super) fn serialize_request(hop: &Hop) -> Vec<u8> {
    let mut target = hop.url.path().to_owned();
    if target.is_empty() {
        target.push('/');
    }
    if let Some(query) = hop.url.query() {
        target.push('?');
        target.push_str(query);
    }
    let host = match hop.url.host_str() {
        Some(host) if host.contains(':') && !host.starts_with('[') => format!("[{host}]"),
        Some(host) => host.trim_end_matches('.').to_owned(),
        None => hop.address.to_string(),
    };
    let authority = if hop.port == 443 {
        host
    } else {
        format!("{host}:{}", hop.port)
    };
    let mut head = format!("{} {target} HTTP/1.1\r\nHost: {authority}\r\n", hop.method);
    if !hop
        .headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("accept"))
    {
        head.push_str("Accept: */*\r\n");
    }
    // The response parser hands the body on as bytes with no content decoding,
    // so ask for an unfiltered representation rather than risk a compressed one.
    if !hop
        .headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("accept-encoding"))
    {
        head.push_str("Accept-Encoding: identity\r\n");
    }
    head.push_str("Connection: close\r\n");
    if !hop.body.is_empty() || !matches!(hop.method.as_str(), "GET" | "HEAD") {
        head.push_str(&format!("Content-Length: {}\r\n", hop.body.len()));
    }
    for (name, value) in &hop.headers {
        head.push_str(name);
        head.push_str(": ");
        head.push_str(value);
        head.push_str("\r\n");
    }
    head.push_str("\r\n");
    let mut request = head.into_bytes();
    request.extend_from_slice(hop.body.as_bytes());
    request
}

fn curl_config(
    url: &Url,
    port: u16,
    name: Option<&str>,
    address: IpAddr,
    method: &str,
    headers: &[(String, String)],
    body: &str,
    time: Duration,
) -> String {
    // Only generated config on stdin; no secret request values on argv.
    let mut cfg = String::from(
        "silent\ninclude\nhttp1.1\ngloboff\nno-netrc\ntlsv1.2\n\
         noproxy = \"*\"\nproxy = \"\"\nproto = \"=https\"\nproto-redir = \"=https\"\nmax-redirs = \"0\"\n",
    );
    #[cfg(windows)]
    cfg.push_str("no-ssl-auto-client-cert\n");
    add_option(&mut cfg, "max-filesize", &MAX_RESPONSE_BODY.to_string());
    add_option(&mut cfg, "max-time", &format!("{:.3}", time.as_secs_f64()));
    add_option(
        &mut cfg,
        "connect-timeout",
        &format!("{:.3}", time.min(Duration::from_secs(10)).as_secs_f64()),
    );
    if let Some(name) = name {
        let pin = match address {
            IpAddr::V4(v4) => format!("{name}:{port}:{v4}"),
            IpAddr::V6(v6) => format!("{name}:{port}:[{v6}]"),
        };
        add_option(&mut cfg, "resolve", &pin);
    }
    if method == "HEAD" {
        cfg.push_str("head\n");
    } else {
        add_option(&mut cfg, "request", method);
    }
    add_option(&mut cfg, "url", url.as_str());
    for (name, value) in headers {
        add_option(&mut cfg, "header", &format!("{name}: {value}"));
    }
    if !body.is_empty() {
        // Unlike data/data-binary, data-raw never interprets a caller's
        // leading '@' as a file or stdin reference.
        add_option(&mut cfg, "data-raw", body);
    }
    cfg
}

#[cfg(windows)]
fn system_curl() -> Result<PathBuf, NetworkError> {
    use std::{ffi::OsString, os::windows::ffi::OsStringExt};
    #[link(name = "kernel32")]
    extern "system" {
        fn GetSystemDirectoryW(buffer: *mut u16, size: u32) -> u32;
    }
    let mut buffer = vec![0u16; 32_768];
    // SAFETY: this is a live writable UTF-16 buffer of the supplied size.
    let n = unsafe { GetSystemDirectoryW(buffer.as_mut_ptr(), buffer.len() as u32) } as usize;
    if n == 0 || n >= buffer.len() {
        return Err(NetworkError::TlsUnavailable(
            "OS curl location unavailable".into(),
        ));
    }
    let path = PathBuf::from(OsString::from_wide(&buffer[..n])).join("curl.exe");
    if !path.is_absolute() || !path.is_file() {
        return Err(NetworkError::TlsUnavailable(
            "OS curl is not installed".into(),
        ));
    }
    Ok(path)
}

#[cfg(not(windows))]
fn system_curl() -> Result<PathBuf, NetworkError> {
    ["/usr/bin/curl", "/bin/curl"]
        .into_iter()
        .map(PathBuf::from)
        .find(|path| path.is_file())
        .ok_or_else(|| NetworkError::TlsUnavailable("OS curl is not installed".into()))
}

fn curl_command(program: &std::path::Path) -> Command {
    let mut command = Command::new(program);
    // --disable must be the first arg: skip all host or current-dir curlrc configuration.
    command.args(["--disable", "--config", "-"]).env_clear();
    if let Some(dir) = program.parent() {
        command.current_dir(dir);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
        if let Some(root) = program.parent().and_then(|dir| dir.parent()) {
            command.env("SystemRoot", root);
        }
    }
    command
}

#[cfg(not(target_os = "android"))]
fn run_curl(hop: Hop) -> Result<Vec<u8>, NetworkError> {
    let config = curl_config(
        &hop.url,
        hop.port,
        hop.name.as_deref(),
        hop.address,
        &hop.method,
        &hop.headers,
        &hop.body,
        hop.time,
    );
    let mut command = curl_command(&system_curl()?);
    run_pipes(
        &mut command,
        config,
        hop.time,
        MAX_RESPONSE_BODY + MAX_RESPONSE_HEADERS_BYTES,
    )
}

// RAII also covers setup errors immediately after spawn.
struct ReapChild(Child);

impl Drop for ReapChild {
    fn drop(&mut self) {
        if !matches!(self.0.try_wait(), Ok(Some(_))) {
            let _ = self.0.kill();
        }
        let _ = self.0.wait();
    }
}

fn run_pipes(
    command: &mut Command,
    config: String,
    timeout: Duration,
    cap: usize,
) -> Result<Vec<u8>, NetworkError> {
    let deadline = Instant::now() + timeout;
    let mut child = ReapChild(
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| NetworkError::TlsUnavailable("OS curl could not be started".into()))?,
    );
    let mut input = child
        .0
        .stdin
        .take()
        .ok_or_else(|| io("missing HTTPS input pipe"))?;
    let output = child
        .0
        .stdout
        .take()
        .ok_or_else(|| io("missing HTTPS output pipe"))?;
    let (written_tx, written_rx) = mpsc::sync_channel(1);
    let (read_tx, read_rx) = mpsc::sync_channel(1);
    let writer = thread::Builder::new()
        .name("wineglass-curl-input".into())
        .spawn(move || {
            let result = input.write_all(config.as_bytes());
            drop(input);
            let _ = written_tx.send(result.map_err(|_| io("HTTPS request pipe failed")));
        })
        .map_err(|_| io("could not start HTTPS input worker"))?;
    let reader = match thread::Builder::new()
        .name("wineglass-curl-output".into())
        .spawn(move || {
            let _ = read_tx.send(read_bounded(output, cap));
        }) {
        Ok(reader) => reader,
        Err(_) => {
            drop(child);
            let _ = writer.join();
            return Err(io("could not start HTTPS output worker"));
        }
    };
    let result = (|| {
        let mut bytes = None;
        let mut written = false;
        let mut exited = false;
        loop {
            if !written {
                match written_rx.try_recv() {
                    Ok(result) => {
                        result?;
                        written = true;
                    }
                    Err(TryRecvError::Disconnected) => return Err(io("HTTPS input worker lost")),
                    Err(TryRecvError::Empty) => {}
                }
            }
            if bytes.is_none() {
                match read_rx.try_recv() {
                    Ok(result) => bytes = Some(result?),
                    Err(TryRecvError::Disconnected) => return Err(io("HTTPS output worker lost")),
                    Err(TryRecvError::Empty) => {}
                }
            }
            if !exited {
                if let Some(status) = child
                    .0
                    .try_wait()
                    .map_err(|_| io("HTTPS process wait failed"))?
                {
                    if !status.success() {
                        return Err(match status.code() {
                            Some(28) => io("HTTPS transfer deadline exceeded"),
                            Some(63) => io("HTTPS response exceeded byte limit"),
                            _ => io("HTTPS transfer or certificate verification failed"),
                        });
                    }
                    exited = true;
                }
            }
            if exited && written {
                if let Some(out) = bytes.take() {
                    return Ok(out);
                }
            }
            thread::sleep(remaining(deadline)?.min(Duration::from_millis(5)));
        }
    })();
    // Kill and reap before joining: both pipes might block while curl is alive.
    drop(child);
    let _ = writer.join();
    let _ = reader.join();
    result
}

fn read_bounded(reader: impl Read, cap: usize) -> Result<Vec<u8>, NetworkError> {
    let mut bytes = Vec::new();
    reader
        .take(cap as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| io("HTTPS response pipe failed"))?;
    if bytes.len() > cap {
        return Err(io("HTTPS response exceeded byte limit"));
    }
    Ok(bytes)
}

fn parse_response(input: &[u8]) -> Result<HttpResponse, NetworkError> {
    let mut offset = 0;
    for _ in 0..8 {
        let cap = input.len().min(MAX_RESPONSE_HEADERS_BYTES);
        let end = offset
            + input[offset..cap]
                .windows(4)
                .position(|w| w == b"\r\n\r\n")
                .ok_or_else(|| io("invalid or oversized HTTPS response header"))?;
        let head = String::from_utf8_lossy(&input[offset..end]);
        offset = end + 4;
        let mut lines = head.split("\r\n");
        let mut status = lines.next().unwrap_or("").split_ascii_whitespace();
        if !matches!(status.next(), Some("HTTP/1.1" | "HTTP/1.0")) {
            return Err(io("invalid HTTPS response status line"));
        }
        let code = status
            .next()
            .and_then(|s| s.parse::<u16>().ok())
            .filter(|s| (100..=599).contains(s))
            .ok_or_else(|| io("invalid HTTPS response status line"))?;
        if code == 101 {
            return Err(denied("HTTPS protocol upgrades are disabled"));
        }
        if code < 200 {
            continue;
        }
        if matches!(code, 301 | 302 | 303 | 305 | 307 | 308) {
            return Err(denied("HTTPS redirects are disabled"));
        }
        let mut headers = HashMap::new();
        for line in lines {
            let (name, value) = line
                .split_once(':')
                .filter(|(k, _)| !k.is_empty() && k.bytes().all(header_token))
                .ok_or_else(|| io("invalid HTTPS response header"))?;
            // Curl already unchunked the bytes before writing the body.
            if !name.eq_ignore_ascii_case("transfer-encoding") {
                headers.insert(name.to_ascii_lowercase(), value.trim().into());
            }
        }
        let body = &input[offset..];
        if body.len() > MAX_RESPONSE_BODY {
            return Err(io("HTTPS response exceeded byte limit"));
        }
        let mut response = HttpResponse {
            status_code: code,
            headers,
            body: body.to_vec(),
        };
        super::gzip_decode::decode_response(&mut response.headers, &mut response.body).map_err(
            |error| NetworkError::Io(format!("invalid encoded HTTPS response: {error}")),
        )?;
        return Ok(response);
    }
    Err(io("too many informational HTTPS responses"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::Cell, io::Cursor};

    const PUBLIC: &str = "93.184.216.34:443";

    #[test]
    fn raw_request_serialization_pins_authority_and_closes_connection() {
        let mut r = req("https://guest-example.com/search?q=fixture");
        let headers = [
            ("Authorization".to_owned(), "Bearer fixture".to_owned()),
            ("Accept".to_owned(), "application/json".to_owned()),
        ];
        r.headers = &headers;
        r.body = b"fixture=only";
        let hop = Hop {
            url: Url::parse(r.url).unwrap(),
            port: 8443,
            name: Some("guest-example.com".to_owned()),
            address: "93.184.216.34".parse().unwrap(),
            method: "POST".to_owned(),
            headers: headers.to_vec(),
            body: String::from_utf8(r.body.to_vec()).unwrap(),
            time: Duration::from_secs(2),
        };
        let text = String::from_utf8(serialize_request(&hop)).unwrap();
        assert!(text.starts_with("POST /search?q=fixture HTTP/1.1\r\n"));
        assert!(text.contains("Host: guest-example.com:8443\r\n"));
        assert!(text.contains("Connection: close\r\n"));
        assert!(text.contains("Content-Length: 12\r\n"));
        assert!(text.contains("Authorization: Bearer fixture\r\n"));
        // A caller-supplied Accept is not duplicated by the default header.
        assert_eq!(text.matches("Accept:").count(), 1);
        assert!(text.ends_with("\r\n\r\nfixture=only"));
    }

    #[test]
    fn raw_request_serialization_brackets_ipv6_and_omits_default_port() {
        let hop = Hop {
            url: Url::parse("https://[2001:db8::1]/a").unwrap(),
            port: 443,
            name: None,
            address: "2001:db8::1".parse().unwrap(),
            method: "GET".to_owned(),
            headers: Vec::new(),
            body: String::new(),
            time: Duration::from_secs(2),
        };
        let text = String::from_utf8(serialize_request(&hop)).unwrap();
        assert!(text.contains("Host: [2001:db8::1]\r\n"));
        assert!(!text.contains(":443\r\n"));
        assert!(!text.contains("Content-Length"));
        assert!(!text.to_ascii_lowercase().contains("user-agent"));
    }
    #[test]
    fn host_allowlist_receives_canonical_name_and_port_before_dns() {
        let called = Cell::new(0);
        let result = execute_with_route(
            req("HTTPS://Guest-Example.com.:8443/a"),
            |host, port| {
                assert_eq!((host, port), ("guest-example.com", 8443));
                called.set(called.get() + 1);
                false
            },
            |_, _, _| panic!("unapproved host reached DNS"),
            |_| panic!("unapproved host reached OS route"),
            |_| panic!("unapproved host reached transport"),
        );
        assert_eq!(called.get(), 1);
        assert!(matches!(result, Err(NetworkError::BlockedByPolicy(_))));
    }

    fn execute_using<R, T>(
        req: Request<'_>,
        resolve: R,
        transport: T,
    ) -> Result<HttpResponse, NetworkError>
    where
        R: FnOnce(&str, u16, Duration) -> Result<Vec<SocketAddr>, NetworkError>,
        T: FnOnce(Hop) -> Result<Vec<u8>, NetworkError>,
    {
        execute_with_route(req, |_, _| true, resolve, |_| true, transport)
    }

    #[test]
    fn public_address_still_requires_authorization_of_its_exact_local_route() {
        let called = Cell::new(0);
        let result = execute_with_route(
            req("https://guest-example.com/"),
            |_, _| true,
            |_, _, _| {
                Ok(vec![
                    PUBLIC.parse().unwrap(),
                    "1.1.1.1:443".parse().unwrap(),
                ])
            },
            |address| {
                assert_eq!(address, PUBLIC.parse().unwrap());
                called.set(called.get() + 1);
                false
            },
            |_| panic!("unapproved host routing reached curl"),
        );
        assert_eq!(called.get(), 1);
        assert!(matches!(result, Err(NetworkError::BlockedByPolicy(_))));
    }

    fn req(url: &str) -> Request<'_> {
        Request {
            url,
            method: "POST",
            headers: &[],
            body: b"",
            timeout: Duration::from_secs(2),
            policy: NetworkPolicy::default(),
        }
    }

    #[test]
    fn resolves_once_pins_public_destination_and_keeps_real_tls_hostname() {
        let calls = Cell::new(0);
        let mut r = req("https://Guest-Example.com/search?q=guest-secret");
        let headers = [("Authorization".into(), "Bearer secret-bearer".into())];
        r.headers = &headers;
        r.body = b"@not-a-host-file\n\xC3\xA9";
        let resp = execute_using(
            r,
            |host, port, _| {
                assert_eq!((host, port), ("guest-example.com", 443));
                calls.set(calls.get() + 1);
                Ok(vec![
                    PUBLIC.parse().unwrap(),
                    "1.1.1.1:443".parse().unwrap(),
                ])
            },
            |hop| {
                // The transport sees the canonical URL host for TLS, the
                // checked numeric address for dialing, and the guest's exact
                // request values, which is what both transports require.
                assert_eq!(hop.name.as_deref(), Some("guest-example.com"));
                assert_eq!(hop.port, 443);
                assert_eq!(hop.address, "93.184.216.34".parse::<IpAddr>().unwrap());
                assert_eq!(
                    hop.url.as_str(),
                    "https://guest-example.com/search?q=guest-secret"
                );
                assert_eq!(
                    hop.headers,
                    [(
                        "Authorization".to_owned(),
                        "Bearer secret-bearer".to_owned()
                    )]
                );
                assert_eq!(hop.body, "@not-a-host-file\né");
                // The OS curl configuration built from those same values stays
                // proxy-free, redirect-free and never insecure.
                let config = curl_config(
                    &hop.url,
                    hop.port,
                    hop.name.as_deref(),
                    hop.address,
                    &hop.method,
                    &hop.headers,
                    &hop.body,
                    hop.time,
                );
                assert!(config.contains("resolve = \"guest-example.com:443:93.184.216.34\""));
                assert!(!config.contains("1.1.1.1"));
                assert!(config.contains("data-raw = \"@not-a-host-file\\né\""));
                for line in [
                    "noproxy = \"*\"",
                    "proxy = \"\"",
                    "proto = \"=https\"",
                    "max-redirs = \"0\"",
                ] {
                    assert!(config.lines().any(|entry| entry == line), "missing {line}");
                }
                assert!(!config
                    .lines()
                    .any(|line| matches!(line, "insecure" | "location")));
                Ok(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nokay".to_vec())
            },
        )
        .unwrap();
        assert_eq!(calls.get(), 1);
        assert_eq!((resp.status_code, resp.body), (200, b"okay".to_vec()));
    }

    #[test]
    fn rejects_disallowed_authority_and_mixed_restricted_resolution() {
        for url in [
            "https://guest-example.com@127.0.0.1/",
            "https://guest-example.com\\wrong/",
            "https://guest-example.com/a#secret",
            "https://guest-example.com:0/",
            "https://127.0.0.1/",
            "https://2130706433/",
            "https://[::ffff:7f00:1]/",
            "https://[64:ff9b::a00:1]/",
            "https://[2002:7f00:1::]/",
            "https://localhost./",
        ] {
            assert!(execute_using(
                req(url),
                |_, _, _| panic!("must not resolve {url}"),
                |_| panic!("must not connect {url}")
            )
            .is_err());
        }
        let result = execute_using(
            req("https://guest-example.com/"),
            |_, _, _| {
                Ok(vec![
                    PUBLIC.parse().unwrap(),
                    "100.64.10.2:443".parse().unwrap(),
                ])
            },
            |_| panic!("mixed prohibited answer reached transport"),
        );
        assert!(matches!(result, Err(NetworkError::BlockedByPolicy(_))));
    }

    #[test]
    fn prevents_header_side_channels_and_never_follows_a_redirect() {
        for header in [
            "Host",
            "Transfer-Encoding",
            "Content-Length",
            "Proxy-Authorization",
            "Header\r\nx",
        ] {
            let values = [(header.into(), "test".into())];
            let mut r = req("https://guest-example.com/");
            r.headers = &values;
            let result = execute_using(
                r,
                |_, _, _| panic!("invalid header reached DNS"),
                |_| panic!("invalid header reached transport"),
            );
            assert!(result.is_err());
        }
        let calls = Cell::new(0);
        let result = execute_using(
            req("https://guest-example.com/"),
            |_, _, _| Ok(vec![PUBLIC.parse().unwrap()]),
            |_| {
                calls.set(calls.get() + 1);
                Ok(
                    b"HTTP/1.1 302 Found\r\nLocation: https://127.0.0.1/sensitive-value\r\n\r\n"
                        .to_vec(),
                )
            },
        );
        assert_eq!(calls.get(), 1);
        assert!(matches!(result, Err(NetworkError::BlockedByPolicy(_))));
        assert!(!result.unwrap_err().to_string().contains("sensitive-value"));
    }

    #[test]
    fn treats_http_like_body_as_data_and_bounds_payload_stream() {
        let raw = b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\n\r\nHTTP/1.1 in the body";
        assert_eq!(parse_response(raw).unwrap().body, b"HTTP/1.1 in the body");
        assert_eq!(read_bounded(Cursor::new(b"abc"), 3).unwrap(), b"abc");
        assert!(read_bounded(Cursor::new(b"abcd"), 3).is_err());
    }

    #[test]
    fn curl_configuration_never_places_request_metadata_in_argv() {
        let options: Vec<_> = curl_command(std::path::Path::new("not-started"))
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(options, ["--disable", "--config", "-"]);
        let headers = [("Cookie".to_owned(), "fixture=only".to_owned())];
        let mut r = req("https://guest-example.com/?fixture=only");
        r.headers = &headers;
        r.body = b"fixture=only";
        assert!(execute_using(
            r,
            |_, _, _| Ok(vec![PUBLIC.parse().unwrap()]),
            |hop| {
                let config = curl_config(
                    &hop.url,
                    hop.port,
                    hop.name.as_deref(),
                    hop.address,
                    &hop.method,
                    &hop.headers,
                    &hop.body,
                    hop.time,
                );
                assert!(config
                    .lines()
                    .any(|line| line.starts_with("header = \"Cookie: ")));
                assert!(config.lines().any(|line| line.starts_with("data-raw = ")));
                Ok(b"HTTP/1.1 200 OK\r\n\r\n".to_vec())
            }
        )
        .is_ok());
    }

    #[test]
    fn child_pipe_fixture() {
        match std::env::var("WINEGLASS_TEST_PIPE_FIXTURE").as_deref() {
            Ok("stall") => thread::sleep(Duration::from_secs(8)),
            Ok("oversize") => {
                let mut out = std::io::stdout().lock();
                let _ = out.write_all(&[b'x'; 65_536]);
                let _ = out.flush();
                thread::sleep(Duration::from_secs(8));
            }
            _ => {}
        }
    }

    #[test]
    fn parent_stops_and_reaps_child_on_deadline_and_size_limit() {
        for (case, expected, limit) in [
            ("stall", "deadline", Duration::from_millis(350)),
            ("oversize", "byte limit", Duration::from_secs(3)),
        ] {
            let mut child = Command::new(std::env::current_exe().unwrap());
            child.args([
                "--exact",
                "net::https::tests::child_pipe_fixture",
                "--nocapture",
            ]);
            child.env("WINEGLASS_TEST_PIPE_FIXTURE", case);
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                child.creation_flags(0x0800_0000);
            }
            let start = Instant::now();
            let error = run_pipes(&mut child, String::new(), limit, 4096).unwrap_err();
            assert!(error.to_string().contains(expected), "wrong error: {error}");
            // The child deliberately outlives either limit unless terminated.
            assert!(start.elapsed() < Duration::from_secs(5));
        }
    }
}
