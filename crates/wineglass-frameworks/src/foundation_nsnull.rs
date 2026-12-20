//! `NSNull` — the singleton that stands in for `nil` where a collection cannot
//! hold `nil`, with the identity guarantee real guests test against.
//!
//! Apple documents `NSNull` as "a singleton object used to represent null values
//! in collection objects that don't allow `nil` values", and says explicitly that
//! `+null` "always return[s] the same instance", which is why guest code is
//! written to compare with `==` against `[NSNull null]`
//! (<https://developer.apple.com/documentation/foundation/nsnull>,
//! <https://developer.apple.com/documentation/foundation/nsnull/null>,
//! <https://developer.apple.com/library/archive/documentation/Cocoa/Conceptual/ProgrammingWithObjectiveC/FoundationTypesandCollections/FoundationTypesandCollections.html>).
//! The Key-Value Coding guide repeats the same invariant: `NSNull` "provides a
//! single instance that represents the `nil` value"
//! (<https://developer.apple.com/library/archive/documentation/Cocoa/Conceptual/KeyValueCoding/BasicPrinciples.html>).
//!
//! That identity is the whole contract, and it is exactly what a naive model
//! breaks: `ObjcRuntime::alloc_object("NSNull")` mints a fresh handle per call,
//! so a guest that does `if (obj == [NSNull null])` on a JSON-decoded null would
//! silently get `NO`. This module therefore fixes the handle
//! ([`SINGLETON_HANDLE`]) and registers it once, so every `+null`, `+alloc`,
//! `+new` and `-initWithCoder:` in a session answers the same object, and the
//! comparison behaves as on device regardless of how the object was produced.
//!
//! Covered call set: `+null`, `+alloc`, `+allocWithZone:`, `+new`,
//! `+supportsSecureCoding`, `-description`, `-debugDescription`, `-isEqual:`,
//! `-hash`, `-copy`, `-copyWithZone:`, `-init`, `-initWithCoder:`, `-self`,
//! `-class`, `-classForCoder`, `-encodeWithCoder:`. Anything else is *not*
//! invented: it answers the universal safe default (0 / `nil`) and is recorded
//! in a ranked missing-API tally, because on device `[[NSNull null] length]`
//! would raise `unrecognized selector` and a fabricated value would hide that.
use super::*;
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use wineglass_runtime::stubs::StubArgs;

const CLASS: &str = "NSNull";

/// The one handle that ever represents `NSNull` in a session.
///
/// `ObjcRuntime` hands out object ids from `0x40_0000` upwards eight at a time,
/// so this value cannot collide with a real allocation; it spells "NSNULL" for
/// whoever reads a register dump.
pub(crate) const SINGLETON_HANDLE: u64 = 0x4E53_4E55_4C4C_0000;

/// Documented text form: `NSArray` printing a null element shows `(<null>)`
/// (<https://developer.apple.com/library/archive/documentation/Cocoa/Conceptual/NumbersandValues/Articles/Null.html>).
const DESCRIPTION: &str = "<null>";

/// Apple does not document `NSNull`'s hash value, only that equal objects must
/// agree on it, so any fixed value is conforming. This one is stable across
/// sessions, which keeps a guest that stores hashes in a file consistent.
const HASH: u64 = 0x4E53_4E55_4C4C;

/// Cap on distinct selectors tracked in the missing tally, so a guest looping
/// over garbage selectors cannot grow the map without bound.
const MAX_MISSING_SELECTORS: usize = 256;

/// Ranked missing-API accounting for this class only.
///
/// Mirrors the shape and ranking of `wineglass_objc::missing::MissingApiLog`
/// (calls + 4×main-thread + 2×return-used) but is kept local: the shared type
/// lives behind a crate dependency this module would otherwise have to import,
/// and a per-class tally is what the class actually needs. `ranked()` is the
/// only consumer besides the log line, and the test below pins the ordering.
#[derive(Debug, Default)]
struct MissingTally {
    entries: HashMap<&'static str, MissingEntry>,
}

#[derive(Debug, Clone, Copy, Default)]
struct MissingEntry {
    calls: u64,
    main_thread_calls: u64,
    first_call_site: u64,
}

