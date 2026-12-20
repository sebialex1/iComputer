//! Legacy NSURLConnection: connection object lifecycle and observable state.
//!
//! iOS apps still ship the pre-NSURLSession API. What is modelled here is the
//! documented object behaviour: the two initialisers (with and without
//! `startImmediately:`), `-start`, `-cancel`, the request accessors and the
//! delegate association. Transferring bytes is *not* done here — the HTTP
//! engine lives in `foundation_http` and is private to that module — so a
//! connection that begins loading records a ranked missing-API line instead of
//! pretending it is transferring. `+sendSynchronousRequest:returningResponse:
//! error:` is real, handled in `lib.rs`, and deliberately not intercepted.

// ---- standalone-core-begin ----
// Everything between the markers depends on nothing from the crate; a harness
// compiles this region on its own to run the unit tests below.

use std::collections::HashMap;

/// Bound on distinct selectors the missing-API log keeps.
pub const MAX_MISSING_ENTRIES: usize = 64;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LoadState {
    /// Created with `startImmediately:NO`; nothing has been requested yet.
    Idle,
    /// `-start` was accepted and the connection is (nominally) transferring.
    Loading,
    /// The transfer completed.
    Finished,
    /// `-cancel` was called, or the connection was cancelled before it started.
    Cancelled,
}

/// One connection object. The request and delegate are opaque guest ids; the
/// connection only tracks the lifecycle Foundation documents.
#[derive(Clone, Debug)]
pub struct Connection {
    request: u64,
    delegate: u64,
    start_immediately: bool,
    state: LoadState,
}

impl Connection {
    /// `-initWithRequest:delegate:` is documented to be exactly
    /// `-initWithRequest:delegate:startImmediately:YES`.
    pub fn new(request: u64, delegate: u64, start_immediately: bool) -> Self {
        Self {
            request,
            delegate,
            start_immediately,
            state: if start_immediately {
                LoadState::Loading
            } else {
                LoadState::Idle
            },
        }
    }

    pub fn request(&self) -> u64 {
        self.request
    }

    pub fn delegate(&self) -> u64 {
        self.delegate
    }

    pub fn state(&self) -> LoadState {
        self.state
    }

    pub fn start_immediately(&self) -> bool {
        self.start_immediately
    }

    /// `-start`. Returns whether this call actually began loading. Starting a
    /// connection twice, or starting one that was cancelled or already
    /// finished, does nothing.
    pub fn start(&mut self) -> bool {
        match self.state {
            LoadState::Idle => {
                self.state = LoadState::Loading;
                true
            }
            _ => false,
        }
    }

    /// `-cancel`. Returns whether it stopped a live connection. Cancelling a
    /// finished connection is a no-op; cancelling an unstarted one leaves it
    /// cancelled so a later `-start` cannot begin.
    pub fn cancel(&mut self) -> bool {
        match self.state {
            LoadState::Idle | LoadState::Loading => {
                self.state = LoadState::Cancelled;
                true
            }
            _ => false,
        }
    }

    /// The transfer completed (the transport reports back; nothing calls this
    /// while the HTTP engine is not wired in).
    pub fn finish(&mut self) -> bool {
        if self.state != LoadState::Loading {
            return false;
        }
        self.state = LoadState::Finished;
        true
    }

    /// `-currentRequest`: identical to the original until a redirect happens.
    /// Redirects are not modelled, so this is the original request.
    pub fn current_request(&self) -> u64 {
        self.request
    }

    /// Documented behaviour: after cancellation the delegate receives no
    /// further messages; a finished connection sends nothing more either.
    pub fn delivers_delegate_messages(&self) -> bool {
        self.state == LoadState::Loading
    }
}

/// Connection objects, keyed by guest object id.
#[derive(Default)]
pub struct Registry {
    connections: HashMap<u64, Connection>,
}

impl Registry {
    pub fn connection(&mut self, id: u64) -> Option<&mut Connection> {
        self.connections.get_mut(&id)
    }

