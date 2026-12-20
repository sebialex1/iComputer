//! `NSCondition` semantics for guest games.
//!
//! Covered call set (the whole documented `-[NSCondition ...]` surface):
//! `-lock`, `-unlock`, `-wait`, `-waitUntilDate:`, `-signal`, `-broadcast`,
//! `-name`, `-setName:`.
//!
//! Semantics are taken from public Apple documentation, not from any binary:
//!
//! * `NSCondition` is both a mutex and a checkpoint, with POSIX-condition
//!   semantics. `-lock` acquires the mutex and blocks while another thread
//!   holds it; `-unlock` releases it.
//! * `-wait` must be called with the mutex held. The condition object releases
//!   the mutex, blocks the thread until `-signal`/`-broadcast`, then reacquires
//!   the mutex before returning, so the caller still holds it afterwards.
//! * `-waitUntilDate:` is `-wait` with a deadline and returns YES when
//!   signalled, NO when the time limit was reached first.
//! * `-signal` wakes one waiter and `-broadcast` wakes all; with no thread
//!   waiting, both do nothing (the wake is not remembered).
//! * `-name`/`-setName:` store a debug name; the default is `nil`.
//!
//! What this runtime can honour, and why the rest is modelled the way it is:
//!
//! Guest threads here are cooperative CPU contexts inside `wineglass-runtime`,
//! scheduled in 2048-instruction slices. A framework-layer message handler can
//! neither park the calling context nor yield to the scheduler, so no call made
//! from here can block. That is a hard boundary of this crate, not a choice.
//!
//! * Locking is fully modelled with ownership: the uncontended acquire and the
//!   matching release are exact. A contended acquire cannot be granted without
//!   blocking, so it is *not* granted (the documented postcondition "the mutex
//!   is held on return" is not claimed) and it is recorded as an unsupported
//!   path. Re-locking a mutex the caller already owns is a documented deadlock
//!   for a non-recursive mutex, so the state is left untouched and recorded.
//!   `-unlock` from a thread that does not own the mutex is a documented
//!   programming error; it is ignored and recorded instead of corrupting the
//!   owner.
//! * `-wait` returns without blocking. Apple documents that condition locks
//!   may return with a spurious success without being signalled, and requires
//!   guests to re-test a predicate in a loop for exactly that reason, so a
//!   return with the mutex still held is within the documented contract. It is
//!   still a real gap (the thread is not suspended), so every such call is
//!   recorded as an unsupported path. Because the guest keeps running, a
//!   predicate loop makes progress instead of deadlocking, at the cost of
//!   spinning until another guest thread runs and sets the predicate.
//! * `-waitUntilDate:` cannot claim a signal it never received, so it reports
//!   the documented timeout result NO and records the same gap.
//! * `-signal`/`-broadcast` never find a waiter here (no thread can be parked
//!   inside a wait), which matches the documented "does nothing" case; they are
//!   counted so the behaviour is visible rather than assumed.
//!
//! Known limitation, stated so it is not mistaken for measured behaviour: the
//! framework dispatch layer exposes only `on_main_thread`, so thread identity is
//! modelled as main vs. worker. Two different worker guest threads are
//! indistinguishable here and are treated as the same owner.
//!
//! The module deliberately has no crate dependencies: it is a pure state machine
//! over `(receiver, selector, argument)` so its unit tests run on their own
//! until the orchestrator applies the integration snippet in
//! `docs/android-port-handoff/agents/T037.md`.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

/// The class this module models. Selectors are only answered for this class so
/// unrelated objects never gain condition behaviour by accident.
pub(super) const CLASS: &str = "NSCondition";

/// Upper bound on tracked condition objects. A guest that allocated more would
/// be leaking conditions far faster than any real game does; the cap keeps
/// memory bounded and is reported once instead of silently growing.
const MAX_CONDITIONS: usize = 4096;

/// Guest thread identity as visible at the framework dispatch layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ThreadKey {
    Main,
    Worker,
}