impl MissingEntry {
    /// Same weights as `MissingApiLog::impact`, minus the return-used term this
    /// class cannot observe.
    fn score(&self) -> u64 {
        self.calls + self.main_thread_calls * 4
    }
}

impl MissingTally {
    /// Records one hit. Returns the log line to print, or `None` when this
    /// selector is already known (so the log stays deduplicated).
    fn record(
        &mut self,
        selector: &'static str,
        on_main_thread: bool,
        call_site: u64,
    ) -> Option<String> {
        if !self.entries.contains_key(selector) && self.entries.len() >= MAX_MISSING_SELECTORS {
            return None;
        }
        let entry = self.entries.entry(selector).or_insert(MissingEntry {
            first_call_site: call_site,
            ..MissingEntry::default()
        });
        entry.calls += 1;
        if on_main_thread {
            entry.main_thread_calls += 1;
        }
        if entry.calls > 1 {
            return None;
        }
        Some(format!(
            "[wineglass:nsnull] unsupported -{selector} (missing -sel, score {}); answered nil",
            entry.score()
        ))
    }

    /// Selectors ordered by impact, highest first, ties broken by name so the
    /// order is stable between runs.
    fn ranked(&self) -> Vec<(&'static str, u64)> {
        let mut ranked: Vec<(&'static str, u64)> = self
            .entries
            .iter()
            .map(|(selector, entry)| (*selector, entry.score()))
            .collect();
        ranked.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
        ranked
    }
}

fn missing() -> &'static Mutex<MissingTally> {
    static TALLY: OnceLock<Mutex<MissingTally>> = OnceLock::new();
    TALLY.get_or_init(|| Mutex::new(MissingTally::default()))
}

/// The singleton, creating its registry entry on first use.
///
/// Idempotent by construction: the handle is a constant, so a second session or
/// a second caller cannot produce a second object.
pub(crate) fn singleton(g: &mut FrameworkState) -> u64 {
    if g.objc.object_class(SINGLETON_HANDLE) == Some(CLASS) {
        return SINGLETON_HANDLE;
    }
    g.objc.alloc_object_at(SINGLETON_HANDLE, CLASS)
}

/// Registers the class and its selectors with the ObjC runtime.
pub(crate) fn register_class(objc: &mut ObjcRuntime) {
    objc.register_class(
        CLASS,
        Some("NSObject"),
        [
            "null",
            "alloc",
            "allocWithZone:",
            "new",
            "supportsSecureCoding",
            "description",
            "debugDescription",
            "isEqual:",
            "hash",
            "copy",
            "copyWithZone:",
            "init",
            "initWithCoder:",
            "encodeWithCoder:",
            "self",
            "class",
            "classForCoder",
        ]
        .iter()
        .map(|name| (*name).to_string())
        .collect(),
    );
}

/// Builds a guest `NSString` holding `text`.
fn nsstring(g: &mut FrameworkState, text: &str) -> u64 {
    let object = g.objc.alloc_object("NSString");
    g.strings.insert(object, text.to_string());
    object
}

fn class_of(g: &FrameworkState, object: u64) -> Option<&str> {
    g.objc.object_class(object)
}

/// Class-side selectors. `+null` is the documented entry point; `+alloc`, `+new`
/// and `+allocWithZone:` answer the same object because the class represents a
/// single value — the KVC guide's "provides a single instance" — and returning a
/// second one would break the `==` comparisons the documentation recommends.
pub(crate) fn class_message(
    g: &mut FrameworkState,
    cls_name: &str,
    sel_name: &str,
    _a: &StubArgs<'_>,
) -> Option<StubOutcome> {
    if cls_name != CLASS {
        return None;
    }
    match sel_name {
        "null" | "alloc" | "allocWithZone:" | "new" => Some(StubOutcome::Return(singleton(g))),
        "supportsSecureCoding" => Some(StubOutcome::Return(1)),
        _ => None,
    }
}

