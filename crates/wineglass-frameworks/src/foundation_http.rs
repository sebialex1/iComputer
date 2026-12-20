//! Synchronous Foundation HTTP dispatch. State is snapshotted under its
//! mutex; host networking happens only after releasing that mutex.
use super::FrameworkState;
use std::collections::HashMap;
use std::fmt;
use std::io::Read;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use wineglass_host::{net, HttpRequest, HttpResponse, NetworkError, NetworkPolicy};
use wineglass_runtime::stubs::{StubArgs, StubOutcome};
use wineglass_runtime::GuestMemory;

type HostPolicy = dyn Fn(&str, u16) -> bool + Send + Sync;
type Executor = dyn Fn(&HttpRequest, Route) -> Result<HttpResponse, NetworkError> + Send + Sync;

// The sink receives only source-defined phase labels and numeric statuses.
// Never pass a request/response, destination, policy error text or guest address.
const TRACE_LIMIT: usize = 160;

struct Trace {
    remaining: AtomicUsize,
    emit: Box<dyn Fn(&'static str, i64) + Send + Sync>,
}

impl Trace {
    fn from_env() -> Option<Arc<Self>> {
        if std::env::var("WINEGLASS_GUEST_NETWORK_TRACE").as_deref() != Ok("1") {
            return None;
        }
        let trace = Arc::new(Self {
            remaining: AtomicUsize::new(TRACE_LIMIT),
            emit: Box::new(|phase, status| {
                eprintln!("[wineglass:foundation-net] phase={phase} status={status}");
            }),
        });
        Self::record(Some(&trace), "trace.ready", 0);
        Some(trace)
    }

    fn record(trace: Option<&Arc<Self>>, phase: &'static str, status: i64) {
        let Some(trace) = trace else { return };
        // Saturating count: no allocation or output after the per-session cap.
        let mut remaining = trace.remaining.load(Ordering::Relaxed);
        while remaining != 0 {
            match trace.remaining.compare_exchange_weak(
                remaining,
                remaining - 1,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    (trace.emit)(phase, status);
                    if remaining == 1 {
                        (trace.emit)("trace.limit", 0);
                    }
                    break;
                }
                Err(next) => remaining = next,
            }
        }
    }
}

/// Always-on diagnostics for the guest HTTP path: exactly one line per request
/// showing the canonical host, method, and how the request ended. Only
/// source-defined labels, statuses and sizes are printed - never a path,
/// query, header, body byte or guest address. Capped so a looping guest cannot
/// flood the device log.
const GUEST_HTTPS_LOG_LIMIT: usize = 256;
static GUEST_HTTPS_LOGS: AtomicUsize = AtomicUsize::new(0);

fn guest_https(url: &str, method: &str, outcome: String) {
    if GUEST_HTTPS_LOGS.fetch_add(1, Ordering::Relaxed) >= GUEST_HTTPS_LOG_LIMIT {
        return;
    }
    eprintln!(
        "[wineglass:guest-https] transport=foundation host={} method={} {outcome}",
        host_of(url),
        method
    );
}

/// The authority as it appears in the request URL, without userinfo: the log
/// must never echo credentials even for a URL the policy is about to reject.
fn host_of(url: &str) -> &str {
    let Some((_, tail)) = url.split_once("://") else {
        return url;
    };
    let authority = tail.split(['/', '?', '#']).next().unwrap_or("");
    match authority.rsplit_once('@') {
        Some((_, host)) => host,
        None => authority,
    }
}

fn network_class(error: &NetworkError) -> &'static str {
    match error {
        NetworkError::BlockedByPolicy(_) => "BlockedByPolicy",
        NetworkError::InvalidUrl(_) => "InvalidUrl",
        NetworkError::TlsUnavailable(_) => "TlsUnavailable",
        NetworkError::Io(_) => "Io",
        NetworkError::TooManyRedirects => "TooManyRedirects",
    }
}

fn bounded(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).take(120).collect()
}

#[derive(Clone)]
enum Route {
    Legacy(NetworkPolicy),
    Public(Arc<HostPolicy>),
}

#[derive(Clone)]
pub(super) struct Http {
    strict: Option<Arc<HostPolicy>>,
    trace: Option<Arc<Trace>>,
    execute: Arc<Executor>,
    req_meta: HashMap<u64, ReqMeta>,
    resp_meta: HashMap<u64, RespMeta>,
    err_meta: HashMap<u64, String>,
}

#[derive(Clone, Copy, Debug)]
struct ReqMeta {
    cache_policy: i64,
    timeout: f64,
}

impl Default for ReqMeta {
    fn default() -> Self {
        Self {
            cache_policy: 0,
            timeout: DEFAULT_TIMEOUT,
        }
    }
}

#[derive(Clone, Debug)]
struct RespMeta {
    url: String,
    expected_length: i64,
}

impl Default for Http {
    fn default() -> Self {
        Self {
            strict: None,
            trace: Trace::from_env(),
            execute: Arc::new(|req, route| match route {
                Route::Legacy(policy) => net::session::execute(req, policy),
                Route::Public(policy) => {
                    net::execute_public_https_with_host_policy(req, |host, port| policy(host, port))
                }
            }),
            req_meta: HashMap::new(),
            resp_meta: HashMap::new(),
            err_meta: HashMap::new(),
        }
    }
}

impl Http {
    pub(super) fn note(&self, phase: &'static str, status: i64) {
        Trace::record(self.trace.as_ref(), phase, status);
    }
}

impl fmt::Debug for Http {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FoundationHttp")
            .field("strict_public_https", &self.strict.is_some())
            .finish_non_exhaustive()
    }
}

impl FrameworkState {
    /// Enable public HTTPS for the supported Foundation operations. The
    /// launcher supplies approval for exact canonical hosts and ports before
    /// any DNS lookup. The launch's offline setting always takes priority.
    pub fn set_public_https_policy(
        &mut self,
        authorize: impl Fn(&str, u16) -> bool + Send + Sync + 'static,
    ) {
        self.foundation_http.strict = Some(Arc::new(authorize));
    }
}

struct Plan {
    raw: HttpRequest,
    offline: bool,
    route: Route,
    transport: Arc<Executor>,
    trace: Option<Arc<Trace>>,
}

impl Plan {
    fn capture(g: &FrameworkState, raw: HttpRequest) -> Self {
        let config = &g.foundation_http;
        Self {
            raw,
            offline: g.offline,
            route: config
                .strict
                .clone()
                .map(Route::Public)
                .unwrap_or(Route::Legacy(g.network_policy)),
            transport: config.execute.clone(),
            trace: config.trace.clone(),
        }
    }