    pub fn get(&self, id: u64) -> Option<&Connection> {
        self.connections.get(&id)
    }

    /// Attach a freshly built connection to its object id. Re-initialising an
    /// object replaces the previous record, as `-init` does.
    pub fn insert(&mut self, id: u64, connection: Connection) -> bool {
        if id == 0 {
            return false;
        }
        self.connections.insert(id, connection);
        true
    }

    pub fn remove(&mut self, id: u64) -> bool {
        self.connections.remove(&id).is_some()
    }

    pub fn len(&self) -> usize {
        self.connections.len()
    }

    pub fn clear(&mut self) {
        self.connections.clear();
    }
}

/// One unsupported selector, with the counters used to rank it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MissingEntry {
    pub selector: String,
    pub calls: u64,
    pub main_thread_calls: u64,
    pub first_call_site: u64,
}

impl MissingEntry {
    /// Main-thread hits weigh more: they stall startup or the UI thread.
    pub fn impact(&self) -> u64 {
        self.calls + self.main_thread_calls * 4
    }
}

/// Deduplicated, impact-ranked record of unsupported selectors.
#[derive(Default)]
pub struct MissingLog {
    entries: Vec<MissingEntry>,
}

impl MissingLog {
    /// Record one hit; returns a log line the first time a selector is seen.
    pub fn record(&mut self, selector: &str, on_main: bool, call_site: u64) -> Option<String> {
        if let Some(entry) = self.entries.iter_mut().find(|e| e.selector == selector) {
            entry.calls += 1;
            if on_main {
                entry.main_thread_calls += 1;
            }
            return None;
        }
        if self.entries.len() >= MAX_MISSING_ENTRIES {
            return None;
        }
        self.entries.push(MissingEntry {
            selector: selector.to_string(),
            calls: 1,
            main_thread_calls: u64::from(on_main),
            first_call_site: call_site,
        });
        let ranked = self.ranked();
        let rank = ranked.iter().position(|e| e.selector == selector)? + 1;
        let entry = ranked[rank - 1];
        Some(format!(
            "missing API ranked #{rank}/{} [sel] NSURLConnection {selector} calls={} impact={} main={} first_site={call_site:#x}",
            ranked.len(),
            entry.calls,
            entry.impact(),
            entry.main_thread_calls
        ))
    }

