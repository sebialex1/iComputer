//! `+[NSThread detachNewThreadSelector:toTarget:withObject:]` for guest games.
//!
//! Documented contract, from Apple's public reference for that class method:
//! it is `+ (void)`, the selector it takes must accept exactly one argument
//! and return nothing, the target and argument are retained for the duration
//! of the detached thread, the thread exits when the selector returns, and the
//! first detach is what makes the process multithreaded
//! (`NSWillBecomeMultiThreaded` is posted at most once, on that first detach
//! or on the first `-start`).
//!
//! What this runtime can honour, and what it cannot:
//!
//! * The call itself is answered immediately with `void`, which is the
//!   documented return. That part is real.
//! * The detached body cannot be *started*. Guest threads are created only
//!   inside `wineglass-runtime` (`Machine::pthread_call` owns stack
//!   allocation and worker registration) and no `StubOutcome` lets a
//!   framework-layer message handler ask for a new guest thread. Running the
//!   body inline would block the caller and change the concurrency the guest
//!   asked for, so it is refused rather than faked, and recorded as one
//!   ranked missing-API line per selector.
//! * Retention of target/argument is not modelled: guest objects in this
//!   runtime live for the session, so there is nothing to release. That is a
//!   property of the object model, not something this module pretends to do.
//! * The "becomes multithreaded exactly once" latch from the documentation is
//!   modelled here so a future `NSWillBecomeMultiThreaded` poster fires once
//!   and only once. The notification itself is not posted (there is no
//!   notification centre implementation); `first_detach()` is the hook a
//!   poster would use.
//!
//! The module has no crate dependencies, so its tests run on their own until
//! the orchestrator applies the integration snippet in
//! `docs/android-port-handoff/agents/T089.md`.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

/// The class this module models.
pub(super) const CLASS: &str = "NSThread";

/// The only documented selector of this family. `...withObject:modes:` and
/// `...withObject:threadPriority:` are not part of `NSThread`'s documented
/// interface and are deliberately not claimed here.
pub(super) const DETACH: &str = "detachNewThreadSelector:toTarget:withObject:";

// ---------------------------------------------------------------------------
// Model
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
struct State {
    /// Set by the first detach (documented: the process becomes multithreaded
    /// at that point, and the notification is posted at most once).
    first_detach_seen: bool,
    /// Total accepted detach requests, for evidence in the log line.
    requests: u64,
}

impl State {
    /// Returns true when this is the first detach, i.e. the one call that the
    /// documentation says makes the process multithreaded.
    fn note_detach(&mut self) -> bool {
        self.requests += 1;
        if self.first_detach_seen {
            false
        } else {
            self.first_detach_seen = true;
            true
        }
    }
}

fn state() -> &'static Mutex<State> {
    static STATE: OnceLock<Mutex<State>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(State::default()))
}

/// Drop the model between guest sessions.
pub(super) fn reset() {
    let mut guard = state().lock().unwrap_or_else(|p| p.into_inner());
    *guard = State::default();
}

/// True exactly once per session: the detach that makes the process
/// multithreaded. A future `NSWillBecomeMultiThreaded` poster calls this.
pub(super) fn first_detach() -> bool {
    let guard = state().lock().unwrap_or_else(|p| p.into_inner());
    !guard.first_detach_seen
}

// ---------------------------------------------------------------------------
// Ranked missing-API accounting
// ---------------------------------------------------------------------------

/// Same weighting as `wineglass_objc::missing`: every call counts once and
/// main-thread calls count four extra, because they can stall startup or the
/// UI. These selectors return `void`, so there is never a consumed-return risk.
#[derive(Debug, Clone, Copy, Default)]
struct MissingRow {
    calls: u64,
    main_calls: u64,
    first_site: u64,
}

impl MissingRow {
    fn impact(&self) -> u64 {
        self.calls + self.main_calls * 4
    }
}

#[derive(Debug, Default)]
struct MissingLog {
    rows: HashMap<String, MissingRow>,
}