    /// Runs the request, following up to MAX_REDIRECTS redirects and decoding
    /// gzip/deflate bodies. Returns the final URL alongside the outcome.
    fn perform(self) -> (Result<HttpResponse, FoundationError>, String) {
        let mut current = self.raw.clone();
        let mut hops = 0usize;
        loop {
            let result = self.attempt(&current).and_then(decode_content_encoding);
            let Ok(response) = &result else {
                return (result, current.url);
            };
            let location = match response.status_code {
                301 | 302 | 303 | 307 | 308 => header_ci(&response.headers, "location"),
                _ => None,
            };
            let Some(location) = location else {
                return (result, current.url);
            };
            if hops >= MAX_REDIRECTS {
                let error = FoundationError::new(-1007, "too many HTTP redirects");
                eprintln!("[wineglass:foundation-http] redirect.limit hops={hops}");
                return (Err(error), current.url);
            }
            hops += 1;
            let Some(next) = resolve_location(&current.url, location) else {
                return (result, current.url);
            };
            let status = response.status_code;
            let post_to_get = status == 303
                || (matches!(status, 301 | 302)
                    && !matches!(current.method.as_str(), "GET" | "HEAD"));
            if post_to_get {
                if current.method != "HEAD" {
                    current.method = "GET".into();
                }
                current.body.clear();
                current.headers.retain(|(k, _)| {
                    let k = k.to_ascii_lowercase();
                    !k.starts_with("content-")
                });
            }
            current.url = next;
        }
    }

    fn attempt(&self, raw: &HttpRequest) -> Result<HttpResponse, FoundationError> {
        let strict = matches!(self.route, Route::Public(_));
        if self.offline {
            let error = if strict {
                FoundationError::new(-1009, "guest network is disabled")
            } else {
                FoundationError::legacy(NetworkError::BlockedByPolicy(
                    "guest network is disabled".into(),
                ))
            };
            Trace::record(self.trace.as_ref(), "transport.offline", error.0);
            guest_https(
                &raw.url,
                &raw.method,
                format!(
                    "error=Offline nserror={} detail=\"guest network is disabled\"",
                    error.0
                ),
            );
            return Err(error);
        }
        // Never allow strict launches through the legacy plaintext redirect
        // path, even if a different transport is injected for diagnostics.
        if strict
            && !self
                .raw
                .url
                .split_once("://")
                .is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case("https"))
        {
            let error = FoundationError::new(-1002, "public web transport requires HTTPS");
            Trace::record(self.trace.as_ref(), "transport.scheme", error.0);
            guest_https(
                &raw.url,
                &raw.method,
                "error=Scheme detail=\"public web transport requires HTTPS\"".to_owned(),
            );
            return Err(error);
        }
        Trace::record(
            self.trace.as_ref(),
            if strict {
                "transport.strict"
            } else {
                "transport.legacy"
            },
            0,
        );
        let result = (self.transport)(raw, self.route.clone());
        match &result {
            Ok(response) => guest_https(
                &raw.url,
                &raw.method,
                format!(
                    "status={} body={}",
                    response.status_code,
                    response.body.len()
                ),
            ),
            Err(error) => guest_https(
                &raw.url,
                &raw.method,
                format!(
                    "error={} detail=\"{}\"",
                    network_class(error),
                    bounded(&error.to_string())
                ),
            ),
        }
        let result = result.map_err(|error| {
            if strict {
                FoundationError::sanitized(error)
            } else {
                FoundationError::legacy(error)
            }
        });
        match &result {
            Ok(response) => Trace::record(
                self.trace.as_ref(),
                if response.body.is_empty() {
                    "transport.http-empty"
                } else {
                    "transport.http"
                },
                i64::from(response.status_code),
            ),
            Err(error) => Trace::record(self.trace.as_ref(), "transport.error", error.0),
        }
        result
    }
}

struct FoundationError(i64, String);

impl FoundationError {
    fn new(code: i64, description: &'static str) -> Self {
        Self(code, description.into())
    }

    fn legacy(error: NetworkError) -> Self {
        Self(classify(&error), error.to_string())
    }

    fn sanitized(error: NetworkError) -> Self {
        // Do not put an underlying URL, header, address, or body in logs or in
        // emitted strict-transport descriptions.
        let code = classify(&error);
        let text = match code {
            -1001 => "the request timed out",
            -1002 => "unsupported HTTPS request",
            -1003 => "a server with the specified hostname could not be found",
            -1007 => "HTTPS redirects are disabled",
            -1009 => "HTTPS blocked by launch policy",
            -1200 => "a TLS error caused the secure connection to fail",
            _ => "HTTPS transfer failed",
        };
        Self::new(code, text)
    }
}

/// Maps a transport failure to a distinct NSURLError code.
fn classify(error: &NetworkError) -> i64 {
    match error {
        NetworkError::InvalidUrl(_) => -1002,
        NetworkError::BlockedByPolicy(_) => -1009,
        NetworkError::TooManyRedirects => -1007,
        NetworkError::TlsUnavailable(_) => -1200,
        NetworkError::Io(message) => {
            let m = message.to_ascii_lowercase();
            if [
                "deadline exceeded",
                "timed out",
                "timeout",
                "temporarily unavailable",
            ]
            .iter()
            .any(|k| m.contains(k))
            {
                -1001
            } else if [
                "resolution failed",
                "could not resolve",
                "lookup",
                "name or service",
                "no bounded route",
                "no such host",
            ]
            .iter()
            .any(|k| m.contains(k))
            {
                -1003
            } else if [
                "network is unreachable",
                "no route",
                "not connected",
                "network is down",
            ]
            .iter()
            .any(|k| m.contains(k))
            {
                -1009
            } else if ["ssl", "tls handshake", "certificate"]
                .iter()
                .any(|k| m.contains(k))
                && !m.contains("transfer or certificate verification failed")
            {
                -1200
            } else {
                -1004
            }
        }
    }
}

const MAX_REDIRECTS: usize = 10;
const DEFAULT_TIMEOUT: f64 = 60.0;
const MAX_DECODED_BODY: u64 = 64 * 1024 * 1024;
const LOG_LIMIT: usize = 512;
static LOGS: AtomicUsize = AtomicUsize::new(0);

/// Always-on (not trace-gated) diagnostic for silently failing paths.
fn log(message: String) {
    if LOGS.fetch_add(1, Ordering::Relaxed) < LOG_LIMIT {
        eprintln!("[wineglass:foundation-http] {message}");
    }
}

fn header_ci<'a>(headers: &'a HashMap<String, String>, name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

fn resolve_location(base: &str, location: &str) -> Option<String> {
    let location = location.trim();
    if location.is_empty() {
        return None;
    }
    if location.contains("://") {
        return Some(location.to_owned());
    }
    let (scheme, rest) = base.split_once("://")?;
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if let Some(network_path) = location.strip_prefix("//") {
        return Some(format!("{scheme}://{network_path}"));
    }
    if location.starts_with('/') {
        return Some(format!("{scheme}://{authority}{location}"));
    }
    let path_part = rest[authority_end..].split(['?', '#']).next().unwrap_or("");
    let dir = match path_part.rfind('/') {
        Some(i) => &path_part[..=i],
        None => "/",
    };
    Some(format!("{scheme}://{authority}{dir}{location}"))
}