    pub fn ranked(&self) -> Vec<&MissingEntry> {
        let mut v: Vec<&MissingEntry> = self.entries.iter().collect();
        v.sort_by(|a, b| {
            b.impact()
                .cmp(&a.impact())
                .then(b.calls.cmp(&a.calls))
                .then(a.selector.cmp(&b.selector))
        });
        v
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connection_with_request_delegate_starts_loading() {
        // +connectionWithRequest:delegate: is a started connection.
        let mut c = Connection::new(0x100, 0x200, true);
        assert_eq!(c.state(), LoadState::Loading);
        assert!(c.start_immediately());
        assert_eq!(c.request(), 0x100);
        assert_eq!(c.delegate(), 0x200);
        assert!(c.delivers_delegate_messages(), "a live connection is heard");
        assert!(!c.start(), "already loading");
    }

    #[test]
    fn init_with_start_immediately_no_stays_idle_until_started() {
        let mut c = Connection::new(0x100, 0x200, false);
        assert_eq!(c.state(), LoadState::Idle);
        assert!(!c.delivers_delegate_messages());
        assert!(c.start());
        assert_eq!(c.state(), LoadState::Loading);
        assert!(c.delivers_delegate_messages());
    }

    #[test]
    fn start_is_ignored_after_cancel_and_after_finish() {
        let mut cancelled = Connection::new(1, 2, false);
        assert!(cancelled.cancel());
        assert_eq!(cancelled.state(), LoadState::Cancelled);
        assert!(!cancelled.start(), "a cancelled connection cannot start");
        assert!(!cancelled.cancel(), "already cancelled");

        let mut finished = Connection::new(1, 2, true);
        assert!(finished.finish());
        assert_eq!(finished.state(), LoadState::Finished);
        assert!(!finished.start(), "a finished connection cannot restart");
        assert!(
            !finished.finish(),
            "finish only completes a loading transfer"
        );
    }

    #[test]
    fn cancel_stops_delegate_delivery_and_finish_does_too() {
        let mut c = Connection::new(1, 2, true);
        assert!(c.delivers_delegate_messages());
        assert!(c.cancel());
        assert!(!c.delivers_delegate_messages(), "no messages after cancel");
        assert!(!c.finish(), "a cancelled transfer cannot finish");

        let mut done = Connection::new(1, 2, true);
        assert!(done.finish());
        assert!(!done.delivers_delegate_messages());
        assert!(
            !done.cancel(),
            "cancelling a finished connection is a no-op"
        );
    }

    #[test]
    fn current_request_matches_the_original_until_a_redirect() {
        let c = Connection::new(0xabcd, 0xef, true);
        assert_eq!(c.current_request(), 0xabcd);
        assert_eq!(c.current_request(), c.request());
    }

    #[test]
    fn registry_tracks_connections_per_object_and_replaces_on_reinit() {
        let mut reg = Registry::default();
        assert!(reg.get(9).is_none());
        assert!(!reg.insert(0, Connection::new(1, 2, true)), "nil object");
        assert!(reg.insert(9, Connection::new(1, 2, false)));
        assert_eq!(reg.len(), 1);
        assert!(reg.insert(9, Connection::new(3, 4, false)));
        assert_eq!(reg.len(), 1, "re-init replaces, does not duplicate");
        let connection = reg.connection(9).expect("live connection");
        assert_eq!(connection.request(), 3);
        assert!(!connection.start_immediately());
        assert!(reg.remove(9));
        assert!(reg.get(9).is_none());
        assert!(!reg.remove(9));
    }

    #[test]
    fn missing_log_ranks_by_impact_and_dedupes() {
        let mut log = MissingLog::default();
        let line = log
            .record("connection-transport", false, 0x40)
            .expect("first sighting logs");
        assert!(line.contains("ranked #1/1"), "{line}");
        assert!(line.contains("[sel] NSURLConnection connection-transport"));
        assert!(log.record("connection-transport", false, 0x50).is_none());
        let line = log
            .record("addBarrierBlock:", true, 0x60)
            .expect("second distinct selector logs");
        assert!(line.contains("ranked #1/2"), "{line}");
        assert_eq!(log.ranked()[0].selector, "addBarrierBlock:");
        assert_eq!(log.ranked()[1].calls, 2);
    }
}
// ---- standalone-core-end ----

use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};

const LOG_LIMIT: usize = 512;
static LOGS: AtomicUsize = AtomicUsize::new(0);

/// Always-on diagnostic for paths that silently do less than the guest asked.
fn log(message: &str) {
    if LOGS.fetch_add(1, Ordering::Relaxed) < LOG_LIMIT {
        eprintln!("[wineglass:foundation-nsurlconnection] {message}");
    }
}

#[derive(Default)]
struct State {
    registry: Registry,
    missing: MissingLog,
}

fn state() -> &'static Mutex<State> {
    static STATE: OnceLock<Mutex<State>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(State::default()))
}

/// Selectors that belong to the generic NSObject surface and must keep falling
/// through to the shared dispatch instead of being reported as missing here.
fn is_object_surface(selector: &str) -> bool {
    matches!(
        selector,
        "retain"
            | "release"
            | "autorelease"
            | "retainCount"
            | "dealloc"
            | "class"
            | "self"
            | "zone"
            | "description"
            | "debugDescription"
            | "hash"
            | "copy"
            | "isEqual:"
            | "isKindOfClass:"
            | "isMemberOfClass:"
            | "respondsToSelector:"
            | "conformsToProtocol:"
            | "performSelector:"
            | "forwardingTargetForSelector:"
    )
}

