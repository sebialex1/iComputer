//! Synchronous Foundation HTTP dispatch. State is snapshotted under its
//! mutex; host networking happens only after releasing that mutex.
use super::FrameworkState;
use std::fmt;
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
}

impl Default for Http {
    fn default() -> Self {
        Self {
            strict: None,
            trace: Trace::from_env(),
            execute: Arc::new(|req, route| match route {
                Route::Legacy(policy) => net::execute_http(req, policy),
                Route::Public(policy) => {
                    net::execute_public_https_with_host_policy(req, |host, port| policy(host, port))
                }
            }),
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

    fn perform(self) -> Result<HttpResponse, FoundationError> {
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
                &self.raw.url,
                &self.raw.method,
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
                &self.raw.url,
                &self.raw.method,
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
        let result = (self.transport)(&self.raw, self.route);
        match &result {
            Ok(response) => guest_https(
                &self.raw.url,
                &self.raw.method,
                format!(
                    "status={} body={}",
                    response.status_code,
                    response.body.len()
                ),
            ),
            Err(error) => guest_https(
                &self.raw.url,
                &self.raw.method,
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
        Self(-1, error.to_string())
    }

    fn sanitized(error: NetworkError) -> Self {
        // Do not put an underlying URL, header, address, or body in logs or in
        // emitted strict-transport descriptions.
        match error {
            NetworkError::InvalidUrl(_) => Self::new(-1002, "unsupported HTTPS request"),
            NetworkError::BlockedByPolicy(_) => Self::new(-1009, "HTTPS blocked by launch policy"),
            NetworkError::TooManyRedirects => Self::new(-1007, "HTTPS redirects are disabled"),
            NetworkError::TlsUnavailable(_) | NetworkError::Io(_) => {
                Self::new(-1004, "HTTPS transfer failed")
            }
        }
    }
}

pub(super) fn create_with_options(
    g: &mut FrameworkState,
    class: &str,
    args: &StubArgs,
) -> StubOutcome {
    // Darwin places the timeout double in d0, independently of the object
    // and NSInteger arguments in x2/x3. This provider has no HTTP cache;
    // cache policies that permit a request on a cache miss are supported.
    let timeout = f64::from_bits(args.fp[0]);
    if !matches!(class, "NSURLRequest" | "NSMutableURLRequest")
        || !matches!(args.args[3], 0 | 1 | 2)
        || !(timeout.is_finite() && timeout > 0.0 && timeout <= 300.0)
    {
        g.foundation_http.note("request.options-rejected", 0);
        return StubOutcome::Return(0);
    }
    let Some(url) = g.urls.get(&args.args[2]).cloned() else {
        g.foundation_http.note("request.missing-url", 0);
        return StubOutcome::Return(0);
    };
    g.foundation_http.note("request.options", 0);
    let id = g.objc.alloc_object(class);
    let mut request = HttpRequest::get(url);
    request.timeout_secs = timeout.ceil() as u64;
    g.requests.insert(id, request);
    StubOutcome::Return(id)
}

fn materialize(
    g: &mut FrameworkState,
    result: Result<HttpResponse, FoundationError>,
) -> (u64, u64, u64) {
    match result {
        Ok(response) => {
            let response_id = g.objc.alloc_object("NSHTTPURLResponse");
            g.responses
                .insert(response_id, (response.status_code, response.headers));
            let data_id = g.objc.alloc_object("NSData");
            g.data_blobs.insert(data_id, response.body);
            (response_id, data_id, 0)
        }
        Err(FoundationError(code, description)) => {
            let error_id = g.objc.alloc_object("NSError");
            g.errors.insert(error_id, (code, description));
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
    let result = plan.perform();
    let mut g = state.lock().unwrap();
    // A canceled task must not be completed after dropping/re-taking state.
    if matches!(g.tasks.get(&task), Some((_, _, _, _, false))) {
        let (response, data, error) = materialize(&mut g, result);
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
    let result = if let Some(plan) = plan {
        plan.perform()
    } else {
        Err(FoundationError::new(-1002, "missing URL request"))
    };
    let mut g = state.lock().unwrap();
    let (response, data, error) = materialize(&mut g, result);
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
        assert_eq!(
            f.request(url, 3, 12.5),
            0,
            "cache-only must not initiate network"
        );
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
}
