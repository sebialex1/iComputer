//! NSRecursiveLock semantics for guest games.
//!
//! Covered call set (the documented `-[NSRecursiveLock ...]` surface):
//! `-lock`, `-unlock`, `-tryLock`, `-lockBeforeDate:`, `-name`, `-setName:`.
//!
//! Semantics implemented from public Apple documentation, not from any
//! binary:
//!
//! * Recursive ownership: the owning thread may call `-lock` repeatedly. Each
//!   `-lock` needs a matching `-unlock`; the lock is only released to other
//!   threads when the recursion depth returns to zero.
//! * `-tryLock` never blocks: `YES` when the lock was acquired (including the
//!   recursive re-acquire by the owner), `NO` when another thread holds it.
//! * `-lockBeforeDate:` is `YES` when the lock is available. When another
//!   thread holds it the caller must *wait*; guest threads in this runtime are
//!   cooperatively scheduled inside `wineglass-runtime`, and a framework-layer
//!   message handler cannot park the caller. So a contended
//!   `-lockBeforeDate:` returns `NO` immediately and records a ranked
//!   missing-API line instead of pretending to have waited.
//! * `-name` / `-setName:` store and return the caller's string object. The
//!   default is `nil`, exactly as documented.
//!
//! Known limitation, stated so it is not mistaken for measured behaviour:
//! the framework dispatch layer exposes only `on_main_thread`, so thread
//! identity is modelled as main vs. worker. Two *different* worker guest
//! threads are indistinguishable here and are treated as the same owner (the
//! nested-acquire, i.e. recursive, case). Mutual exclusion between two worker
//! threads is therefore not enforced; the runtime currently executes guest
//! framework messages for one guest thread at a time, and this is the honest
//! boundary of the model.
//!
//! The module deliberately has no crate dependencies: it is a pure state
//! machine over `(receiver, selector, argument)` so its unit tests run on
//! their own until the orchestrator applies the integration snippet in
//! `docs/android-port-handoff/agents/T039.md`.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

/// The class this module models. Selectors are only answered for this class so
/// unrelated objects never gain lock behaviour by accident.
pub(super) const CLASS: &str = "NSRecursiveLock";

/// Upper bound on tracked lock objects. A guest that allocated more would be
/// leaking locks far faster than any real game does; the cap keeps memory
/// bounded and is reported once instead of silently growing.
const MAX_LOCKS: usize = 4096;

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

/// Outcome of a locking call. `Contended` means another thread holds the lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Acquire {
    /// Lock was free: the caller now owns it at depth 1.
    Acquired,
    /// The caller already owned it: recursion depth increased by one.
    Recursed,
    /// Another thread holds it. Nothing was changed.
    Contended,
    /// The lock table is full, so this object is not tracked at all.
    Untracked,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Release {
    /// Depth dropped to zero; the lock is free.
    Released,
    /// Depth decreased but the caller still owns it.
    Decremented,
    /// The caller did not own the lock (documented as programmer error).
    NotOwned,
    /// Object is untracked (table was full).
    Untracked,
}

#[derive(Debug, Clone, Copy, Default)]
struct Entry {
    owner: Option<ThreadKey>,
    depth: u32,
    /// Guest string object passed to `-setName:`; 0 is `nil`.
    name: u64,
}

#[derive(Debug)]
struct Registry {
    locks: HashMap<u64, Entry>,
}

impl Registry {
    fn new() -> Self {
        Self {
            locks: HashMap::new(),
        }
    }

    fn entry(&mut self, receiver: u64) -> Option<&mut Entry> {
        if !self.locks.contains_key(&receiver) {
            if self.locks.len() >= MAX_LOCKS {
                return None;
            }
            self.locks.insert(receiver, Entry::default());
        }
        self.locks.get_mut(&receiver)
    }

