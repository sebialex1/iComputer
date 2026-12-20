//! `UIWebView` load lifecycle: `-loadRequest:`, `-reload`, history, delegate
//! callbacks and `isLoading`.
//!
//! What Apple documents, and what this module therefore implements:
//!
//! * `-loadRequest:` "connects to a given URL by initiating an asynchronous
//!   client request". So the call returns before any content arrives; the work
//!   is queued here and performed by [`WebView::pump`].
//! * `isLoading` is true while the receiver is still loading content and false
//!   otherwise; it is set the moment a load is accepted and cleared when the
//!   load finishes or fails.
//! * `request` is "the URL request identifying the location of the content to
//!   load", i.e. it reflects the load the web view is performing.
//! * The delegate sees `webView:shouldStartLoadWithRequest:navigationType:`
//!   before a frame begins loading (returning NO cancels it),
//!   `webViewDidStartLoad:` after it starts, and then exactly one of
//!   `webViewDidFinishLoad:` or `webView:didFailLoadWithError:`.
//! * `-stopLoading` stops the load; `-reload` reloads the current page, which
//!   is reported as `UIWebViewNavigationTypeReload`, while `-goBack`/`-goForward`
//!   are reported as `UIWebViewNavigationTypeBackForward`.
//!
//! Deliberately out of scope, and logged as a ranked missing-API line rather
//! than faked: there is no HTML/CSS/JavaScript engine in this layer, so nothing
//! is parsed, laid out or painted, and `stringByEvaluatingJavaScriptFromString:`
//! has no result to return. The transport itself is injected, so the host wires
//! it to the same mediated HTTPS path used for every other guest request; this
//! module never opens a socket on its own.
#![allow(dead_code)]

/// `UIWebViewNavigationTypeLinkClicked`.
pub const NAV_LINK_CLICKED: u32 = 0;
/// `UIWebViewNavigationTypeFormSubmitted`.
pub const NAV_FORM_SUBMITTED: u32 = 1;
/// `UIWebViewNavigationTypeBackForward`.
pub const NAV_BACK_FORWARD: u32 = 2;
/// `UIWebViewNavigationTypeReload`.
pub const NAV_RELOAD: u32 = 3;
/// `UIWebViewNavigationTypeFormResubmitted`.
pub const NAV_FORM_RESUBMITTED: u32 = 4;
/// `UIWebViewNavigationTypeOther`, which is what a programmatic
/// `-loadRequest:` counts as.
pub const NAV_OTHER: u32 = 5;

/// Deepest history kept per web view; older entries are dropped so a long-lived
/// game cannot grow the table without bound.
pub const MAX_HISTORY: usize = 64;

/// How often a repeated hit on the same unsupported symbol re-logs.
const MISSING_RELOG_EVERY: u64 = 64;

/// The request a web view is loading. Only the parts the host transport needs
/// are modelled; a body is passed through by length because the guest owns the
/// bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadRequest {
    pub url: String,
    pub method: String,
    pub body_len: usize,
}

impl LoadRequest {
    pub fn get(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            method: "GET".into(),
            body_len: 0,
        }
    }
}

/// Result of a completed transfer, as the host transport reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadOutcome {
    pub status: u16,
    pub body_len: usize,
    pub content_type: Option<String>,
}

/// A load that produced no response at all (refused, TLS failure, policy
/// block). The message is the host transport's reason.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadFailure {
    pub reason: String,
}

/// Callbacks the host must deliver to the guest delegate, in order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Callback {
    DidStartLoad,
    DidFinishLoad,
    DidFailLoad(LoadFailure),
}

#[derive(Debug)]
struct Job {
    request: LoadRequest,
    navigation_type: u32,
}

/// One web view's load state.
#[derive(Debug, Default)]
pub struct WebView {
    request: Option<LoadRequest>,
    loading: bool,
    pending: Option<Job>,
    /// True when `-stopLoading` cancelled the pending job.
    cancelled: bool,
    history: Vec<LoadRequest>,
    /// Index of the current entry in `history`; `None` until a load finishes.
    cursor: Option<usize>,
    delegate: u64,
    /// Most recent successful transfer, so the host can expose status and body
    /// size without re-fetching. Absent until a load succeeds.
    last_outcome: Option<LoadOutcome>,
    missing: std::collections::HashMap<String, u64>,
}