/// Decodes gzip/deflate Content-Encoding and fixes up the related headers.
fn decode_content_encoding(mut response: HttpResponse) -> Result<HttpResponse, FoundationError> {
    let Some(key) = response
        .headers
        .keys()
        .find(|k| k.eq_ignore_ascii_case("content-encoding"))
        .cloned()
    else {
        return Ok(response);
    };
    let encoding = response.headers[&key].trim().to_ascii_lowercase();
    let decoded = match encoding.as_str() {
        "gzip" | "x-gzip" => read_all(flate2::read::GzDecoder::new(&response.body[..])),
        "deflate" => read_all(flate2::read::ZlibDecoder::new(&response.body[..]))
            .or_else(|_| read_all(flate2::read::DeflateDecoder::new(&response.body[..]))),
        _ => return Ok(response),
    };
    match decoded {
        Ok(bytes) => {
            response.body = bytes;
            response.headers.remove(&key);
            if let Some(len_key) = response
                .headers
                .keys()
                .find(|k| k.eq_ignore_ascii_case("content-length"))
                .cloned()
            {
                response
                    .headers
                    .insert(len_key, response.body.len().to_string());
            }
            Ok(response)
        }
        Err(_) => {
            log(format!("decode.failed encoding={encoding}"));
            Err(FoundationError::new(-1015, "cannot decode raw data"))
        }
    }
}

fn read_all(reader: impl Read) -> std::io::Result<Vec<u8>> {
    let mut out = Vec::new();
    reader.take(MAX_DECODED_BODY).read_to_end(&mut out)?;
    Ok(out)
}

pub(super) fn create_with_options(
    g: &mut FrameworkState,
    class: &str,
    args: &StubArgs,
) -> StubOutcome {
    // Darwin places the timeout double in d0, independently of the object
    // and NSInteger arguments in x2/x3. This provider has no HTTP cache, so
    // every cache policy is served by loading from the network.
    let timeout = f64::from_bits(args.fp[0]);
    let policy = args.args[3] as i64;
    if !is_request_class(class) || !(0..=6).contains(&policy) || timeout.is_nan() {
        g.foundation_http.note("request.options-rejected", 0);
        log(format!(
            "request.options-rejected class={class} cachePolicy={policy} timeout={timeout}"
        ));
        return StubOutcome::Return(0);
    }
    let Some(url) = g.urls.get(&args.args[2]).cloned() else {
        g.foundation_http.note("request.missing-url", 0);
        log(format!("request.missing-url class={class}"));
        return StubOutcome::Return(0);
    };
    g.foundation_http.note("request.options", 0);
    let id = g.objc.alloc_object(class);
    init_request(g, id, url, policy, timeout);
    StubOutcome::Return(id)
}

fn clamp_timeout(timeout: f64) -> f64 {
    if !timeout.is_finite() || timeout <= 0.0 {
        DEFAULT_TIMEOUT
    } else {
        timeout.min(3600.0)
    }
}

fn init_request(g: &mut FrameworkState, id: u64, url: String, policy: i64, timeout: f64) {
    let timeout = clamp_timeout(timeout);
    let mut request = HttpRequest::get(url);
    request.timeout_secs = (timeout.ceil() as u64).max(1);
    g.requests.insert(id, request);
    g.foundation_http.req_meta.insert(
        id,
        ReqMeta {
            cache_policy: policy,
            timeout,
        },
    );
}

fn is_request_class(class: &str) -> bool {
    matches!(class, "NSURLRequest" | "NSMutableURLRequest")
}

fn is_family(class: &str) -> bool {
    matches!(
        class,
        "NSURLRequest"
            | "NSMutableURLRequest"
            | "NSURLConnection"
            | "NSHTTPURLResponse"
            | "NSURLResponse"
    )
}

/// Selectors every NSObject answers; never reported as unhandled.
fn is_generic(sel: &str) -> bool {
    matches!(
        sel,
        "retain"
            | "release"
            | "autorelease"
            | "class"
            | "superclass"
            | "self"
            | "init"
            | "isKindOfClass:"
            | "isMemberOfClass:"
            | "respondsToSelector:"
            | "conformsToProtocol:"
            | "description"
            | "debugDescription"
            | "hash"
            | "isEqual:"
            | "dealloc"
            | "alloc"
            | "new"
            | "retainCount"
            | "isProxy"
            | "performSelector:"
            | "zone"
    )
}

fn unhandled(class: &str, sel: &str) {
    log(format!("unhandled-selector class={class} selector={sel}"));
}

/// Class-method selectors for the NSURLRequest/NSURLConnection family.
pub(super) fn class_message(
    g: &mut FrameworkState,
    class: &str,
    sel: &str,
    args: &StubArgs,
) -> Option<StubOutcome> {
    if !is_family(class) {
        return None;
    }
    match sel {
        "requestWithURL:" if is_request_class(class) => {
            g.foundation_http.note("request.basic", 0);
            let Some(url) = g.urls.get(&args.args[2]).cloned() else {
                g.foundation_http.note("request.missing-url", 0);
                log(format!("request.missing-url class={class}"));
                return Some(StubOutcome::Return(0));
            };
            let id = g.objc.alloc_object(class);
            init_request(g, id, url, 0, DEFAULT_TIMEOUT);
            Some(StubOutcome::Return(id))
        }
        "requestWithURL:cachePolicy:timeoutInterval:" => Some(create_with_options(g, class, args)),
        // Handled by the caller (needs the shared state lock).
        "sendSynchronousRequest:returningResponse:error:" if class == "NSURLConnection" => None,
        _ if is_generic(sel) => None,
        _ => {
            unhandled(class, sel);
            None
        }
    }
}

fn new_string(g: &mut FrameworkState, text: String) -> u64 {
    g.ns_string(text)
}

fn make_dictionary(g: &mut FrameworkState, entries: Vec<(String, u64)>) -> u64 {
    let pairs = entries
        .into_iter()
        .map(|(k, v)| (g.ns_string(k), v))
        .collect();
    let id = g.objc.alloc_object("NSDictionary");
    g.dictionaries.insert(id, pairs);
    id
}

fn set_header(headers: &mut Vec<(String, String)>, name: String, value: Option<String>) {
    headers.retain(|(k, _)| !k.eq_ignore_ascii_case(&name));
    if let Some(value) = value {
        headers.push((name, value));
    }
}

fn optional_string(g: &FrameworkState, id: u64, mem: &GuestMemory) -> Option<String> {
    (id != 0).then(|| g.resolve_string_arg(id, mem))
}