impl ThreadKey {
    fn from_args(on_main_thread: bool) -> Self {
        if on_main_thread {
            Self::Main
        } else {
            Self::Worker
        }
    }
}

/// Outcome of a locking call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Acquire {
    /// The mutex was free: the caller now owns it.
    Acquired,
    /// The caller already owns it. `NSCondition` is not recursive, so this is
    /// the documented deadlock case and nothing was changed.
    Reentered,
    /// Another thread holds it. Nothing was changed and nothing was granted.
    Contended,
    /// The condition table is full, so this object is not tracked at all.
    Untracked,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Release {
    /// The caller owned the mutex; it is now free.
    Released,
    /// The caller did not own the mutex (documented programming error).
    NotOwned,
    /// Object is untracked (table was full).
    Untracked,
}

#[derive(Debug, Clone, Copy, Default)]
struct Entry {
    /// The guest thread holding the mutex; `None` when unlocked.
    owner: Option<ThreadKey>,
    /// Guest string object passed to `-setName:`; 0 is `nil`.
    name: u64,
    /// `-wait`/`-waitUntilDate:` calls answered without suspending the thread.
    unbounded_waits: u64,
    /// `-signal`/`-broadcast` calls that found no waiter (documented no-op).
    lost_wakes: u64,
}

#[derive(Debug)]
struct Registry {
    conditions: HashMap<u64, Entry>,
}

impl Registry {
    fn new() -> Self {
        Self {
            conditions: HashMap::new(),
        }
    }

    fn entry(&mut self, receiver: u64) -> Option<&mut Entry> {
        if !self.conditions.contains_key(&receiver) {
            if self.conditions.len() >= MAX_CONDITIONS {
                return None;
            }
            self.conditions.insert(receiver, Entry::default());
        }
        self.conditions.get_mut(&receiver)
    }

    fn lock(&mut self, receiver: u64, key: ThreadKey) -> Acquire {
        let Some(entry) = self.entry(receiver) else {
            return Acquire::Untracked;
        };
        match entry.owner {
            None => {
                entry.owner = Some(key);
                Acquire::Acquired
            }
            Some(owner) if owner == key => Acquire::Reentered,
            Some(_) => Acquire::Contended,
        }
    }

    fn unlock(&mut self, receiver: u64, key: ThreadKey) -> Release {
        let Some(entry) = self.entry(receiver) else {
            return Release::Untracked;
        };
        match entry.owner {
            Some(owner) if owner == key => {
                entry.owner = None;
                Release::Released
            }
            _ => Release::NotOwned,
        }
    }

    fn owner(&self, receiver: u64) -> Option<ThreadKey> {
        self.conditions.get(&receiver).and_then(|e| e.owner)
    }

    /// Record one wait that could not suspend the calling thread. Returns
    /// whether the caller held the mutex, so the caller can tell an owned wait
    /// (documented spurious wakeup) from a wait without the mutex (documented
    /// violation).
    fn note_wait(&mut self, receiver: u64, key: ThreadKey) -> Option<bool> {
        let entry = self.entry(receiver)?;
        let owned = entry.owner == Some(key);
        entry.unbounded_waits += 1;
        Some(owned)
    }

    fn note_wake(&mut self, receiver: u64) -> Option<()> {
        self.entry(receiver).map(|entry| {
            entry.lost_wakes += 1;
        })
    }

    fn set_name(&mut self, receiver: u64, name: u64) -> bool {
        match self.entry(receiver) {
            Some(entry) => {
                entry.name = name;
                true
            }
            None => false,
        }
    }

    /// The stored debug name, creating the entry if this is the first message
    /// on the receiver. `None` only when the table is full.
    fn name(&mut self, receiver: u64) -> Option<u64> {
        self.entry(receiver).map(|entry| entry.name)
    }
}

fn registry() -> &'static Mutex<Registry> {
    static REGISTRY: OnceLock<Mutex<Registry>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(Registry::new()))
}

fn with_registry<R>(f: impl FnOnce(&mut Registry) -> R) -> R {
    let mut guard = registry()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    f(&mut guard)
}