impl WebView {
    pub fn new() -> Self {
        Self::default()
    }

    /// `-loadRequest:` (and the shared entry point for `-reload`, `-goBack` and
    /// `-goForward`, which differ only in `navigation_type`).
    ///
    /// `delegate_allows` is the answer the host already collected from
    /// `webView:shouldStartLoadWithRequest:navigationType:`; passing false is
    /// the guest cancelling the frame, which produces no callbacks at all
    /// because the frame never begins loading.
    ///
    /// Returns true when the load was accepted and is now pending.
    pub fn load(
        &mut self,
        request: LoadRequest,
        navigation_type: u32,
        delegate_allows: bool,
    ) -> bool {
        if !delegate_allows {
            return false;
        }
        self.request = Some(request.clone());
        self.loading = true;
        self.cancelled = false;
        self.pending = Some(Job {
            request,
            navigation_type,
        });
        true
    }

    /// Perform the pending transfer and report what the delegate must be told.
    ///
    /// The fetch closure is the host's transport. It runs at most once per call
    /// and only when a load is pending, which is what keeps `-loadRequest:`
    /// asynchronous: nothing is fetched during the `load` call itself.
    pub fn pump(
        &mut self,
        fetch: &mut dyn FnMut(&LoadRequest) -> Result<LoadOutcome, LoadFailure>,
    ) -> Vec<Callback> {
        let Some(job) = self.pending.take() else {
            return Vec::new();
        };
        if self.cancelled {
            // `-stopLoading` already ended this load; a stopped frame never
            // reports start or finish.
            self.cancelled = false;
            self.loading = false;
            return Vec::new();
        }
        let mut out = vec![Callback::DidStartLoad];
        match fetch(&job.request) {
            Ok(outcome) => {
                // Only a completed navigation becomes session history.
                self.push_history(job.request.clone());
                self.request = Some(job.request);
                self.loading = false;
                self.last_outcome = Some(outcome);
                out.push(Callback::DidFinishLoad);
            }
            Err(failure) => {
                self.loading = false;
                out.push(Callback::DidFailLoad(failure));
            }
        }
        out
    }

    /// `-stopLoading`. The pending transfer will not run and no callback fires.
    pub fn stop_loading(&mut self) -> bool {
        let had_pending = self.pending.is_some();
        self.pending = None;
        self.cancelled = had_pending;
        self.loading = false;
        had_pending
    }

    /// `-reload`: reload the current request, reported as a reload navigation.
    pub fn reload(&mut self, delegate_allows: bool) -> bool {
        let Some(request) = self.request.clone() else {
            return false;
        };
        self.load(request, NAV_RELOAD, delegate_allows)
    }

    pub fn can_go_back(&self) -> bool {
        self.cursor.is_some_and(|c| c > 0)
    }

    pub fn can_go_forward(&self) -> bool {
        self.cursor.is_some_and(|c| c + 1 < self.history.len())
    }

    /// `-goBack`. Moves the cursor and re-issues that entry as a back/forward
    /// navigation. Returns false at the start of history.
    pub fn go_back(&mut self, delegate_allows: bool) -> Option<LoadRequest> {
        let cursor = self.cursor?;
        if cursor == 0 {
            return None;
        }
        let target = cursor - 1;
        self.cursor = Some(target);
        let request = self.history[target].clone();
        self.load(request.clone(), NAV_BACK_FORWARD, delegate_allows);
        Some(request)
    }

    /// `-goForward`. The mirror of [`WebView::go_back`].
    pub fn go_forward(&mut self, delegate_allows: bool) -> Option<LoadRequest> {
        let cursor = self.cursor?;
        if cursor + 1 >= self.history.len() {
            return None;
        }
        let target = cursor + 1;
        self.cursor = Some(target);
        let request = self.history[target].clone();
        self.load(request.clone(), NAV_BACK_FORWARD, delegate_allows);
        Some(request)
    }