/// Instance selectors on a live `NSNull`.
pub(crate) fn instance_message(
    g: &mut FrameworkState,
    receiver: u64,
    selector: &str,
    a: &StubArgs<'_>,
) -> Option<StubOutcome> {
    if class_of(g, receiver) != Some(CLASS) {
        return None;
    }
    let outcome = match selector {
        "description" => StubOutcome::Return(nsstring(g, DESCRIPTION)),
        // Apple does not document a distinct debugDescription for NSNull, and
        // NSObject's default is `-description`; the same text is the honest answer.
        "debugDescription" => StubOutcome::Return(nsstring(g, DESCRIPTION)),
        // Two NSNull instances always represent the same value ("the absence of
        // a value"), so equality is by class, not by handle: an NSNull produced
        // elsewhere (a JSON decode, a foreign alloc) still compares equal.
        "isEqual:" => StubOutcome::Return(u64::from(class_of(g, a.args[2]) == Some(CLASS))),
        "hash" => StubOutcome::Return(HASH),
        // NSNull conforms to NSCopying and is immutable, so a copy is the
        // receiver; the zone argument is ignored by contract.
        "copy" | "copyWithZone:" => StubOutcome::Return(receiver),
        "init" | "self" => StubOutcome::Return(receiver),
        "initWithCoder:" => StubOutcome::Return(singleton(g)),
        // NSNull is an NSSecureCoding placeholder: it carries no data, so
        // encoding writes nothing. Answering 0 (void) is the whole behaviour.
        "encodeWithCoder:" => StubOutcome::Return(0),
        "class" | "classForCoder" => match g.objc.class_handle(CLASS) {
            Some(handle) => StubOutcome::Return(handle),
            None => StubOutcome::Return(0),
        },
        other => {
            // The selector slice from the call site is not 'static, so record a
            // stable spelling from a fixed table instead of leaking guest text.
            let Some(name) = known_selector(other) else {
                return Some(StubOutcome::Return(0));
            };
            if let Some(line) = missing()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .record(name, a.on_main_thread, a.call_site)
            {
                eprintln!("{line}");
            }
            StubOutcome::Return(0)
        }
    };
    Some(outcome)
}