/// Instance selectors for requests, HTTP responses and URL errors.
pub(super) fn instance_message(
    g: &mut FrameworkState,
    receiver: u64,
    sel: &str,
    args: &StubArgs,
    mem: &GuestMemory,
) -> Option<StubOutcome> {
    let class = g.objc.object_class(receiver)?.to_owned();
    if is_request_class(&class) {
        return request_message(g, receiver, &class, sel, args, mem);
    }
    if matches!(class.as_str(), "NSHTTPURLResponse" | "NSURLResponse") {
        return response_message(g, receiver, &class, sel, args, mem);
    }
    if class == "NSError" && g.foundation_http.err_meta.contains_key(&receiver) {
        return error_message(g, receiver, sel);
    }
    if class == "NSURLConnection" && !is_generic(sel) {
        unhandled(&class, sel);
    }
    None
}

fn request_message(
    g: &mut FrameworkState,
    receiver: u64,
    class: &str,
    sel: &str,
    args: &StubArgs,
    mem: &GuestMemory,
) -> Option<StubOutcome> {
    // Allocated-but-uninitialised requests get an empty record on demand.
    if !g.requests.contains_key(&receiver) {
        if !matches!(
            sel,
            "initWithURL:" | "initWithURL:cachePolicy:timeoutInterval:" | "init"
        ) {
            if is_generic(sel) {
                return None;
            }
            log(format!(
                "request.uninitialised class={class} selector={sel}"
            ));
        }
        init_request(g, receiver, String::new(), 0, DEFAULT_TIMEOUT);
        if sel == "init" {
            return Some(StubOutcome::Return(receiver));
        }
    }
    let meta = g
        .foundation_http
        .req_meta
        .get(&receiver)
        .copied()
        .unwrap_or_default();
    let a = &args.args;
    let ret = |v: u64| Some(StubOutcome::Return(v));
    match sel {
        "initWithURL:" | "initWithURL:cachePolicy:timeoutInterval:" => {
            let Some(url) = g.urls.get(&a[2]).cloned() else {
                log(format!("request.missing-url class={class}"));
                return ret(0);
            };
            if sel == "initWithURL:" {
                init_request(g, receiver, url, 0, DEFAULT_TIMEOUT);
            } else {
                let policy = a[3] as i64;
                let timeout = f64::from_bits(args.fp[0]);
                if !(0..=6).contains(&policy) || timeout.is_nan() {
                    log(format!(
                        "request.options-rejected class={class} cachePolicy={policy} timeout={timeout}"
                    ));
                    return ret(0);
                }
                init_request(g, receiver, url, policy, timeout);
            }
            ret(receiver)
        }
        "URL" | "mainDocumentURL" => {
            let url = g.requests[&receiver].url.clone();
            let id = g.objc.alloc_object("NSURL");
            g.urls.insert(id, url);
            ret(id)
        }
        "setURL:" => {
            match g.urls.get(&a[2]).cloned() {
                Some(url) => g.requests.get_mut(&receiver)?.url = url,
                None => log("request.missing-url selector=setURL:".into()),
            }
            ret(0)
        }
        "setMainDocumentURL:"
        | "setHTTPShouldHandleCookies:"
        | "setHTTPShouldUsePipelining:"
        | "setNetworkServiceType:"
        | "setAllowsCellularAccess:" => ret(0),
        "HTTPShouldHandleCookies" => ret(1),
        "HTTPShouldUsePipelining" | "networkServiceType" => ret(0),
        "allowsCellularAccess" => ret(1),
        "HTTPMethod" => {
            let method = g.requests[&receiver].method.clone();
            let id = new_string(g, method);
            ret(id)
        }
        "setHTTPMethod:" => {
            let method = g.resolve_string_arg(a[2], mem);
            g.requests.get_mut(&receiver)?.method = if method.is_empty() {
                "GET".into()
            } else {
                method.to_ascii_uppercase()
            };
            ret(0)
        }
        "HTTPBody" => {
            let body = g.requests[&receiver].body.clone();
            if body.is_empty() {
                return ret(0);
            }
            let id = g.objc.alloc_object("NSData");
            g.data_blobs.insert(id, body);
            ret(id)
        }
        "setHTTPBody:" => {
            let body = if a[2] == 0 {
                Vec::new()
            } else if let Some(bytes) = g.data_blobs.get(&a[2]) {
                bytes.clone()
            } else {
                log(format!(
                    "request.unknown-body class={class} object={:#x}",
                    a[2]
                ));
                Vec::new()
            };
            g.requests.get_mut(&receiver)?.body = body;
            ret(0)
        }
        "HTTPBodyStream" => ret(0),
        "setHTTPBodyStream:" => {
            if a[2] != 0 {
                log("request.body-stream-unsupported".into());
            }
            ret(0)
        }
        "setValue:forHTTPHeaderField:" | "addValue:forHTTPHeaderField:" => {
            let value = optional_string(g, a[2], mem);
            let name = g.resolve_string_arg(a[3], mem);
            if name.is_empty() {
                log(format!("request.empty-header-name selector={sel}"));
                return ret(0);
            }
            let headers = &mut g.requests.get_mut(&receiver)?.headers;
            if sel == "addValue:forHTTPHeaderField:" {
                if let (Some(add), Some(existing)) = (
                    &value,
                    headers
                        .iter_mut()
                        .find(|(k, _)| k.eq_ignore_ascii_case(&name)),
                ) {
                    existing.1 = format!("{}, {add}", existing.1);
                    return ret(0);
                }
            }
            set_header(headers, name, value);
            ret(0)
        }
        "valueForHTTPHeaderField:" => {
            let name = g.resolve_string_arg(a[2], mem);
            let value = g.requests[&receiver]
                .headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(&name))
                .map(|(_, v)| v.clone());
            let id = value.map_or(0, |v| new_string(g, v));
            ret(id)
        }
        "allHTTPHeaderFields" => {
            let headers = g.requests[&receiver].headers.clone();
            if headers.is_empty() {
                return ret(0);
            }
            let entries = headers
                .into_iter()
                .map(|(k, v)| (k, new_string(g, v)))
                .collect();
            let id = make_dictionary(g, entries);
            ret(id)
        }
        "setAllHTTPHeaderFields:" => {
            let pairs = g.dictionaries.get(&a[2]).cloned().unwrap_or_default();
            let headers = pairs
                .into_iter()
                .filter_map(|(k, v)| Some((g.strings.get(&k)?.clone(), g.strings.get(&v)?.clone())))
                .collect();
            g.requests.get_mut(&receiver)?.headers = headers;
            ret(0)
        }
        "timeoutInterval" => Some(StubOutcome::ReturnFloat(meta.timeout.to_bits())),
        "setTimeoutInterval:" => {
            let timeout = f64::from_bits(args.fp[0]);
            if timeout.is_nan() {
                log("request.options-rejected selector=setTimeoutInterval:".into());
                return ret(0);
            }
            let timeout = clamp_timeout(timeout);
            g.requests.get_mut(&receiver)?.timeout_secs = (timeout.ceil() as u64).max(1);
            g.foundation_http
                .req_meta
                .entry(receiver)
                .or_default()
                .timeout = timeout;
            ret(0)
        }
        "cachePolicy" => ret(meta.cache_policy as u64),
        "setCachePolicy:" => {
            let policy = a[2] as i64;
            if !(0..=6).contains(&policy) {
                log(format!(
                    "request.options-rejected selector=setCachePolicy: value={policy}"
                ));
                return ret(0);
            }
            g.foundation_http
                .req_meta
                .entry(receiver)
                .or_default()
                .cache_policy = policy;
            ret(0)
        }
        "copy" | "mutableCopy" | "copyWithZone:" | "mutableCopyWithZone:" => {
            let target = if sel.starts_with("mutable") {
                "NSMutableURLRequest"
            } else {
                "NSURLRequest"
            };
            let request = g.requests[&receiver].clone();
            let id = g.objc.alloc_object(target);
            g.requests.insert(id, request);
            g.foundation_http.req_meta.insert(id, meta);
            ret(id)
        }
        _ if is_generic(sel) => None,
        _ => {
            unhandled(class, sel);
            None
        }
    }
}