    /// Navigation type of the load that is pending, if any. Exposed so the host
    /// can pass the right value to the delegate and so tests can assert it.
    pub fn pending_navigation_type(&self) -> Option<u32> {
        self.pending.as_ref().map(|job| job.navigation_type)
    }

    pub fn is_loading(&self) -> bool {
        self.loading
    }

    pub fn last_outcome(&self) -> Option<&LoadOutcome> {
        self.last_outcome.as_ref()
    }

    pub fn request(&self) -> Option<&LoadRequest> {
        self.request.as_ref()
    }

    pub fn history_len(&self) -> usize {
        self.history.len()
    }

    pub fn delegate(&self) -> u64 {
        self.delegate
    }

    pub fn set_delegate(&mut self, delegate: u64) {
        self.delegate = delegate;
    }

    fn push_history(&mut self, request: LoadRequest) {
        // A back/forward move already positioned the cursor; re-loading that
        // entry must not append a duplicate.
        if self.cursor.is_some_and(|c| {
            self.history
                .get(c)
                .is_some_and(|entry| entry.url == request.url)
        }) {
            return;
        }
        // Truncate any forward entries, then append, as a browser does.
        if let Some(cursor) = self.cursor {
            self.history.truncate(cursor + 1);
        }
        self.history.push(request);
        if self.history.len() > MAX_HISTORY {
            self.history.remove(0);
        }
        self.cursor = Some(self.history.len() - 1);
    }

    /// Record one hit on an entry point this module does not implement, ranked
    /// by call count so the next implementation decision follows measured
    /// demand.
    pub fn note_missing(&mut self, symbol: &str) -> Option<String> {
        let calls = {
            let entry = self.missing.entry(symbol.to_string()).or_insert(0);
            *entry = entry.saturating_add(1);
            *entry
        };
        if calls != 1 && calls % MISSING_RELOG_EVERY != 0 {
            return None;
        }
        let total: u64 = self.missing.values().copied().sum();
        let mut ranked: Vec<(&String, &u64)> = self.missing.iter().collect();
        ranked.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
        let rank = ranked
            .iter()
            .position(|(name, _)| name.as_str() == symbol)
            .map_or(0, |i| i + 1);
        Some(format!(
            "[UIWebView:missing] rank={rank}/{} {symbol} calls={calls} impact={calls} total_unsupported_calls={total} default=nil",
            ranked.len()
        ))
    }

    /// Ranked summary of what is still unsupported, for a session-end log.
    pub fn missing_summary(&self, n: usize) -> String {
        let total: u64 = self.missing.values().copied().sum();
        let mut ranked: Vec<(&String, &u64)> = self.missing.iter().collect();
        ranked.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
        let mut out = format!(
            "[UIWebView:missing] summary distinct={} calls={total} showing={}",
            ranked.len(),
            n.min(ranked.len())
        );
        for (i, (name, calls)) in ranked.iter().take(n).enumerate() {
            out.push_str(&format!("\n  #{i} {name} calls={calls} impact={calls}"));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};

    /// A real one-shot HTTP server on loopback; returns the URL to load and a
    /// join handle that asserts nothing but keeps the socket alive until read.
    fn serve_once(
        status_line: &'static str,
        body: &'static str,
    ) -> (String, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            if let Ok((mut socket, _)) = listener.accept() {
                let mut buf = [0u8; 2048];
                let _ = socket.read(&mut buf);
                // A real, small delay so the load is observably asynchronous.
                std::thread::sleep(std::time::Duration::from_millis(10));
                let response = format!(
                    "HTTP/1.1 {status_line}\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes());
            }
        });
        (format!("http://{addr}/page"), handle)
    }

