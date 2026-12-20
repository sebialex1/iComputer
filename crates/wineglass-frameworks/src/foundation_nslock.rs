//! `NSLock`: Foundation mutual-exclusion lock.
//!
//! Documented contract (`NSLock` conforms to `NSLocking`):
//! - `lock` acquires the receiver's lock, blocking while another thread holds it.
//! - `unlock` releases it; releasing a lock that is not held is a programmer error.
//! - `tryLock` does not block: YES when the lock was acquired, NO when it is held.
//! - `lockBeforeDate:` waits until the date for the lock and returns NO if it
//!   could not acquire it before then.
//! - `name`/`setName:` carry a Foundation string; `description` describes the lock.
//! - An `NSLock` is not recursive; acquiring it again while held waits forever.
//!
//! What this runtime can honour: the receiver's observable lock state, name
//! storage, every call that completes without suspending a guest thread, and the
//! documented refusal results (`tryLock` NO, `lockBeforeDate:` NO). Guest threads
//! here are cooperative contexts on one host thread, and a framework stub cannot
//! park the calling context (the park primitive lives in `wineglass-runtime`), so
//! a blocking acquisition is answered without blocking and recorded in the ranked
//! missing-API log. A contended `-lock` still counts the acquisition, so the
//! caller's matching `-unlock` returns the lock to the state its holders expect;
//! mutual exclusion for that call is not provided and is reported, never faked.

use super::{FrameworkState, GuestMemory, StubOutcome};
use std::collections::BTreeMap;
use wineglass_objc::missing::MissingApiLog;
use wineglass_objc::ObjcRuntime;
use wineglass_runtime::stubs::StubArgs;

const CLASS: &str = "NSLock";

/// Every selector answered here. Anything else falls through to the generic
/// `objc_msgSend` fallback so it is accounted for by the shared import log.
const SELECTORS: &[&str] = &[
    "init",
    "lock",
    "unlock",
    "tryLock",
    "lockBeforeDate:",
    "name",
    "setName:",
    "description",
];

#[derive(Debug, Clone, Default)]
pub(super) struct Lock {
    /// Number of outstanding acquisitions. Documented NSLock is not recursive,
    /// so a depth above one only arises from recorded unsupported paths.
    depth: u32,
    /// `name` as a Foundation string object; nil when never set.
    name: Option<u64>,
    /// `lock` calls that arrived while the lock was held. Honouring these
    /// requires parking the caller, which this crate cannot do.
    contended_locks: u64,
    /// `lockBeforeDate:` calls that could not acquire and were not waited out.
    unbounded_waits: u64,
    /// `unlock` calls on an unlocked lock (iOS treats this as a bug).
    unmatched_unlocks: u64,
    /// `description` calls on a lock with no name to describe it.
    unnamed_descriptions: u64,
}

#[derive(Debug, Clone, Default)]
pub(super) struct Locks {
    entries: BTreeMap<u64, Lock>,
    /// Ranked missing-API accounting for the paths this model cannot honour.
    missing: MissingApiLog,
}

impl Locks {
    /// Record one unsupported path and emit its ranked missing-API line the
    /// first time a given selector is seen, so a hot path is reported once and
    /// the ranking still reflects every later count.
    fn record_unsupported(&mut self, selector: &str, a: &StubArgs<'_>) {
        let first = self.missing.record_selector(
            Some(CLASS),
            selector,
            false,
            a.on_main_thread,
            a.call_site,
        );
        if !first {
            return;
        }
        let name = format!("{CLASS} {selector}");
        let ranked = self.missing.ranked();
        let Some(index) = ranked.iter().position(|entry| entry.name == name) else {
            return;
        };
        let entry = &ranked[index];
        eprintln!(
            "[wineglass:nslock] missing-API rank #{} [{}] {} impact={} calls={} main={} ret_unknown={} first_site=0x{:x}",
            index + 1,
            entry.kind.label(),
            entry.name,
            entry.impact(),
            entry.calls,
            entry.main_thread_calls,
            entry.return_unknown_calls,
            entry.first_call_site,
        );
    }

    fn entry(&mut self, object: u64) -> &mut Lock {
        self.entries.entry(object).or_default()
    }
}

pub(super) fn register_class(objc: &mut ObjcRuntime) {
    objc.register_class(
        CLASS,
        Some("NSObject"),
        SELECTORS.iter().map(|name| (*name).to_owned()).collect(),
    );
}