fn mime_and_charset(headers: &HashMap<String, String>) -> (Option<String>, Option<String>) {
    let Some(ct) = header_ci(headers, "content-type") else {
        return (None, None);
    };
    let mut parts = ct.split(';');
    let mime = parts.next().map(|m| m.trim().to_ascii_lowercase());
    let charset = parts.find_map(|p| {
        let (k, v) = p.split_once('=')?;
        k.trim()
            .eq_ignore_ascii_case("charset")
            .then(|| v.trim().trim_matches('"').to_ascii_lowercase())
    });
    (mime.filter(|m| !m.is_empty()), charset)
}

fn response_message(
    g: &mut FrameworkState,
    receiver: u64,
    class: &str,
    sel: &str,
    args: &StubArgs,
    mem: &GuestMemory,
) -> Option<StubOutcome> {
    let (status, headers) = g.responses.get(&receiver)?.clone();
    let meta = g.foundation_http.resp_meta.get(&receiver).cloned();
    let ret = |v: u64| Some(StubOutcome::Return(v));
    match sel {
        "statusCode" => ret(u64::from(status)),
        "allHeaderFields" => {
            let entries = headers
                .iter()
                .map(|(k, v)| (k.clone(), new_string(g, v.clone())))
                .collect();
            let id = make_dictionary(g, entries);
            ret(id)
        }
        "valueForHTTPHeaderField:" => {
            let name = g.resolve_string_arg(args.args[2], mem);
            let id = header_ci(&headers, &name).map_or(0, |v| new_string(g, v.to_owned()));
            ret(id)
        }
        "MIMEType" => {
            let id = mime_and_charset(&headers).0.map_or(0, |m| new_string(g, m));
            ret(id)
        }
        "textEncodingName" => {
            let id = mime_and_charset(&headers).1.map_or(0, |m| new_string(g, m));
            ret(id)
        }
        "expectedContentLength" => ret(meta.map_or(-1, |m| m.expected_length) as u64),
        "URL" => {
            let id = meta.map_or(0, |m| {
                let id = g.objc.alloc_object("NSURL");
                g.urls.insert(id, m.url);
                id
            });
            ret(id)
        }
        _ if is_generic(sel) => None,
        _ => {
            unhandled(class, sel);
            None
        }
    }
}

fn error_message(g: &mut FrameworkState, receiver: u64, sel: &str) -> Option<StubOutcome> {
    match sel {
        "domain" => {
            let id = new_string(g, "NSURLErrorDomain".into());
            Some(StubOutcome::Return(id))
        }
        "userInfo" => {
            let (_, description) = g.errors.get(&receiver)?.clone();
            let url = g.foundation_http.err_meta.get(&receiver)?.clone();
            let mut entries = vec![(
                "NSLocalizedDescription".to_owned(),
                new_string(g, description),
            )];
            if !url.is_empty() {
                let url_obj = g.objc.alloc_object("NSURL");
                g.urls.insert(url_obj, url.clone());
                entries.push(("NSErrorFailingURLKey".into(), url_obj));
                entries.push(("NSErrorFailingURLStringKey".into(), new_string(g, url)));
            }
            let id = make_dictionary(g, entries);
            Some(StubOutcome::Return(id))
        }
        _ => None,
    }
}

fn materialize(
    g: &mut FrameworkState,
    result: Result<HttpResponse, FoundationError>,
    url: String,
) -> (u64, u64, u64) {
    match result {
        Ok(response) => {
            let response_id = g.objc.alloc_object("NSHTTPURLResponse");
            let expected_length = header_ci(&response.headers, "content-length")
                .and_then(|v| v.trim().parse::<i64>().ok())
                .unwrap_or(response.body.len() as i64);
            g.foundation_http.resp_meta.insert(
                response_id,
                RespMeta {
                    url,
                    expected_length,
                },
            );
            g.responses
                .insert(response_id, (response.status_code, response.headers));
            let data_id = g.objc.alloc_object("NSData");
            g.data_blobs.insert(data_id, response.body);
            (response_id, data_id, 0)
        }
        Err(FoundationError(code, description)) => {
            let error_id = g.objc.alloc_object("NSError");
            g.errors.insert(error_id, (code, description));
            g.foundation_http.err_meta.insert(error_id, url);
            (0, 0, error_id)
        }
    }
}

/// Maintains Wineglass's existing synchronous NSURLSessionDataTask subset;
/// does not make any completion-handler or asynchronous delivery promise.
pub(super) fn resume(
    state: &Mutex<FrameworkState>,
    g: MutexGuard<'_, FrameworkState>,
    task: u64,
) -> StubOutcome {
    let Some((request, _, _, _, false)) = g.tasks.get(&task) else {
        return StubOutcome::Return(0);
    };
    g.foundation_http.note("task.enter", 0);
    let plan = Plan::capture(&g, request.clone());
    drop(g);
    let (result, url) = plan.perform();
    let mut g = state.lock().unwrap();
    // A canceled task must not be completed after dropping/re-taking state.
    if matches!(g.tasks.get(&task), Some((_, _, _, _, false))) {
        let (response, data, error) = materialize(&mut g, result, url);
        if let Some(entry) = g.tasks.get_mut(&task) {
            (entry.1, entry.2, entry.3) = (response, data, error);
        }
    }
    StubOutcome::Return(0)
}