/// Drop all condition state. Called when a new guest session starts so
/// condition objects from a previous guest cannot leak into the next one
/// through recycled object addresses.
pub(super) fn reset() {
    let mut guard = registry()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *guard = Registry::new();
}

// ---------------------------------------------------------------------------
// Ranked missing-API accounting
// ---------------------------------------------------------------------------

/// One unimplemented path, counted the same way as `wineglass_objc::missing`
/// so the line ranks consistently with the rest of the runtime: every call
/// counts once, main-thread calls count four extra (they can stall the UI), and
/// calls whose result the guest may consume count one extra.
#[derive(Debug, Clone, Copy, Default)]
struct MissingRow {
    calls: u64,
    main_calls: u64,
    unknown_returns: u64,
    first_site: u64,
}

impl MissingRow {
    fn impact(&self) -> u64 {
        self.calls + self.main_calls * 4 + self.unknown_returns
    }
}

#[derive(Debug, Default)]
struct MissingLog {
    rows: HashMap<String, MissingRow>,
}

impl MissingLog {
    /// Record one hit; returns the ranked line to log when this path is seen
    /// for the first time, and `None` afterwards so the log stays bounded.
    /// `returns_value` is false for `void` selectors, so they never claim a
    /// consumed-return risk they do not have.
    fn record(
        &mut self,
        name: String,
        main: bool,
        returns_value: bool,
        site: u64,
        reason: &str,
    ) -> Option<String> {
        let first = !self.rows.contains_key(&name);
        let row = self.rows.entry(name.clone()).or_insert(MissingRow {
            first_site: site,
            ..MissingRow::default()
        });
        row.calls += 1;
        if main {
            row.main_calls += 1;
        }
        if returns_value {
            row.unknown_returns += 1;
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
            "[wineglass:missing-api] #{} [-sel] {} impact={} calls={} main={} ret_unknown={} first_site=0x{:x} reason=\"{}\"",
            position + 1,
            name,
            row.impact(),
            row.calls,
            row.main_calls,
            row.unknown_returns,
            row.first_site,
            reason
        ))
    }
}

#[cfg(test)]
#[derive(Debug, Default)]
struct MissingProbe {
    lines: Vec<String>,
}

#[cfg(test)]
fn missing_probe() -> &'static Mutex<MissingProbe> {
    static PROBE: OnceLock<Mutex<MissingProbe>> = OnceLock::new();
    PROBE.get_or_init(|| Mutex::new(MissingProbe::default()))
}

/// Count of ranked missing-API lines emitted, for tests.
#[cfg(test)]
fn missing_emitted() -> usize {
    missing_probe()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .lines
        .len()
}

/// Every ranked missing-API line emitted so far, for tests whose path may
/// have been recorded first by another test sharing this process.
#[cfg(test)]
fn missing_lines() -> Vec<String> {
    missing_probe()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .lines
        .clone()
}

fn missing_log() -> &'static Mutex<MissingLog> {
    static LOG: OnceLock<Mutex<MissingLog>> = OnceLock::new();
    LOG.get_or_init(|| Mutex::new(MissingLog::default()))
}

/// Recorded hit count for one path, for tests.
#[cfg(test)]
fn missing_calls(name: &str) -> u64 {
    missing_log()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .rows
        .get(name)
        .map_or(0, |row| row.calls)
}

fn missing_api(name: String, main: bool, returns_value: bool, site: u64, reason: &str) {
    let log = missing_log();
    let mut log = log.lock().unwrap_or_else(|p| p.into_inner());
    let Some(line) = log.record(name, main, returns_value, site, reason) else {
        return;
    };
    eprintln!("{line}");
    #[cfg(test)]
    {
        let mut probe = missing_probe().lock().unwrap_or_else(|p| p.into_inner());
        probe.lines.push(line);
    }
}