/// Selectors worth naming in the tally. Keeping a fixed table means the map keys
/// are `'static`, and it bounds what a guest can make us allocate.
fn known_selector(selector: &str) -> Option<&'static str> {
    const TRACKED: &[&str] = &[
        "count",
        "length",
        "objectForKey:",
        "objectAtIndex:",
        "valueForKey:",
        "stringValue",
        "intValue",
        "integerValue",
        "doubleValue",
        "floatValue",
        "boolValue",
        "BOOLValue",
        "UTF8String",
        "bytes",
        "mutableCopy",
        "allKeys",
        "enumerateObjectsUsingBlock:",
    ];
    TRACKED.iter().copied().find(|name| *name == selector)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> FrameworkState {
        FrameworkState::new()
    }

    fn args_with(a2: u64) -> StubArgs<'static> {
        let mut args = [0u64; 8];
        args[2] = a2;
        StubArgs {
            name: "objc_msgSend",
            args,
            fp: [0; 8],
            call_site: 0x1_0000,
            guest_pc: 0,
            on_main_thread: true,
            sp: 0,
            all_regs: [0; 31],
            addr_names: std::sync::Arc::new(Default::default()),
        }
    }

    fn value(outcome: Option<StubOutcome>) -> u64 {
        match outcome {
            Some(StubOutcome::Return(value)) => value,
            other => panic!("expected a value, got {other:?}"),
        }
    }

    fn class_call(g: &mut FrameworkState, sel: &str) -> Option<StubOutcome> {
        class_message(g, CLASS, sel, &args_with(0))
    }

    fn instance_call(
        g: &mut FrameworkState,
        receiver: u64,
        sel: &str,
        a2: u64,
    ) -> Option<StubOutcome> {
        instance_message(g, receiver, sel, &args_with(a2))
    }

    #[test]
    fn null_is_one_identity_for_every_entry_point() {
        let mut g = state();
        let first = value(class_call(&mut g, "null"));
        // Every documented way to obtain the value, plus a second `+null`.
        for selector in ["null", "alloc", "allocWithZone:", "new", "null"] {
            assert_eq!(value(class_call(&mut g, selector)), first, "{selector}");
        }
        // `-init` of that object also stays the same object.
        assert_eq!(value(instance_call(&mut g, first, "init", 0)), first);
        assert_eq!(g.objc.object_class(first), Some(CLASS));
    }

    #[test]
    fn singleton_survives_a_fresh_state() {
        // The handle is a constant, so a second session answers the same id and
        // a guest that cached `[NSNull null]` in a file still matches.
        let mut a = state();
        let mut b = state();
        assert_eq!(
            value(class_call(&mut a, "null")),
            value(class_call(&mut b, "null"))
        );
        assert_eq!(value(class_call(&mut a, "null")), SINGLETON_HANDLE);
    }

    #[test]
    fn description_is_the_documented_null_text() {
        let mut g = state();
        let null = value(class_call(&mut g, "null"));
        let text = value(instance_call(&mut g, null, "description", 0));
        assert_eq!(g.strings.get(&text).map(String::as_str), Some("<null>"));
        // debugDescription must agree with description for NSNull.
        let debug = value(instance_call(&mut g, null, "debugDescription", 0));
        assert_eq!(g.strings.get(&debug).map(String::as_str), Some("<null>"));
        // Each call answers an NSString the guest can keep independently.
        assert_ne!(text, debug);
    }

    #[test]
    fn equality_accepts_any_nsnull_and_refuses_anything_else() {
        let mut g = state();
        let null = value(class_call(&mut g, "null"));
        let other_null = g.objc.alloc_object(CLASS);
        let string = {
            let object = g.objc.alloc_object("NSString");
            g.strings.insert(object, "x".to_string());
            object
        };
        assert_eq!(
            value(instance_call(&mut g, null, "isEqual:", other_null)),
            1
        );
        assert_eq!(value(instance_call(&mut g, null, "isEqual:", null)), 1);
        assert_eq!(value(instance_call(&mut g, null, "isEqual:", string)), 0);
        assert_eq!(value(instance_call(&mut g, null, "isEqual:", 0)), 0);
        assert_eq!(value(instance_call(&mut g, null, "hash", 0)), HASH);
    }

    #[test]
    fn copy_and_coding_answer_the_singleton() {
        let mut g = state();
        let null = value(class_call(&mut g, "null"));
        assert_eq!(value(instance_call(&mut g, null, "copy", 0)), null);
        assert_eq!(value(instance_call(&mut g, null, "copyWithZone:", 0)), null);
        assert_eq!(
            value(instance_call(&mut g, null, "initWithCoder:", 0)),
            null
        );
        assert_eq!(value(instance_call(&mut g, null, "encodeWithCoder:", 0)), 0);
        assert_eq!(value(class_call(&mut g, "supportsSecureCoding")), 1);
    }

    #[test]
    fn foreign_receivers_are_left_to_the_generic_path() {
        let mut g = state();
        let string = g.objc.alloc_object("NSString");
        assert!(instance_call(&mut g, string, "description", 0).is_none());
        // A class-side selector the module does not own is not answered either.
        assert!(class_message(&mut g, "NSString", "null", &args_with(0)).is_none());
    }

    #[test]
    fn unsupported_selectors_answer_nil_and_are_ranked() {
        let mut g = state();
        let null = value(class_call(&mut g, "null"));
        // `[[NSNull null] count]` raises on device; we answer nil and record it.
        assert_eq!(value(instance_call(&mut g, null, "count", 0)), 0);
        assert_eq!(value(instance_call(&mut g, null, "count", 0)), 0);
        let tally = missing().lock().unwrap();
        let ranked = tally.ranked();
        let count_entry = ranked
            .iter()
            .find(|(selector, _)| *selector == "count")
            .expect("count was recorded");
        // Two calls, both on the main thread: 2 + 4*2 = 10.
        assert_eq!(count_entry.1, 10);
        drop(tally);
        // An untracked selector still answers nil, just without a named entry.
        assert_eq!(value(instance_call(&mut g, null, "noSuchSelector", 0)), 0);
    }

    #[test]
    fn ranking_orders_by_impact_then_name() {
        let mut tally = MissingTally::default();
        // One main-thread call scores 5; two off-main calls score 2.
        tally.record("length", true, 0x10);
        tally.record("bytes", false, 0x20);
        tally.record("bytes", false, 0x20);
        assert_eq!(tally.ranked(), vec![("length", 5), ("bytes", 2)]);
    }
}