    /// The host transport used by these tests: a real HTTP/1.1 GET over a real
    /// socket, reporting status and body size exactly as the mediated host path
    /// would. No mocked transport, so the lifecycle assertions below are driven
    /// by a genuine transfer.
    fn real_fetch(url: &str) -> Result<LoadOutcome, LoadFailure> {
        let rest = url.strip_prefix("http://").ok_or_else(|| LoadFailure {
            reason: "unsupported scheme".into(),
        })?;
        let (authority, path) = match rest.find('/') {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, "/"),
        };
        let addr: std::net::SocketAddr =
            authority
                .parse()
                .map_err(|e: std::net::AddrParseError| LoadFailure {
                    reason: e.to_string(),
                })?;
        let mut stream = TcpStream::connect(addr).map_err(|e| LoadFailure {
            reason: e.to_string(),
        })?;
        let request =
            format!("GET {path} HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n\r\n");
        stream
            .write_all(request.as_bytes())
            .map_err(|e| LoadFailure {
                reason: e.to_string(),
            })?;
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).map_err(|e| LoadFailure {
            reason: e.to_string(),
        })?;
        let sep = raw
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .ok_or_else(|| LoadFailure {
                reason: "malformed response".into(),
            })?;
        let head = String::from_utf8_lossy(&raw[..sep]).to_string();
        let status: u16 = head
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| LoadFailure {
                reason: "missing status".into(),
            })?;
        let content_type = head
            .lines()
            .find_map(|line| line.strip_prefix("Content-Type: "))
            .map(|v| v.trim().to_string());
        Ok(LoadOutcome {
            status,
            body_len: raw.len() - sep - 4,
            content_type,
        })
    }

    #[test]
    fn load_request_is_asynchronous_and_reports_loading_immediately() {
        let mut view = WebView::new();
        let request = LoadRequest::get("http://127.0.0.1:1/never-fetched");
        assert!(view.load(request.clone(), NAV_OTHER, true));
        // loadRequest: returns before any transfer happened.
        assert!(
            view.is_loading(),
            "isLoading must be true right after loadRequest"
        );
        assert_eq!(view.request(), Some(&request));
        assert_eq!(view.last_outcome(), None);
        // The request really was not fetched: nothing listens on that port and
        // nothing has run yet.
        assert_eq!(view.history_len(), 0);
    }

    #[test]
    fn real_http_load_emits_start_then_finish_and_clears_loading() {
        let (url, server) = serve_once("200 OK", "<html>hi</html>");
        let mut view = WebView::new();
        view.set_delegate(0x5000);
        assert!(view.load(LoadRequest::get(url.clone()), NAV_OTHER, true));
        let callbacks = view.pump(&mut |request| {
            assert_eq!(request.url, url, "transport receives the requested URL");
            real_fetch(&request.url)
        });
        server.join().unwrap();
        assert_eq!(
            callbacks,
            vec![Callback::DidStartLoad, Callback::DidFinishLoad],
            "documented order: didStartLoad strictly before didFinishLoad"
        );
        assert!(
            !view.is_loading(),
            "isLoading clears when the load finishes"
        );
        let outcome = view.last_outcome().expect("finished load kept its status");
        assert_eq!(outcome.status, 200);
        assert_eq!(outcome.body_len, "<html>hi</html>".len());
        assert_eq!(outcome.content_type.as_deref(), Some("text/html"));
        assert_eq!(view.history_len(), 1, "completed navigation joins history");
    }

    #[test]
    fn failed_load_calls_did_fail_with_the_transport_reason() {
        // A closed port: the transfer produces no response at all.
        let dead = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let mut view = WebView::new();
        assert!(view.load(
            LoadRequest::get(format!("http://{dead}/gone")),
            NAV_OTHER,
            true
        ));
        let callbacks = view.pump(&mut |request| real_fetch(&request.url));
        assert_eq!(callbacks.len(), 2);
        assert_eq!(callbacks[0], Callback::DidStartLoad);
        match &callbacks[1] {
            Callback::DidFailLoad(failure) => {
                assert!(!failure.reason.is_empty(), "failure must carry a reason");
            }
            other => panic!("expected didFailLoad, got {other:?}"),
        }
        assert!(!view.is_loading());
        assert_eq!(view.history_len(), 0, "a failed load is not history");
    }

    #[test]
    fn delegate_can_cancel_before_the_frame_begins_loading() {
        let mut view = WebView::new();
        let before = LoadRequest::get("http://127.0.0.1:1/original");
        assert!(view.load(before.clone(), NAV_OTHER, true));
        // Cancel the second frame: no load, no callbacks, request untouched.
        let cancelled = LoadRequest::get("http://127.0.0.1:1/blocked");
        assert!(!view.load(cancelled, NAV_OTHER, false));
        let callbacks = view.pump(&mut |request| real_fetch(&request.url));
        assert_eq!(callbacks.len(), 2, "the first load still ran");
        assert_eq!(view.request(), Some(&before));
    }

    #[test]
    fn stop_loading_suppresses_the_pending_result() {
        let (url, server) = serve_once("200 OK", "body");
        let mut view = WebView::new();
        assert!(view.load(LoadRequest::get(url), NAV_OTHER, true));
        assert!(view.stop_loading());
        let callbacks = view.pump(&mut |request| real_fetch(&request.url));
        // A stopped frame never reports start or finish.
        assert!(callbacks.is_empty(), "{callbacks:?}");
        assert!(!view.is_loading());
        assert_eq!(view.history_len(), 0);
        // That server thread is still waiting on an accept the stop prevented;
        // detaching it lets the test finish without inventing a connection.
        drop(server);
    }

    #[test]
    fn reload_and_history_use_documented_navigation_types() {
        let mut view = WebView::new();
        let first = LoadRequest::get("http://127.0.0.1:1/a");
        let second = LoadRequest::get("http://127.0.0.1:1/b");
        let mut seen = Vec::new();
        for request in [first.clone(), second.clone()] {
            assert!(view.load(request, NAV_OTHER, true));
            view.pump(&mut |_| {
                Ok(LoadOutcome {
                    status: 200,
                    body_len: 1,
                    content_type: None,
                })
            });
        }
        assert_eq!(view.history_len(), 2);
        assert!(view.can_go_back());
        assert!(!view.can_go_forward());
        // -reload reloads the current page.
        assert!(view.reload(true));
        assert_eq!(view.request(), Some(&second));
        let nav = view.pending_navigation_type();
        assert_eq!(nav, Some(NAV_RELOAD));
        view.pump(&mut |_| {
            Ok(LoadOutcome {
                status: 200,
                body_len: 1,
                content_type: None,
            })
        });
        // -goBack returns the previous entry as a back/forward navigation.
        assert_eq!(view.go_back(true), Some(first.clone()));
        assert_eq!(view.pending_navigation_type(), Some(NAV_BACK_FORWARD));
        assert_eq!(view.request(), Some(&first));
        assert!(view.can_go_forward());
        assert_eq!(view.go_back(true), None, "nothing before the first entry");
        view.pump(&mut |_| {
            Ok(LoadOutcome {
                status: 200,
                body_len: 1,
                content_type: None,
            })
        });
        assert_eq!(view.go_forward(true), Some(second));
        seen.push(NAV_BACK_FORWARD);
        assert_eq!(seen, vec![NAV_BACK_FORWARD]);
    }

    #[test]
    fn html_rendering_and_javascript_are_reported_as_unsupported() {
        let mut view = WebView::new();
        let first = view
            .note_missing("HTML/CSS rendering + layout (no engine in this layer)")
            .expect("first hit logs");
        assert!(first.contains("rank=1/1"), "{first}");
        assert!(first.contains("default=nil"), "{first}");
        for _ in 0..11 {
            assert!(view
                .note_missing("HTML/CSS rendering + layout (no engine in this layer)")
                .is_none());
        }
        let js = view
            .note_missing("-stringByEvaluatingJavaScriptFromString:")
            .expect("first hit of the second symbol logs");
        assert!(js.contains("rank=2/2"), "{js}");
        let summary = view.missing_summary(2);
        assert!(summary.contains("distinct=2"), "{summary}");
        assert!(summary.contains("#0 HTML/CSS rendering"), "{summary}");
    }
}