    fn lock(&mut self, receiver: u64, key: ThreadKey) -> Acquire {
        let Some(entry) = self.entry(receiver) else {
            return Acquire::Untracked;
        };
        match entry.owner {
            None => {
                entry.owner = Some(key);
                entry.depth = 1;
                Acquire::Acquired
            }
            Some(owner) if owner == key => match entry.depth.checked_add(1) {
                Some(depth) => {
                    entry.depth = depth;
                    Acquire::Recursed
                }
                // Depth exhaustion cannot happen for a balanced guest; if it
                // does, leave the state untouched rather than wrap around.
                None => Acquire::Contended,
            },
            Some(_) => Acquire::Contended,
        }
    }

    fn unlock(&mut self, receiver: u64, key: ThreadKey) -> Release {
        let Some(entry) = self.entry(receiver) else {
            return Release::Untracked;
        };
        match entry.owner {
            Some(owner) if owner == key => {
                entry.depth -= 1;
                if entry.depth == 0 {
                    entry.owner = None;
                    Release::Released
                } else {
                    Release::Decremented
                }
            }
            _ => Release::NotOwned,
        }
    }

    fn depth(&self, receiver: u64) -> u32 {
        self.locks.get(&receiver).map_or(0, |e| e.depth)
    }

    fn owner(&self, receiver: u64) -> Option<ThreadKey> {
        self.locks.get(&receiver).and_then(|e| e.owner)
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

/// Drop all lock state. Called once when a new guest session starts so lock
/// objects from a previous guest cannot leak into the next one through
/// recycled object addresses.
pub(super) fn reset() {
    let mut guard = registry()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *guard = Registry::new();
}

// ---------------------------------------------------------------------------
// Ranked missing-API accounting
// ---------------------------------------------------------------------------

/// One unimplemented path, counted the same way as
/// `wineglass_objc::missing` so the line ranks consistently with the rest of
/// the runtime: every call counts once, main-thread calls count four extra
/// (they can stall the UI), and calls whose result the guest may consume count
/// one extra.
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
    emitted: usize,
    last: String,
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
        .emitted
}

/// The most recent ranked missing-API line, for tests.
#[cfg(test)]
fn missing_last_line() -> String {
    missing_probe()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .last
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
        probe.emitted += 1;
        probe.last = line;
    }
}

/// Counter for the once-per-session "lock table full" report.
fn report_overflow() {
    static REPORTED: OnceLock<Mutex<bool>> = OnceLock::new();
    let flag = REPORTED.get_or_init(|| Mutex::new(false));
    let mut flag = flag.lock().unwrap_or_else(|p| p.into_inner());
    if !*flag {
        *flag = true;
        eprintln!(
            "[wineglass:missing-api] #1 [-sel] NSRecursiveLock tracking impact=1 calls=1 main=0 ret_unknown=0 first_site=0x0 reason=\"lock table full at {MAX_LOCKS} objects; further locks run untracked\""
        );
    }
}

// ---------------------------------------------------------------------------
// Dispatch
// ---------------------------------------------------------------------------