/// Counter for the once-per-session "condition table full" report.
fn report_overflow() {
    static REPORTED: OnceLock<Mutex<bool>> = OnceLock::new();
    let flag = REPORTED.get_or_init(|| Mutex::new(false));
    let mut flag = flag.lock().unwrap_or_else(|p| p.into_inner());
    if !*flag {
        *flag = true;
        eprintln!(
            "[wineglass:missing-api] #1 [-sel] NSCondition tracking impact=1 calls=1 main=0 ret_unknown=0 first_site=0x0 reason=\"condition table full at {MAX_CONDITIONS} objects; further conditions run untracked\""
        );
    }
}

// ---------------------------------------------------------------------------
// Dispatch
// ---------------------------------------------------------------------------

/// Answer an instance message for `class == "NSCondition"`.
///
/// `arg2` is the first Objective-C argument (`x2`): the date for
/// `-waitUntilDate:` and the object for `-setName:`. Returns the value for
/// `x0`, or `None` when this class/selector is not one this module answers so
/// the caller keeps its normal fallback.
pub(super) fn instance_message(
    class: &str,
    receiver: u64,
    selector: &str,
    arg2: u64,
    on_main_thread: bool,
    call_site: u64,
) -> Option<u64> {
    if class != CLASS || receiver == 0 {
        return None;
    }
    let key = ThreadKey::from_args(on_main_thread);
    match selector {
        // -lock: acquire the mutex. The uncontended case is exact.
        "lock" => {
            match with_registry(|r| r.lock(receiver, key)) {
                Acquire::Acquired => {}
                Acquire::Reentered => missing_api(
                    format!("{CLASS} -lock (re-entrant)"),
                    on_main_thread,
                    false,
                    call_site,
                    "mutex already owned by this thread; a non-recursive NSCondition deadlocks here, so the acquire is not repeated",
                ),
                Acquire::Contended => missing_api(
                    format!("{CLASS} -lock (contended)"),
                    on_main_thread,
                    false,
                    call_site,
                    "held by another guest thread; blocking acquire unsupported, mutex not granted",
                ),
                Acquire::Untracked => report_overflow(),
            }
            Some(0)
        }
        // -unlock: release the mutex the calling thread owns.
        "unlock" => {
            match with_registry(|r| r.unlock(receiver, key)) {
                Release::Released => {}
                Release::NotOwned => missing_api(
                    format!("{CLASS} -unlock"),
                    on_main_thread,
                    false,
                    call_site,
                    "unlock from a thread that does not own the mutex; documented programming error, ignored",
                ),
                Release::Untracked => report_overflow(),
            }
            Some(0)
        }
        // -wait: release the mutex, block until signalled, reacquire, return.
        // The release/reacquire pair cancels out, so returning entries the
        // caller with the mutex held exactly as it entered; the block is the
        // part this layer cannot perform, and Apple documents that a condition
        // may return spuriously, which is what makes this reachable at all.
        "wait" => {
            let owned = match with_registry(|r| r.note_wait(receiver, key)) {
                Some(owned) => owned,
                None => {
                    report_overflow();
                    return Some(0);
                }
            };
            if owned {
                missing_api(
                    format!("{CLASS} -wait"),
                    on_main_thread,
                    false,
                    call_site,
                    "no way to park a guest thread from this layer; returned as a documented spurious wakeup with the mutex still held",
                );
            } else {
                missing_api(
                    format!("{CLASS} -wait (no lock held)"),
                    on_main_thread,
                    false,
                    call_site,
                    "called without holding the mutex; documented as a requirement, returned without blocking",
                );
            }
            Some(0)
        }
        // -waitUntilDate: only a real signal makes this YES. No waiter can ever
        // observe a signal here, so the honest answer is the documented timeout.
        "waitUntilDate:" => {
            let owned = match with_registry(|r| r.note_wait(receiver, key)) {
                Some(owned) => owned,
                None => {
                    report_overflow();
                    return Some(0);
                }
            };
            let name = if owned {
                format!("{CLASS} -waitUntilDate:")
            } else {
                format!("{CLASS} -waitUntilDate: (no lock held)")
            };
            missing_api(
                name,
                on_main_thread,
                true,
                call_site,
                "no signal can reach a wait that is never suspended; returned NO, the documented time-limit result",
            );
            Some(0)
        }
        // -signal / -broadcast: wake waiters. No thread can be parked in a wait
        // here, so this is the documented "does nothing" case, not a gap.
        "signal" | "broadcast" => {
            if with_registry(|r| r.note_wake(receiver)).is_none() {
                report_overflow();
            }
            Some(0)
        }
        // -setName: stores the debug name object. The layer has no string
        // allocator, so the caller's object is kept rather than copied; that
        // only changes pointer identity, never the text a guest reads back.
        "setName:" => {
            if !with_registry(|r| r.set_name(receiver, arg2)) {
                report_overflow();
            }
            Some(0)
        }
        // -name: the stored debug name, nil when never set.
        "name" => match with_registry(|r| r.name(receiver)) {
            Some(name) => Some(name),
            None => {
                report_overflow();
                Some(0)
            }
        },
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Each test uses its own receiver ids so the shared registry and the
    // shared missing-API log cannot couple tests running in parallel.
    const COND_A: u64 = 0x2000_0100;
    const COND_B: u64 = 0x2000_0200;
    const COND_C: u64 = 0x2000_0300;
    const COND_D: u64 = 0x2000_0400;
    const COND_E: u64 = 0x2000_0500;
    const COND_F: u64 = 0x2000_0600;
    const COND_G: u64 = 0x2000_0700;
    const COND_H: u64 = 0x2000_0800;

    /// The condition registry and the missing-API log are process-wide, so
    /// tests take this guard to keep their counters and resets independent.
    fn test_guard() -> std::sync::MutexGuard<'static, ()> {
        static GUARD: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
        GUARD
            .get_or_init(|| std::sync::Mutex::new(()))
            .lock()
            .unwrap_or_else(|p| p.into_inner())
    }

    fn call(receiver: u64, sel: &str, arg2: u64, main: bool) -> Option<u64> {
        instance_message(CLASS, receiver, sel, arg2, main, 0x401000)
    }

    fn owner(receiver: u64) -> Option<ThreadKey> {
        with_registry(|r| r.owner(receiver))
    }

    #[test]
    fn lock_acquires_once_and_is_not_recursive() {
        let _guard = test_guard();
        assert_eq!(call(COND_A, "lock", 0, true), Some(0));
        assert_eq!(owner(COND_A), Some(ThreadKey::Main));
        // Same thread locking again is the documented deadlock for a
        // non-recursive mutex: nothing is granted and nothing changes.
        let before = missing_calls("NSCondition -lock (re-entrant)");
        assert_eq!(call(COND_A, "lock", 0, true), Some(0));
        assert_eq!(owner(COND_A), Some(ThreadKey::Main));
        assert_eq!(missing_calls("NSCondition -lock (re-entrant)"), before + 1);
        // A different guest thread must not be granted the held mutex.
        assert_eq!(call(COND_A, "lock", 0, false), Some(0));
        assert_eq!(owner(COND_A), Some(ThreadKey::Main));
        assert!(missing_calls("NSCondition -lock (contended)") >= 1);
    }

    #[test]
    fn unlock_releases_only_for_the_owner() {
        let _guard = test_guard();
        assert_eq!(call(COND_B, "lock", 0, true), Some(0));
        // A worker thread cannot release the main thread's mutex.
        let before = missing_calls("NSCondition -unlock");
        assert_eq!(call(COND_B, "unlock", 0, false), Some(0));
        assert_eq!(owner(COND_B), Some(ThreadKey::Main));
        assert_eq!(missing_calls("NSCondition -unlock"), before + 1);
        // The owner can, and then the mutex is free for another thread.
        assert_eq!(call(COND_B, "unlock", 0, true), Some(0));
        assert_eq!(owner(COND_B), None);
        assert_eq!(call(COND_B, "lock", 0, false), Some(0));
        assert_eq!(owner(COND_B), Some(ThreadKey::Worker));
        // Unlocking an already unlocked condition is a documented error.
        assert_eq!(call(COND_B, "unlock", 0, false), Some(0));
        assert_eq!(call(COND_B, "unlock", 0, false), Some(0));
        assert_eq!(owner(COND_B), None);
        assert_eq!(missing_calls("NSCondition -unlock"), before + 2);
    }

    #[test]
    fn wait_returns_as_a_spurious_wakeup_and_keeps_the_mutex_held() {
        let _guard = test_guard();
        assert_eq!(call(COND_C, "lock", 0, true), Some(0));
        assert_eq!(call(COND_C, "wait", 0, true), Some(0));
        assert_eq!(
            owner(COND_C),
            Some(ThreadKey::Main),
            "wait must leave the mutex held by the caller"
        );
        let state = with_registry(|r| r.conditions[&COND_C]);
        assert_eq!(state.unbounded_waits, 1);
        assert!(missing_calls("NSCondition -wait") >= 1);
        // Without the mutex the documented requirement is violated; that is a
        // separate, distinguishable record.
        let before = missing_calls("NSCondition -wait (no lock held)");
        assert_eq!(call(COND_C, "unlock", 0, true), Some(0));
        assert_eq!(call(COND_C, "wait", 0, true), Some(0));
        assert_eq!(
            missing_calls("NSCondition -wait (no lock held)"),
            before + 1
        );
        assert_eq!(owner(COND_C), None);
        assert!(missing_calls("NSCondition -wait") >= 1);
    }

    #[test]
    fn wait_until_date_reports_timeout_and_never_claims_a_signal() {
        let _guard = test_guard();
        assert_eq!(call(COND_D, "lock", 0, true), Some(0));
        // A signal with no waiter is documented to do nothing, so the later
        // timed wait must report the time limit, not a signal.
        assert_eq!(call(COND_D, "signal", 0, true), Some(0));
        assert_eq!(call(COND_D, "waitUntilDate:", 0x9000, true), Some(0));
        assert_eq!(owner(COND_D), Some(ThreadKey::Main));
        let state = with_registry(|r| r.conditions[&COND_D]);
        assert_eq!(state.unbounded_waits, 1);
        assert_eq!(state.lost_wakes, 1);
        assert!(missing_calls("NSCondition -waitUntilDate:") >= 1);
        // Without the mutex the call is still answered NO, and recorded apart.
        assert_eq!(call(COND_D, "unlock", 0, true), Some(0));
        let before = missing_calls("NSCondition -waitUntilDate: (no lock held)");
        assert_eq!(call(COND_D, "waitUntilDate:", 0x9000, true), Some(0));
        assert_eq!(
            missing_calls("NSCondition -waitUntilDate: (no lock held)"),
            before + 1
        );
    }

    #[test]
    fn signal_and_broadcast_are_documented_noops_without_waiters() {
        let _guard = test_guard();
        assert_eq!(call(COND_E, "lock", 0, true), Some(0));
        assert_eq!(call(COND_E, "signal", 0, true), Some(0));
        assert_eq!(call(COND_E, "broadcast", 0, true), Some(0));
        let state = with_registry(|r| r.conditions[&COND_E]);
        assert_eq!(state.lost_wakes, 2);
        assert_eq!(
            owner(COND_E),
            Some(ThreadKey::Main),
            "waking waiters must not touch the mutex"
        );
        // These are fully supported no-ops, so they must not be reported as
        // missing API paths.
        assert_eq!(missing_calls("NSCondition -signal"), 0);
        assert_eq!(missing_calls("NSCondition -broadcast"), 0);
    }

    #[test]
    fn name_defaults_to_nil_and_round_trips_the_stored_object() {
        let _guard = test_guard();
        assert_eq!(call(COND_F, "name", 0, true), Some(0));
        // Reading a name must track the object rather than look like a full
        // table, which is the only path that reports overflow.
        assert!(with_registry(|r| r.conditions.contains_key(&COND_F)));
        assert_eq!(call(COND_F, "setName:", 0xdead_beef, true), Some(0));
        assert_eq!(call(COND_F, "name", 0, true), Some(0xdead_beef));
        // Setting nil clears it again.
        assert_eq!(call(COND_F, "setName:", 0, true), Some(0));
        assert_eq!(call(COND_F, "name", 0, true), Some(0));
        // Naming a condition does not touch ownership.
        assert_eq!(owner(COND_F), None);
    }

    #[test]
    fn unknown_class_and_selector_fall_through() {
        let _guard = test_guard();
        assert_eq!(
            instance_message("NSLock", 0x2000_0900, "lock", 0, true, 0),
            None
        );
        assert_eq!(call(COND_G, "tryLock", 0, true), None);
        assert_eq!(call(COND_G, "waitUntilDate", 0, true), None);
        assert_eq!(call(0, "lock", 0, true), None);
    }

    /// Mirrors the `objc_msgSend` instance chain in `lib.rs`: a hooked module
    /// answers first, and its `None` keeps the existing generic fallback, which
    /// for this simulation returns the receiver (the real one returns 0 or the
    /// receiver depending on the selector).
    fn dispatch_like_lib(receiver: u64, class: &str, sel: &str, arg2: u64) -> u64 {
        if let Some(value) = instance_message(class, receiver, sel, arg2, true, 0x401000) {
            return value;
        }
        receiver
    }

    #[test]
    fn dispatch_hook_answers_nscondition_and_leaves_everything_else_alone() {
        let _guard = test_guard();
        let other = 0x2000_0a00;
        // Unrelated classes and selectors keep the generic fallback result.
        assert_eq!(
            dispatch_like_lib(other, "NSObject", "description", 0),
            other
        );
        assert_eq!(dispatch_like_lib(other, "NSLock", "lock", 0), other);
        assert_eq!(dispatch_like_lib(other, CLASS, "tryLock", 0), other);
        // NSCondition selectors are answered by this module, never the fallback.
        assert_eq!(dispatch_like_lib(other, CLASS, "lock", 0), 0);
        assert_eq!(dispatch_like_lib(other, CLASS, "unlock", 0), 0);
        assert_eq!(dispatch_like_lib(other, CLASS, "signal", 0), 0);
        assert_eq!(dispatch_like_lib(other, CLASS, "broadcast", 0), 0);
        assert_eq!(dispatch_like_lib(other, CLASS, "wait", 0), 0);
        assert_eq!(dispatch_like_lib(other, CLASS, "waitUntilDate:", 0x9000), 0);
        assert_eq!(dispatch_like_lib(other, CLASS, "setName:", 0x1234), 0);
        assert_eq!(dispatch_like_lib(other, CLASS, "name", 0), 0x1234);
    }

    #[test]
    fn ranked_missing_api_line_names_the_selector_and_its_reason() {
        let _guard = test_guard();
        // Whichever test records this path first emits the single ranked line
        // for it; the format is what has to hold, not which test saw it first.
        assert_eq!(call(COND_H, "lock", 0, true), Some(0));
        let before_calls = missing_calls("NSCondition -lock (contended)");
        assert_eq!(call(COND_H, "lock", 0, false), Some(0));
        let line = missing_lines()
            .into_iter()
            .find(|line| line.contains("NSCondition -lock (contended)"))
            .expect("a ranked line for the contended acquire");
        assert!(line.starts_with("[wineglass:missing-api] #"), "{line}");
        assert!(
            line.contains("[-sel] NSCondition -lock (contended)"),
            "{line}"
        );
        assert!(line.contains("impact="), "{line}");
        assert!(line.contains("first_site=0x401000"), "{line}");
        assert!(
            line.contains("reason=\"held by another guest thread"),
            "{line}"
        );
        // Repeat hits update the counters without emitting another line.
        let emitted = missing_emitted();
        assert_eq!(call(COND_H, "lock", 0, false), Some(0));
        assert_eq!(call(COND_H, "lock", 0, false), Some(0));
        assert_eq!(missing_emitted(), emitted);
        assert_eq!(
            missing_calls("NSCondition -lock (contended)"),
            before_calls + 3
        );
    }
}