fn note_missing(selector: &str, a: &StubArgs) -> StubOutcome {
    let line = state()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .missing
        .record(selector, a.on_main_thread, a.call_site);
    if let Some(line) = line {
        log(&line);
    }
    StubOutcome::Return(0)
}

/// A transfer started but this build has no transport for the legacy API, so
/// say so once per selector rather than let a delegate wait in silence.
fn note_transport(selector: &str, a: &StubArgs) {
    let line = state()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .missing
        .record("connection-transport", a.on_main_thread, a.call_site);
    if let Some(line) = line {
        log(&line);
    }
    log(&format!(
        "NSURLConnection [{selector}] accepted a load; no legacy transport is wired, so no delegate callbacks will arrive"
    ));
}

pub(super) fn class_message(
    g: &mut FrameworkState,
    class: &str,
    name: &str,
    a: &StubArgs,
    _mem: &GuestMemory,
) -> Option<StubOutcome> {
    if class != "NSURLConnection" {
        return None;
    }
    match name {
        // Documented: creates the connection and starts loading immediately.
        "connectionWithRequest:delegate:" => {
            let request = a.args[2];
            let delegate = a.args[3];
            let id = g.objc.alloc_object("NSURLConnection");
            let inserted = state()
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .registry
                .insert(id, Connection::new(request, delegate, true));
            if inserted {
                note_transport("connectionWithRequest:delegate:", a);
                return Some(StubOutcome::Return(id));
            }
            Some(StubOutcome::Return(0))
        }
        _ => None,
    }
}

pub(super) fn instance_message(
    g: &mut FrameworkState,
    receiver: u64,
    selector: &str,
    a: &StubArgs,
) -> Option<StubOutcome> {
    if g.objc.object_class(receiver) != Some("NSURLConnection") {
        return None;
    }
    match selector {
        "initWithRequest:delegate:" => {
            // Documented as equivalent to startImmediately:YES.
            let request = a.args[2];
            let delegate = a.args[3];
            let inserted = state()
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .registry
                .insert(receiver, Connection::new(request, delegate, true));
            if inserted {
                note_transport("initWithRequest:delegate:", a);
            }
            Some(StubOutcome::Return(receiver))
        }
        "initWithRequest:delegate:startImmediately:" => {
            let request = a.args[2];
            let delegate = a.args[3];
            let immediately = a.args[4] != 0;
            let inserted = state()
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .registry
                .insert(receiver, Connection::new(request, delegate, immediately));
            if inserted && immediately {
                note_transport("initWithRequest:delegate:startImmediately:", a);
            }
            Some(StubOutcome::Return(receiver))
        }
        "start" => {
            let started = {
                let mut guard = state().lock().unwrap_or_else(|p| p.into_inner());
                guard
                    .registry
                    .connection(receiver)
                    .map(Connection::start)
                    .unwrap_or(false)
            };
            if started {
                note_transport("start", a);
            }
            Some(StubOutcome::Return(0))
        }
        "cancel" => {
            let mut guard = state().lock().unwrap_or_else(|p| p.into_inner());
            if let Some(connection) = guard.registry.connection(receiver) {
                connection.cancel();
            }
            Some(StubOutcome::Return(0))
        }
        "originalRequest" | "currentRequest" => {
            let request = {
                let mut guard = state().lock().unwrap_or_else(|p| p.into_inner());
                guard
                    .registry
                    .connection(receiver)
                    .map(|c| {
                        if selector == "originalRequest" {
                            c.request()
                        } else {
                            c.current_request()
                        }
                    })
                    .unwrap_or(0)
            };
            Some(StubOutcome::Return(request))
        }
        "delegate" => {
            let delegate = {
                let guard = state().lock().unwrap_or_else(|p| p.into_inner());
                guard
                    .registry
                    .get(receiver)
                    .map(Connection::delegate)
                    .unwrap_or(0)
            };
            Some(StubOutcome::Return(delegate))
        }
        other if is_object_surface(other) => None,
        other => Some(note_missing(other, a)),
    }
}