/// Answer an instance message for `class == "NSRecursiveLock"`.
///
/// `arg2` is the first Objective-C argument (`x2`): the date for
/// `-lockBeforeDate:` and the object for `-setName:`. Returns the value for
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
        // -lock: block until acquired. The uncontended and recursive cases are
        // fully supported; a contended acquire cannot wait from here.
        "lock" => {
            let outcome = with_registry(|r| r.lock(receiver, key));
            match outcome {
                Acquire::Acquired | Acquire::Recursed => Some(0),
                Acquire::Contended => {
                    missing_api(
                        format!("{CLASS} -lock"),
                        on_main_thread,
                        false,
                        call_site,
                        "contended lock; blocking wait unsupported, acquisition not granted",
                    );
                    Some(0)
                }
                Acquire::Untracked => {
                    report_overflow();
                    Some(0)
                }
            }
        }
        // -unlock: release one recursion level held by the calling thread.
        "unlock" => {
            let outcome = with_registry(|r| r.unlock(receiver, key));
            match outcome {
                Release::Released | Release::Decremented => Some(0),
                Release::NotOwned => {
                    missing_api(
                        format!("{CLASS} -unlock"),
                        on_main_thread,
                        false,
                        call_site,
                        "unlock from a thread that does not own the lock; documented as a programming error, ignored",
                    );
                    Some(0)
                }
                Release::Untracked => {
                    report_overflow();
                    Some(0)
                }
            }
        }
        // -tryLock: never blocks. YES when acquired, NO when another thread
        // holds the lock. This is fully implementable, so no missing-API line.
        "tryLock" => {
            let acquired = match with_registry(|r| r.lock(receiver, key)) {
                Acquire::Acquired | Acquire::Recursed => true,
                Acquire::Contended => false,
                Acquire::Untracked => {
                    report_overflow();
                    // Nothing to exclude on: report the documented failure
                    // rather than claiming an untracked lock was taken.
                    false
                }
            };
            Some(u64::from(acquired))
        }
        // -lockBeforeDate: YES when the lock is available now. A contended
        // timed wait is not representable, so it answers NO immediately and
        // records the gap.
        "lockBeforeDate:" => {
            let acquired = match with_registry(|r| r.lock(receiver, key)) {
                Acquire::Acquired | Acquire::Recursed => true,
                Acquire::Contended => {
                    missing_api(
                        format!("{CLASS} -lockBeforeDate:"),
                        on_main_thread,
                        true,
                        call_site,
                        "contended timed wait unsupported; returned NO without waiting",
                    );
                    false
                }
                Acquire::Untracked => {
                    report_overflow();
                    false
                }
            };
            Some(u64::from(acquired))
        }
        // -setName: stores the debug name. Not an ownership operation.
        "setName:" => {
            let tracked = with_registry(|r| {
                if let Some(entry) = r.entry(receiver) {
                    entry.name = arg2;
                    true
                } else {
                    false
                }
            });
            if !tracked {
                report_overflow();
            }
            Some(0)
        }
        // -name: the stored debug name, nil when never set.
        "name" => {
            let name = match with_registry(|r| r.entry(receiver).map(|entry| entry.name)) {
                Some(name) => name,
                None => {
                    report_overflow();
                    0
                }
            };
            Some(name)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Each test uses its own receiver ids so the shared registry and the
    // shared missing-API log cannot couple tests running in parallel.
    const LOCK_A: u64 = 0x1000_0100;
    const LOCK_B: u64 = 0x1000_0200;
    const LOCK_C: u64 = 0x1000_0300;
    const LOCK_D: u64 = 0x1000_0400;
    const LOCK_E: u64 = 0x1000_0500;
    const LOCK_F: u64 = 0x1000_0600;
    const LOCK_G: u64 = 0x1000_0700;
    const LOCK_H: u64 = 0x1000_0800;
    const LOCK_I: u64 = 0x1000_0900;
    const LOCK_J: u64 = 0x1000_0a00;

    /// The lock registry and the missing-API log are process-wide, so tests
    /// take this guard to keep their counters and resets independent.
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

    #[test]
    fn lock_is_recursive_and_unlock_balances_depth() {
        let _guard = test_guard();
        // Same thread may lock repeatedly; the lock only frees at depth zero.
        assert_eq!(call(LOCK_A, "lock", 0, true), Some(0));
        assert_eq!(with_registry(|r| r.depth(LOCK_A)), 1);
        assert_eq!(with_registry(|r| r.owner(LOCK_A)), Some(ThreadKey::Main));
        assert_eq!(call(LOCK_A, "lock", 0, true), Some(0));
        assert_eq!(with_registry(|r| r.depth(LOCK_A)), 2);

        assert_eq!(call(LOCK_A, "unlock", 0, true), Some(0));
        assert_eq!(with_registry(|r| r.depth(LOCK_A)), 1);
        // Still owned: another thread must not be able to take it.
        assert_eq!(call(LOCK_A, "tryLock", 0, false), Some(0));

        assert_eq!(call(LOCK_A, "unlock", 0, true), Some(0));
        assert_eq!(with_registry(|r| r.depth(LOCK_A)), 0);
        assert_eq!(with_registry(|r| r.owner(LOCK_A)), None);
        // Free again, so the worker can acquire it.
        assert_eq!(call(LOCK_A, "tryLock", 0, false), Some(1));
        assert_eq!(call(LOCK_A, "unlock", 0, false), Some(0));
    }

    #[test]
    fn try_lock_reports_contention_without_stealing_or_blocking() {
        let _guard = test_guard();
        assert_eq!(call(LOCK_B, "lock", 0, true), Some(0));
        // Documented: tryLock returns NO rather than blocking.
        assert_eq!(call(LOCK_B, "tryLock", 0, false), Some(0));
        // The owner is unchanged and the depth did not move.
        assert_eq!(with_registry(|r| r.owner(LOCK_B)), Some(ThreadKey::Main));
        assert_eq!(with_registry(|r| r.depth(LOCK_B)), 1);
        // The owner still gets the recursive YES.
        assert_eq!(call(LOCK_B, "tryLock", 0, true), Some(1));
        assert_eq!(with_registry(|r| r.depth(LOCK_B)), 2);
        assert_eq!(call(LOCK_B, "unlock", 0, true), Some(0));
        assert_eq!(call(LOCK_B, "unlock", 0, true), Some(0));
        assert_eq!(call(LOCK_B, "unlock", 0, true), Some(0));
    }

    #[test]
    fn contended_lock_keeps_owner_and_logs_ranked_missing_api() {
        let _guard = test_guard();
        let before = missing_emitted();
        assert_eq!(call(LOCK_C, "lock", 0, true), Some(0));
        // A worker cannot wait, so it proceeds without the lock; the model
        // must not hand ownership over or inflate the depth.
        assert_eq!(call(LOCK_C, "lock", 0, false), Some(0));
        assert_eq!(with_registry(|r| r.owner(LOCK_C)), Some(ThreadKey::Main));
        assert_eq!(with_registry(|r| r.depth(LOCK_C)), 1);
        assert!(
            missing_emitted() > before,
            "expected a ranked missing-API line"
        );
        let line = missing_last_line();
        assert!(line.contains("NSRecursiveLock -lock"), "{line}");
        assert!(line.contains("impact="), "{line}");
        assert!(line.contains("#1") || line.contains("#2"), "{line}");
        // Second hit is deduplicated: no extra line.
        let after_first = missing_emitted();
        assert_eq!(call(LOCK_C, "lock", 0, false), Some(0));
        assert_eq!(missing_emitted(), after_first);
        assert_eq!(call(LOCK_C, "unlock", 0, true), Some(0));
        assert_eq!(with_registry(|r| r.owner(LOCK_C)), None);
    }

    #[test]
    fn unlock_by_non_owner_is_ignored_and_reported() {
        let _guard = test_guard();
        let route = "NSRecursiveLock -unlock";
        let before = missing_calls(route);
        assert_eq!(call(LOCK_D, "lock", 0, true), Some(0));
        assert_eq!(call(LOCK_D, "unlock", 0, false), Some(0));
        // Documented as a programming error: the real owner keeps the lock.
        assert_eq!(with_registry(|r| r.owner(LOCK_D)), Some(ThreadKey::Main));
        assert_eq!(with_registry(|r| r.depth(LOCK_D)), 1);
        assert_eq!(missing_calls(route), before + 1);
        // An unlock on a lock that was never locked is also a no-op.
        assert_eq!(call(LOCK_E, "unlock", 0, true), Some(0));
        assert_eq!(with_registry(|r| r.depth(LOCK_E)), 0);
    }

    #[test]
    fn lock_before_date_answers_immediately_and_reports_the_unwaited_case() {
        let _guard = test_guard();
        // Available: YES with no logging, exactly like the documented call.
        let before = missing_emitted();
        assert_eq!(call(LOCK_F, "lockBeforeDate:", 0xdead_beef, true), Some(1));
        assert_eq!(with_registry(|r| r.owner(LOCK_F)), Some(ThreadKey::Main));
        assert_eq!(missing_emitted(), before);

        // Held by another thread: NO, immediately, with a ranked line saying
        // the wait did not happen.
        assert_eq!(call(LOCK_F, "lockBeforeDate:", 0xdead_beef, false), Some(0));
        assert!(missing_emitted() > before);
        let line = missing_last_line();
        assert!(line.contains("NSRecursiveLock -lockBeforeDate:"), "{line}");
        assert!(line.contains("returned NO without waiting"), "{line}");
        // Recursive call by the owner is still YES.
        assert_eq!(call(LOCK_F, "lockBeforeDate:", 0xdead_beef, true), Some(1));
        assert_eq!(call(LOCK_F, "unlock", 0, true), Some(0));
        assert_eq!(call(LOCK_F, "unlock", 0, true), Some(0));
    }

    #[test]
    fn name_starts_nil_and_round_trips_set_name() {
        let _guard = test_guard();
        const NAME_OBJECT: u64 = 0x2000_1234;
        assert_eq!(call(LOCK_G, "name", 0, true), Some(0));
        assert_eq!(call(LOCK_G, "setName:", NAME_OBJECT, true), Some(0));
        assert_eq!(call(LOCK_G, "name", 0, true), Some(NAME_OBJECT));
        // Setting again replaces it; nil clears it.
        assert_eq!(call(LOCK_G, "setName:", 0, true), Some(0));
        assert_eq!(call(LOCK_G, "name", 0, true), Some(0));
        // Naming does not lock the object.
        assert_eq!(with_registry(|r| r.depth(LOCK_G)), 0);
    }

    #[test]
    fn only_the_modelled_class_and_selectors_are_answered() {
        let _guard = test_guard();
        // Other classes keep their existing fallback behaviour.
        assert_eq!(
            instance_message("NSLock", 0x1000_0f00, "lock", 0, true, 0),
            None
        );
        assert_eq!(
            instance_message("NSObject", 0x1000_0f00, "unlock", 0, true, 0),
            None
        );
        // Selectors outside the covered set are not claimed.
        assert_eq!(call(LOCK_H, "description", 0, true), None);
        assert_eq!(call(LOCK_H, "init", 0, true), None);
        // nil receiver never reaches this module.
        assert_eq!(call(0, "lock", 0, true), None);
        // Everything in the documented set is answered.
        for sel in [
            "lock",
            "unlock",
            "tryLock",
            "lockBeforeDate:",
            "setName:",
            "name",
        ] {
            assert!(call(LOCK_H, sel, 0, true).is_some(), "{sel} not answered");
        }
        assert_eq!(call(LOCK_H, "unlock", 0, true), Some(0));
    }

    #[test]
    fn distinct_lock_objects_do_not_share_state() {
        let _guard = test_guard();
        assert_eq!(call(LOCK_I, "lock", 0, true), Some(0));
        // A different lock is free even though another is held.
        assert_eq!(call(LOCK_J, "tryLock", 0, false), Some(1));
        assert_eq!(call(LOCK_J, "unlock", 0, false), Some(0));
        assert_eq!(with_registry(|r| r.depth(LOCK_I)), 1);
        assert_eq!(call(LOCK_I, "unlock", 0, true), Some(0));
    }

    #[test]
    fn registry_reset_clears_state_between_guest_sessions() {
        let _guard = test_guard();
        assert_eq!(call(0x1000_0e00, "lock", 0, true), Some(0));
        assert_eq!(with_registry(|r| r.depth(0x1000_0e00)), 1);
        reset();
        assert_eq!(with_registry(|r| r.depth(0x1000_0e00)), 0);
        assert_eq!(call(0x1000_0e00, "tryLock", 0, false), Some(1));
        assert_eq!(call(0x1000_0e00, "unlock", 0, false), Some(0));
    }
}