impl MissingLog {
    fn record(&mut self, name: String, main: bool, site: u64) -> Option<String> {
        let first = !self.rows.contains_key(&name);
        let row = self.rows.entry(name.clone()).or_insert(MissingRow {
            first_site: site,
            ..MissingRow::default()
        });
        row.calls += 1;
        if main {
            row.main_calls += 1;
        }
        if !first {
            return None;
        }
        let mut ranked: Vec<(&String, &MissingRow)> = self.rows.iter().collect();
        ranked.sort_by(|(an, a), (bn, b)| {
            b.impact()
                .cmp(&a.impact())
                .then(b.calls.cmp(&a.calls))
                .then(an.cmp(bn))
        });
        let (position, (_, row)) = ranked.iter().enumerate().find(|(_, (n, _))| *n == &name)?;
        Some(format!(
            "[wineglass:missing-api] #{} [-sel] {} impact={} calls={} main={} ret_unknown=0 first_site=0x{:x} reason=\"detached thread body cannot be started: guest thread creation is runtime-private (no StubOutcome spawns a guest thread), so the call returns void without running the selector\"",
            position + 1,
            name,
            row.impact(),
            row.calls,
            row.main_calls,
            row.first_site
        ))
    }
}

fn missing_log() -> &'static Mutex<MissingLog> {
    static LOG: OnceLock<Mutex<MissingLog>> = OnceLock::new();
    LOG.get_or_init(|| Mutex::new(MissingLog::default()))
}

#[cfg(test)]
fn missing_calls(name: &str) -> u64 {
    missing_log()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .rows
        .get(name)
        .map_or(0, |row| row.calls)
}

#[cfg(test)]
#[derive(Debug, Default)]
struct Probe {
    emitted: usize,
    last: String,
}

/// Clear the model, the missing-API log and the probe so a test starts from a
/// known state. Tests hold the guard, so no other test is affected.
#[cfg(test)]
fn reset_for_test() {
    reset();
    missing_log()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .rows
        .clear();
    *probe().lock().unwrap_or_else(|p| p.into_inner()) = Probe::default();
}

#[cfg(test)]
fn emitted() -> usize {
    probe().lock().unwrap_or_else(|p| p.into_inner()).emitted
}

#[cfg(test)]
fn probe() -> &'static Mutex<Probe> {
    static PROBE: OnceLock<Mutex<Probe>> = OnceLock::new();
    PROBE.get_or_init(|| Mutex::new(Probe::default()))
}

#[cfg(test)]
fn last_line() -> String {
    probe()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .last
        .clone()
}

fn missing_api(name: String, main: bool, site: u64) {
    let log = missing_log();
    let mut log = log.lock().unwrap_or_else(|p| p.into_inner());
    let Some(line) = log.record(name, main, site) else {
        return;
    };
    eprintln!("{line}");
    #[cfg(test)]
    {
        let mut probe = probe().lock().unwrap_or_else(|p| p.into_inner());
        probe.emitted += 1;
        probe.last = line;
    }
}

// ---------------------------------------------------------------------------
// Dispatch
// ---------------------------------------------------------------------------