/// Resolve and copy a `setName:` argument the way Foundation copies strings.
/// `nil` clears the name; a Foundation string object or a readable C string is
/// copied into a fresh string object.
fn copy_name(g: &mut FrameworkState, arg: u64, mem: &GuestMemory) -> Option<u64> {
    if arg == 0 {
        return None;
    }
    if let Some(text) = g.get_string(arg).map(str::to_owned) {
        return Some(g.ns_string(text));
    }
    mem.read_cstring(arg, 1024)
        .ok()
        .map(|text| g.ns_string(text))
}

pub(super) fn instance_message(
    g: &mut FrameworkState,
    object: u64,
    name: &str,
    a: &StubArgs<'_>,
    mem: &GuestMemory,
) -> Option<StubOutcome> {
    if g.objc.object_class(object) != Some(CLASS) || !SELECTORS.contains(&name) {
        return None;
    }
    // Resolve the copied name before borrowing the entry mutably.
    let copied_name = if name == "setName:" {
        Some(copy_name(g, a.args[2], mem))
    } else {
        None
    };

    let lock = g.locks.entry(object);
    let result = match name {
        "init" => return Some(StubOutcome::Return(object)),
        "lock" => {
            if lock.depth == 0 {
                lock.depth = 1;
            } else {
                // Counted so the caller's matching unlock stays balanced; the
                // wait itself is recorded because it cannot be performed.
                lock.depth = lock.depth.saturating_add(1);
                lock.contended_locks += 1;
                g.locks.record_unsupported("lock (contended)", a);
            }
            0
        }
        "unlock" => {
            if lock.depth > 0 {
                lock.depth -= 1;
            } else {
                lock.unmatched_unlocks += 1;
                g.locks.record_unsupported("unlock (unlocked)", a);
            }
            0
        }
        "tryLock" => {
            if lock.depth == 0 {
                lock.depth = 1;
                1
            } else {
                0
            }
        }
        "lockBeforeDate:" => {
            if lock.depth == 0 {
                lock.depth = 1;
                1
            } else {
                // Documented failure result, but the deadline was not waited
                // out, so the degraded wait is recorded.
                lock.unbounded_waits += 1;
                g.locks.record_unsupported("lockBeforeDate: (unwaited)", a);
                0
            }
        }
        "name" => lock.name.unwrap_or(0),
        "setName:" => {
            lock.name = copied_name.flatten();
            0
        }
        "description" => {
            let described = lock.name.unwrap_or(0);
            if described == 0 {
                lock.unnamed_descriptions += 1;
                g.locks.record_unsupported("description (unnamed)", a);
            }
            described
        }
        _ => unreachable!("selector list and match disagree"),
    };
    Some(StubOutcome::Return(result))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn args(x2: u64) -> StubArgs<'static> {
        StubArgs {
            name: "objc_msgSend",
            args: [0, 0, x2, 0, 0, 0, 0, 0],
            fp: [0; 8],
            call_site: 0x4000,
            guest_pc: 0x4000,
            on_main_thread: true,
            sp: 0,
            all_regs: [0; 31],
            addr_names: Arc::new(Default::default()),
        }
    }

    fn setup() -> (FrameworkState, GuestMemory, u64) {
        let mut g = FrameworkState::new();
        register_class(&mut g.objc);
        let id = g.objc.alloc_object(CLASS);
        (g, GuestMemory::new(), id)
    }

    fn send(g: &mut FrameworkState, mem: &GuestMemory, object: u64, sel: &str, x2: u64) -> u64 {
        match instance_message(g, object, sel, &args(x2), mem) {
            Some(StubOutcome::Return(value)) => value,
            other => panic!("{sel}: unexpected {other:?}"),
        }
    }

    #[test]
    fn init_returns_receiver_and_other_objects_and_selectors_are_ignored() {
        let (mut g, mem, id) = setup();
        assert_eq!(send(&mut g, &mem, id, "init", 0), id);
        let other = g.objc.alloc_object("NSObject");
        assert_eq!(
            instance_message(&mut g, other, "lock", &args(0), &mem),
            None
        );
        assert_eq!(
            instance_message(&mut g, id, "isLocked", &args(0), &mem),
            None
        );
    }

    #[test]
    fn lock_and_unlock_track_the_lock_and_balance() {
        let (mut g, mem, id) = setup();
        send(&mut g, &mem, id, "lock", 0);
        assert_eq!(g.locks.entries[&id].depth, 1);
        // Held: the non-blocking query documents NO.
        assert_eq!(send(&mut g, &mem, id, "tryLock", 0), 0);
        send(&mut g, &mem, id, "unlock", 0);
        assert_eq!(g.locks.entries[&id].depth, 0);
        assert_eq!(send(&mut g, &mem, id, "tryLock", 0), 1);
        assert!(g.locks.missing.is_empty(), "no degraded path was used");
    }

    #[test]
    fn try_lock_acquires_when_free_and_refuses_when_held() {
        let (mut g, mem, id) = setup();
        assert_eq!(send(&mut g, &mem, id, "tryLock", 0), 1);
        assert_eq!(g.locks.entries[&id].depth, 1);
        assert_eq!(send(&mut g, &mem, id, "tryLock", 0), 0);
        // NO is the documented result, not a degraded path.
        assert!(g.locks.missing.is_empty());
        send(&mut g, &mem, id, "unlock", 0);
        assert_eq!(send(&mut g, &mem, id, "tryLock", 0), 1);
    }

    #[test]
    fn lock_before_date_acquires_now_or_reports_failure_without_waiting() {
        let (mut g, mem, id) = setup();
        assert_eq!(send(&mut g, &mem, id, "lockBeforeDate:", 0x9000), 1);
        assert_eq!(g.locks.entries[&id].depth, 1);
        assert_eq!(send(&mut g, &mem, id, "lockBeforeDate:", 0x9000), 0);
        let l = &g.locks.entries[&id];
        assert_eq!(l.unbounded_waits, 1);
        assert_eq!(
            l.depth, 1,
            "a failed acquisition must not disturb the holder"
        );
        let summary = g.locks.missing.summary(4);
        assert!(
            summary.contains("NSLock lockBeforeDate: (unwaited)"),
            "{summary}"
        );
    }

    #[test]
    fn contended_lock_counts_acquisition_and_records_the_missing_api() {
        let (mut g, mem, id) = setup();
        send(&mut g, &mem, id, "lock", 0);
        send(&mut g, &mem, id, "lock", 0);
        let l = &g.locks.entries[&id];
        assert_eq!(l.depth, 2, "the paired unlock must stay balanced");
        assert_eq!(l.contended_locks, 1);
        send(&mut g, &mem, id, "unlock", 0);
        send(&mut g, &mem, id, "unlock", 0);
        assert_eq!(g.locks.entries[&id].depth, 0);
        assert_eq!(g.locks.entries[&id].unmatched_unlocks, 0);
        let summary = g.locks.missing.summary(4);
        assert!(summary.contains("NSLock lock (contended)"), "{summary}");
    }

    #[test]
    fn unmatched_unlock_is_recorded_and_leaves_the_lock_free() {
        let (mut g, mem, id) = setup();
        send(&mut g, &mem, id, "unlock", 0);
        assert_eq!(g.locks.entries[&id].depth, 0);
        assert_eq!(g.locks.entries[&id].unmatched_unlocks, 1);
        assert_eq!(send(&mut g, &mem, id, "tryLock", 0), 1);
        let summary = g.locks.missing.summary(4);
        assert!(summary.contains("NSLock unlock (unlocked)"), "{summary}");
    }

    #[test]
    fn name_defaults_to_nil_and_set_name_stores_a_copy() {
        let (mut g, mem, id) = setup();
        assert_eq!(send(&mut g, &mem, id, "name", 0), 0);
        let source = g.ns_string("audio lock".to_owned());
        assert_eq!(send(&mut g, &mem, id, "setName:", source), 0);
        let name = send(&mut g, &mem, id, "name", 0);
        assert_ne!(name, 0);
        assert_ne!(name, source, "Foundation copies the name");
        assert_eq!(g.get_string(name), Some("audio lock"));
        assert_eq!(g.get_string(source), Some("audio lock"));
        // setName:nil clears it.
        send(&mut g, &mem, id, "setName:", 0);
        assert_eq!(send(&mut g, &mem, id, "name", 0), 0);
    }

    #[test]
    fn description_reports_the_name_and_records_the_unnamed_path() {
        let (mut g, mem, id) = setup();
        assert_eq!(send(&mut g, &mem, id, "description", 0), 0);
        assert_eq!(g.locks.entries[&id].unnamed_descriptions, 1);
        let source = g.ns_string("save lock".to_owned());
        send(&mut g, &mem, id, "setName:", source);
        let described = send(&mut g, &mem, id, "description", 0);
        assert_eq!(g.get_string(described), Some("save lock"));
        let summary = g.locks.missing.summary(4);
        assert!(
            summary.contains("NSLock description (unnamed)"),
            "{summary}"
        );
    }
}