pub(super) fn send_synchronous(
    state: &Mutex<FrameworkState>,
    g: MutexGuard<'_, FrameworkState>,
    args: &StubArgs,
    mem: &mut GuestMemory,
) -> StubOutcome {
    g.foundation_http.note("sync.enter", 0);
    let request = args.args[2];
    let response_out = args.args[3];
    let error_out = args.args[4];
    // Optional out arguments use independent LP64 pointer slots. Reject bad
    // pointers before networking rather than writing to guest address zero.
    if (response_out != 0 && !mem.is_mapped(response_out, 8))
        || (error_out != 0 && !mem.is_mapped(error_out, 8))
        || (response_out != 0 && error_out != 0 && response_out.abs_diff(error_out) < 8)
    {
        g.foundation_http.note("sync.invalid-output", 0);
        return StubOutcome::Return(0);
    }
    let plan = g
        .requests
        .get(&request)
        .cloned()
        .map(|request| Plan::capture(&g, request));
    if plan.is_none() {
        g.foundation_http.note("sync.missing-request", -1002);
    }
    drop(g);
    let (result, url) = if let Some(plan) = plan {
        plan.perform()
    } else {
        log("sync.missing-request (unknown NSURLRequest object)".into());
        (
            Err(FoundationError::new(-1002, "missing URL request")),
            String::new(),
        )
    };
    let mut g = state.lock().unwrap();
    let (response, data, error) = materialize(&mut g, result, url);
    if response_out != 0 {
        let _ = mem.write_u64(response_out, response);
    }
    if error_out != 0 {
        let _ = mem.write_u64(error_out, error);
    }
    StubOutcome::Return(data)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use wineglass_runtime::StubRegistry;

    const RESPONSE_OUT: u64 = 0x1200;
    const ERROR_OUT: u64 = 0x1208;

    struct Fixture {
        state: Arc<Mutex<FrameworkState>>,
        registry: StubRegistry,
        mem: GuestMemory,
        nsurl_request: u64,
        nsurl_connection: u64,
        session: u64,
    }

    impl Fixture {
        fn new() -> Self {
            let state = Arc::new(Mutex::new(FrameworkState::new()));
            let (nsurl_request, nsurl_connection, session) = {
                let mut g = state.lock().unwrap();
                (
                    g.objc
                        .register_class("NSURLRequest", Some("NSObject"), vec![]),
                    g.objc
                        .register_class("NSURLConnection", Some("NSObject"), vec![]),
                    g.objc.alloc_object("NSURLSession"),
                )
            };
            let mut registry = StubRegistry::new();
            crate::install_framework_stubs(&mut registry, state.clone());
            let mut mem = GuestMemory::new();
            mem.map_region(0x1000, 0x1000);
            Self {
                state,
                registry,
                mem,
                nsurl_request,
                nsurl_connection,
                session,
            }
        }

        fn url(&self, raw: &str) -> u64 {
            let mut g = self.state.lock().unwrap();
            let id = g.objc.alloc_object("NSURL");
            g.urls.insert(id, raw.into());
            id
        }

        fn send(&mut self, receiver: u64, sel: &str, x: [u64; 3], d0: f64) -> u64 {
            let selector = self.state.lock().unwrap().objc.intern_selector(sel);
            let fp = [d0.to_bits(), 0, 0, 0, 0, 0, 0, 0];
            let out = self.registry.dispatch_fp(
                "objc_msgSend",
                [receiver, selector, x[0], x[1], x[2], 0, 0, 0],
                fp,
                0,
                0,
                0,
                [0; 31],
                &mut self.mem,
            );
            match out {
                Some(StubOutcome::Return(value)) => value,
                _ => panic!("unexpected Foundation selector result"),
            }
        }

        fn request(&mut self, url: u64, cache: u64, timeout: f64) -> u64 {
            self.send(
                self.nsurl_request,
                "requestWithURL:cachePolicy:timeoutInterval:",
                [url, cache, 0],
                timeout,
            )
        }

        fn send_request(&mut self, request: u64, response: u64, error: u64) -> u64 {
            self.send(
                self.nsurl_connection,
                "sendSynchronousRequest:returningResponse:error:",
                [request, response, error],
                0.0,
            )
        }

        fn fake_transport(
            &self,
            run: impl Fn(&HttpRequest, Route) -> Result<HttpResponse, NetworkError>
                + Send
                + Sync
                + 'static,
        ) -> Arc<AtomicUsize> {
            let calls = Arc::new(AtomicUsize::new(0));
            let hit = calls.clone();
            let weak = Arc::downgrade(&self.state);
            self.state.lock().unwrap().foundation_http.execute = Arc::new(move |req, route| {
                let state = weak.upgrade().unwrap();
                assert!(
                    state.try_lock().is_ok(),
                    "framework state locked through transport I/O"
                );
                hit.fetch_add(1, Ordering::Relaxed);
                run(req, route)
            });
            calls
        }
    }

    #[test]
    fn trace_only_emits_fixed_phases_and_codes_and_stops_at_its_bound() {
        let mut f = Fixture::new();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let collect = seen.clone();
        let calls = f.fake_transport(|_, _| Err(NetworkError::Io("private diagnostic".into())));
        {
            let mut s = f.state.lock().unwrap();
            s.set_public_https_policy(|_, _| false);
            s.foundation_http.trace = Some(Arc::new(Trace {
                remaining: AtomicUsize::new(6),
                emit: Box::new(move |phase, status| collect.lock().unwrap().push((phase, status))),
            }));
        }
        let url = f.url("https://fixture.invalid/private?value=sensitive");
        let request = f.request(url, 0, 1.);
        assert_ne!(request, 0);
        f.send_request(request, RESPONSE_OUT, ERROR_OUT);
        f.state.lock().unwrap().offline = true;
        f.send_request(request, RESPONSE_OUT, ERROR_OUT);
        f.send_request(request, RESPONSE_OUT, ERROR_OUT);
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert_eq!(
            *seen.lock().unwrap(),
            [
                ("request.options", 0),
                ("sync.enter", 0),
                ("transport.strict", 0),
                ("transport.error", -1004),
                ("sync.enter", 0),
                ("transport.offline", -1009),
                ("trace.limit", 0),
            ]
        );
    }

    #[test]
    fn machine_dispatches_class_import_through_loader_style_data_slot() {
        use wineglass_runtime::{CpuState, Machine, ResolvedImport};
        let mut f = Fixture::new();
        let _ = f.fake_transport(|_, _| {
            Ok(HttpResponse {
                status_code: 207,
                headers: HashMap::new(),
                body: vec![7],
            })
        });
        let url = f.url("https://fixture.invalid/");
        let req = f.request(url, 0, 1.);
        let selector = f
            .state
            .lock()
            .unwrap()
            .objc
            .intern_selector("sendSynchronousRequest:returningResponse:error:");
        let imports = vec![
            ResolvedImport {
                name: "_objc_msgSend".into(),
                library: None,
                stub_addr: 0x3000,
                known: true,
            },
            ResolvedImport {
                name: "_OBJC_CLASS_$_NSURLConnection".into(),
                library: None,
                stub_addr: 0x3010,
                known: false,
            },
        ];
        // Exactly the address map and data slot the loader creates for a
        // class symbol; the symbol's callable/data-word summary is false.
        f.registry.set_resolved_imports(&imports);
        f.mem.map_region(0x3000, 0x1000);
        f.mem.write_u64(0x1100, 0x3010).unwrap();
        f.mem.write_u32(0x1120, 0xf940_00a0).unwrap(); // ldr x0,[x5] (class import ptr)
        f.mem.write_u32(0x1124, 0xd61f_00c0).unwrap(); // br x6 (objc_msgSend)
        let mut machine = Machine::new(CpuState::new(0x1120, 0x1f00), f.mem, f.registry, imports);
        let data = machine
            .call_guest_callback(
                0x1120,
                &[0, selector, req, RESPONSE_OUT, ERROR_OUT, 0x1100, 0x3000],
                &[],
                32,
            )
            .unwrap();
        let response = machine.memory.read_u64(RESPONSE_OUT).unwrap();
        assert_eq!(machine.memory.read_u64(ERROR_OUT).unwrap(), 0);
        let g = f.state.lock().unwrap();
        assert_eq!(g.responses[&response].0, 207);
        assert_eq!(g.data_blobs[&(data as u64)], [7]);
    }

    #[test]
    fn sync_request_overload_uses_fp_timeout_and_materializes_data_response_and_error() {
        let mut f = Fixture::new();
        let calls = f.fake_transport(|request, route| {
            assert!(matches!(route, Route::Legacy(_)));
            assert_eq!(request.timeout_secs, 13);
            Ok(HttpResponse {
                status_code: 418,
                headers: HashMap::new(),
                body: vec![4, 8, 15],
            })
        });
        let url = f.url("https://fixture.invalid/");
        for policy in 3..=6 {
            assert_ne!(
                f.request(url, policy, 12.5),
                0,
                "policy {policy} must not be nil"
            );
        }
        assert_eq!(f.request(url, 7, 12.5), 0);
        assert_eq!(f.request(url, 0, f64::NAN), 0);
        let id = f.request(url, 1, 12.5);
        assert_ne!(id, 0);
        assert_eq!(f.send_request(id, RESPONSE_OUT, RESPONSE_OUT + 4), 0);
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        let data = f.send_request(id, RESPONSE_OUT, ERROR_OUT);
        assert_ne!(data, 0);
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        let response = f.mem.read_u64(RESPONSE_OUT).unwrap();
        assert_ne!(response, 0);
        assert_eq!(f.mem.read_u64(ERROR_OUT).unwrap(), 0);
        let g = f.state.lock().unwrap();
        assert_eq!(g.responses[&response].0, 418);
        assert_eq!(g.data_blobs[&data], [4, 8, 15]);
    }

    #[test]
    fn strict_and_offline_denials_apply_to_both_foundation_entrypoints() {
        let mut f = Fixture::new();
        f.state
            .lock()
            .unwrap()
            .set_public_https_policy(|host, port| host == "fixture.invalid" && port == 443);
        let attempts = f.fake_transport(|_, route| {
            let Route::Public(policy) = route else {
                panic!("strict mode reached legacy HTTP")
            };
            assert!(policy("fixture.invalid", 443));
            assert!(!policy("other.invalid", 443));
            Err(NetworkError::Io("fake-private-diagnostic".into()))
        });
        let http = f.url("http://fixture.invalid/");
        let https = f.url("https://fixture.invalid/");
        let request = f.request(http, 0, 2.);
        let secure = f.request(https, 0, 2.);

        assert_eq!(f.send_request(request, RESPONSE_OUT, ERROR_OUT), 0);
        let error = f.mem.read_u64(ERROR_OUT).unwrap();
        assert_eq!(f.mem.read_u64(RESPONSE_OUT).unwrap(), 0);
        assert_eq!(f.state.lock().unwrap().errors[&error].0, -1002);
        for (create, arg) in [
            ("dataTaskWithURL:", http),
            ("dataTaskWithRequest:", request),
        ] {
            let task = f.send(f.session, create, [arg, 0, 0], 0.);
            f.send(task, "resume", [0; 3], 0.);
            let g = f.state.lock().unwrap();
            let (_, response, data, error, _) = g.tasks[&task];
            assert_eq!((response, data), (0, 0));
            assert_eq!(g.errors[&error].0, -1002);
        }
        let canceled = f.send(f.session, "dataTaskWithRequest:", [secure, 0, 0], 0.);
        f.send(canceled, "cancel", [0; 3], 0.);
        f.send(canceled, "resume", [0; 3], 0.);
        assert_eq!(attempts.load(Ordering::Relaxed), 0);

        f.state.lock().unwrap().offline = true;
        assert_eq!(f.send_request(secure, RESPONSE_OUT, ERROR_OUT), 0);
        let offline_task = f.send(f.session, "dataTaskWithURL:", [https, 0, 0], 0.);
        f.send(offline_task, "resume", [0; 3], 0.);
        let offline_error = f.mem.read_u64(ERROR_OUT).unwrap();
        assert_eq!(f.state.lock().unwrap().errors[&offline_error].0, -1009);
        let g = f.state.lock().unwrap();
        assert_eq!(g.errors[&g.tasks[&offline_task].3].0, -1009);
        drop(g);
        assert_eq!(attempts.load(Ordering::Relaxed), 0);

        f.state.lock().unwrap().offline = false;
        assert_eq!(f.send_request(secure, RESPONSE_OUT, ERROR_OUT), 0);
        let err = f.mem.read_u64(ERROR_OUT).unwrap();
        assert_eq!(
            f.state.lock().unwrap().errors[&err],
            (-1004, "HTTPS transfer failed".into())
        );
        let task = f.send(f.session, "dataTaskWithURL:", [https, 0, 0], 0.);
        f.send(task, "resume", [0; 3], 0.);
        let g = f.state.lock().unwrap();
        assert_eq!(
            g.errors[&g.tasks[&task].3],
            (-1004, "HTTPS transfer failed".into())
        );
        assert_eq!(attempts.load(Ordering::Relaxed), 2);
    }

    fn str_obj(f: &Fixture, text: &str) -> u64 {
        let mut g = f.state.lock().unwrap();
        g.ns_string(text.into())
    }

    #[test]
    fn mutable_request_roundtrips_method_body_headers_and_sends_them() {
        let mut f = Fixture::new();
        let calls = f.fake_transport(|req, _| {
            assert_eq!(req.method, "POST");
            assert_eq!(req.body, b"a=1");
            assert_eq!(req.headers, [("Content-Type".to_owned(), "x/y".to_owned())]);
            assert!(!req
                .headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("user-agent")));
            Ok(HttpResponse {
                status_code: 200,
                headers: HashMap::from([
                    ("content-type".into(), "text/plain; charset=UTF-8".into()),
                    ("content-length".into(), "2".into()),
                ]),
                body: b"ok".to_vec(),
            })
        });
        let url = f.url("https://fixture.invalid/p");
        let req = f.request(url, 0, 5.);
        let (post, ct, ctv) = (
            str_obj(&f, "POST"),
            str_obj(&f, "Content-Type"),
            str_obj(&f, "x/y"),
        );
        let ctv2 = str_obj(&f, "z/z");
        f.send(req, "setHTTPMethod:", [post, 0, 0], 0.);
        f.send(req, "setValue:forHTTPHeaderField:", [ctv2, ct, 0], 0.);
        f.send(req, "setValue:forHTTPHeaderField:", [ctv, ct, 0], 0.);
        let body = {
            let mut g = f.state.lock().unwrap();
            let id = g.objc.alloc_object("NSData");
            g.data_blobs.insert(id, b"a=1".to_vec());
            id
        };
        f.send(req, "setHTTPBody:", [body, 0, 0], 0.);
        assert_ne!(f.send(req, "HTTPBody", [0; 3], 0.), 0);
        let m = f.send(req, "HTTPMethod", [0; 3], 0.);
        assert_eq!(f.state.lock().unwrap().strings[&m], "POST");
        let dict = f.send(req, "allHTTPHeaderFields", [0; 3], 0.);
        assert_eq!(f.state.lock().unwrap().dictionaries[&dict].len(), 1);
        assert_eq!(f.send(req, "cachePolicy", [0; 3], 0.), 0);
        f.send_request(req, RESPONSE_OUT, ERROR_OUT);
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        let resp = f.mem.read_u64(RESPONSE_OUT).unwrap();
        assert_eq!(f.send(resp, "statusCode", [0; 3], 0.), 200);
        assert_eq!(f.send(resp, "expectedContentLength", [0; 3], 0.), 2);
        let mime = f.send(resp, "MIMEType", [0; 3], 0.);
        assert_eq!(f.state.lock().unwrap().strings[&mime], "text/plain");
        let enc = f.send(resp, "textEncodingName", [0; 3], 0.);
        assert_eq!(f.state.lock().unwrap().strings[&enc], "utf-8");
        assert_ne!(f.send(resp, "allHeaderFields", [0; 3], 0.), 0);
    }

    #[test]
    fn redirects_are_followed_with_a_limit_and_post_becomes_get() {
        let mut f = Fixture::new();
        let calls = f.fake_transport(|req, _| {
            if req.url.ends_with("/final") {
                assert_eq!(req.method, "GET");
                assert!(req.body.is_empty());
                return Ok(HttpResponse {
                    status_code: 200,
                    headers: HashMap::new(),
                    body: vec![1],
                });
            }
            Ok(HttpResponse {
                status_code: 302,
                headers: HashMap::from([("location".into(), "/final".into())]),
                body: vec![],
            })
        });
        let url = f.url("https://fixture.invalid/a/b");
        let req = f.request(url, 0, 5.);
        let post = str_obj(&f, "POST");
        f.send(req, "setHTTPMethod:", [post, 0, 0], 0.);
        assert_ne!(f.send_request(req, RESPONSE_OUT, ERROR_OUT), 0);
        assert_eq!(calls.load(Ordering::Relaxed), 2);

        let loops = f.fake_transport(|_, _| {
            Ok(HttpResponse {
                status_code: 301,
                headers: HashMap::from([("location".into(), "https://fixture.invalid/x".into())]),
                body: vec![],
            })
        });
        assert_eq!(f.send_request(req, RESPONSE_OUT, ERROR_OUT), 0);
        assert_eq!(loops.load(Ordering::Relaxed), MAX_REDIRECTS + 1);
        let err = f.mem.read_u64(ERROR_OUT).unwrap();
        assert_eq!(f.state.lock().unwrap().errors[&err].0, -1007);
    }

    #[test]
    fn gzip_and_deflate_bodies_are_decoded() {
        use std::io::Write;
        let mut f = Fixture::new();
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz.write_all(b"hello gzip").unwrap();
        let gz = gz.finish().unwrap();
        let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        z.write_all(b"hello deflate").unwrap();
        let z = z.finish().unwrap();
        for (enc, body, want) in [
            ("gzip", gz, &b"hello gzip"[..]),
            ("deflate", z, b"hello deflate"),
        ] {
            let payload = body.clone();
            f.fake_transport(move |_, _| {
                Ok(HttpResponse {
                    status_code: 200,
                    headers: HashMap::from([("content-encoding".into(), enc.into())]),
                    body: payload.clone(),
                })
            });
            let url = f.url("https://fixture.invalid/");
            let req = f.request(url, 0, 5.);
            let data = f.send_request(req, RESPONSE_OUT, ERROR_OUT);
            assert_eq!(f.state.lock().unwrap().data_blobs[&data], want);
        }
        f.fake_transport(|_, _| {
            Ok(HttpResponse {
                status_code: 200,
                headers: HashMap::from([("content-encoding".into(), "gzip".into())]),
                body: b"not gzip".to_vec(),
            })
        });
        let url = f.url("https://fixture.invalid/");
        let req = f.request(url, 0, 5.);
        assert_eq!(f.send_request(req, RESPONSE_OUT, ERROR_OUT), 0);
        let err = f.mem.read_u64(ERROR_OUT).unwrap();
        assert_eq!(f.state.lock().unwrap().errors[&err].0, -1015);
    }

    #[test]
    fn transport_errors_have_distinct_codes_domain_and_user_info() {
        let cases = [
            (
                NetworkError::Io("HTTPS transfer deadline exceeded".into()),
                -1001,
            ),
            (NetworkError::Io("HTTPS resolution failed".into()), -1003),
            (
                NetworkError::Io("Connection refused (os error 111)".into()),
                -1004,
            ),
            (NetworkError::BlockedByPolicy("x".into()), -1009),
            (NetworkError::TlsUnavailable("x".into()), -1200),
            (NetworkError::InvalidUrl("x".into()), -1002),
        ];
        for strict in [true, false] {
            for (error, code) in cases.clone() {
                let mut f = Fixture::new();
                if strict {
                    f.state.lock().unwrap().set_public_https_policy(|_, _| true);
                }
                f.fake_transport(move |_, _| Err(error.clone()));
                let url = f.url("https://fixture.invalid/secret");
                let req = f.request(url, 0, 5.);
                assert_eq!(f.send_request(req, RESPONSE_OUT, ERROR_OUT), 0);
                let err = f.mem.read_u64(ERROR_OUT).unwrap();
                assert_eq!(f.send(err, "code", [0; 3], 0.) as i64, code);
                let domain = f.send(err, "domain", [0; 3], 0.);
                assert_eq!(f.state.lock().unwrap().strings[&domain], "NSURLErrorDomain");
                let info = f.send(err, "userInfo", [0; 3], 0.);
                let g = f.state.lock().unwrap();
                let keys: Vec<_> = g.dictionaries[&info]
                    .iter()
                    .map(|(k, _)| g.strings[k].clone())
                    .collect();
                assert!(keys.contains(&"NSLocalizedDescription".to_owned()));
                assert!(keys.contains(&"NSErrorFailingURLKey".to_owned()));
            }
        }
    }
}