/// Answer `+[NSThread detachNewThreadSelector:toTarget:withObject:]`.
///
/// Returns the documented `void` (`Some(0)`) for that exact class/selector
/// pair and `None` for everything else, so the caller's existing fallback
/// keeps handling the rest of `NSThread`. `arg2`/`arg3`/`arg4` are the target,
/// selector and object arguments; they are inspected only to report what was
/// asked for, never to invent execution.
pub(super) fn class_message(
    class: &str,
    selector: &str,
    target: u64,
    selector_arg: u64,
    on_main_thread: bool,
    call_site: u64,
) -> Option<u64> {
    if class != CLASS || selector != DETACH {
        return None;
    }
    let first = {
        let mut guard = state().lock().unwrap_or_else(|p| p.into_inner());
        guard.note_detach()
    };
    if first {
        eprintln!(
            "[wineglass:nsthread] first detach at 0x{call_site:x}: process becomes multithreaded (NSWillBecomeMultiThreaded would post once); body not started"
        );
    }
    // A nil target or selector cannot name a message to send. Nothing is
    // started either way, so this only sharpens the evidence line.
    let what = if target == 0 || selector_arg == 0 {
        format!("{CLASS} {DETACH} (nil target or selector)")
    } else {
        format!("{CLASS} {DETACH}")
    };
    missing_api(what, on_main_thread, call_site);
    Some(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_guard() -> std::sync::MutexGuard<'static, ()> {
        static GUARD: OnceLock<Mutex<()>> = OnceLock::new();
        GUARD
            .get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|p| p.into_inner())
    }

    fn detach(main: bool) -> Option<u64> {
        class_message(CLASS, DETACH, 0x1000, 0x2000, main, 0x401000)
    }

    #[test]
    fn documented_selector_returns_void_and_records_the_gap() {
        let _guard = test_guard();
        reset_for_test();
        let route = format!("{CLASS} {DETACH}");
        // Documented return type is void.
        assert_eq!(detach(true), Some(0));
        assert_eq!(missing_calls(&route), 1);
        let line = last_line();
        assert!(line.contains("NSThread detachNewThreadSelector"), "{line}");
        assert!(line.contains("impact="), "{line}");
        assert!(
            line.contains("guest thread creation is runtime-private"),
            "{line}"
        );
        // Void selector: no consumed-return risk is claimed.
        assert!(line.contains("ret_unknown=0"), "{line}");
    }

    #[test]
    fn repeated_detaches_count_but_log_once() {
        let _guard = test_guard();
        reset_for_test();
        let route = format!("{CLASS} {DETACH}");
        assert_eq!(detach(true), Some(0));
        assert_eq!(emitted(), 1, "first hit logs");
        let logged = last_line();
        assert_eq!(detach(true), Some(0));
        assert_eq!(detach(true), Some(0));
        // Deduplicated: no further lines, but every call is counted.
        assert_eq!(emitted(), 1);
        assert_eq!(last_line(), logged);
        assert_eq!(missing_calls(&route), 3);
    }

    #[test]
    fn nil_target_or_selector_is_reported_separately() {
        let _guard = test_guard();
        reset_for_test();
        let nil_route = format!("{CLASS} {DETACH} (nil target or selector)");
        // Nothing can be sent to a nil target; still void, still recorded.
        assert_eq!(
            class_message(CLASS, DETACH, 0, 0x2000, true, 0x401000),
            Some(0)
        );
        assert_eq!(missing_calls(&nil_route), 1);
        assert!(
            last_line().contains("nil target or selector"),
            "{}",
            last_line()
        );
        // A valid call is a different route, so it does not merge with this one.
        let valid = format!("{CLASS} {DETACH}");
        assert_eq!(detach(true), Some(0));
        assert_eq!(missing_calls(&valid), 1);
    }

    #[test]
    fn only_the_nsthread_detach_selector_is_answered() {
        let _guard = test_guard();
        reset_for_test();
        // Other classes keep their existing handling.
        assert_eq!(
            class_message("NSObject", DETACH, 1, 2, true, 0x401000),
            None
        );
        assert_eq!(class_message("NSLock", DETACH, 1, 2, true, 0x401000), None);
        // Selectors this family does not document are not claimed.
        for other in [
            "detachNewThreadSelector:toTarget:withObject:modes:",
            "detachNewThreadSelector:toTarget:withObject:threadPriority:",
            "start",
            "main",
            "exit",
            "currentThread",
        ] {
            assert_eq!(
                class_message(CLASS, other, 1, 2, true, 0x401000),
                None,
                "{other}"
            );
        }
    }

    #[test]
    fn main_thread_detach_outweighs_worker_detach_in_the_ranking() {
        let _guard = test_guard();
        reset_for_test();
        // Worker call on a fresh log: calls=1, main=0 -> impact 1.
        assert_eq!(detach(false), Some(0));
        let worker_line = last_line();
        assert!(worker_line.contains("#1 "), "{worker_line}");
        assert!(worker_line.contains("impact=1 "), "{worker_line}");
        assert!(worker_line.contains("main=0 "), "{worker_line}");
        // Main-thread call on a distinct route: calls=1, main=1 -> impact 5,
        // so it ranks above the worker route.
        assert_eq!(
            class_message(CLASS, DETACH, 0, 0x2000, true, 0x401000),
            Some(0)
        );
        let main_line = last_line();
        assert!(main_line.contains("#1 "), "{main_line}");
        assert!(main_line.contains("impact=5 "), "{main_line}");
        assert!(main_line.contains("main=1 "), "{main_line}");
    }

    #[test]
    fn first_detach_latch_fires_once_per_session() {
        let _guard = test_guard();
        reset_for_test();
        reset();
        assert!(first_detach(), "a fresh session has not detached yet");
        assert_eq!(detach(true), Some(0));
        assert!(!first_detach(), "the detach just recorded is the first one");
        assert_eq!(detach(true), Some(0));
        assert!(!first_detach(), "later detaches do not re-arm it");
        reset();
        assert!(first_detach(), "reset starts a new session");
    }
}
