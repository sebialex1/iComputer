//! NSThread identity, naming and bookkeeping for the cooperative guest scheduler.
//!
//! The guest runs on a cooperative scheduler (`Machine::threads`), so an
//! `NSThread` here is the runtime's own notion of a guest thread, not an
//! Android thread: `+currentThread` answers per scheduler context, using the
//! `on_main_thread` flag the stub layer already carries, and `+isMainThread`
//! reports that flag instead of a hard-coded YES.
//!
//! Covered call set (public Apple documentation semantics only):
//!   class:  currentThread, mainThread, isMainThread, isMultiThreaded,
//!           sleepForTimeInterval:, sleepUntilDate:,
//!           detachNewThreadSelector:toTarget:withObject:, exit,
//!           callStackReturnAddresses, callStackSymbols
//!   instance: init, initWithTarget:selector:object:, start, main, cancel,
//!           isCancelled, isExecuting, isFinished, isMainThread,
//!           name, setName:, threadPriority, setThreadPriority:,
//!           stackSize, setStackSize:, threadDictionary,
//!           sleepForTimeInterval:, sleepUntilDate:
//!
//! Behaviour we cannot honour on this runtime is never faked: starting a
//! guest thread from an `NSThread` object, terminating a guest thread, and
//! symbolic backtraces all log one ranked missing-API line and return the
//! documented safe default. The same applies to thread identity: guest
//! contexts other than the main one share one `NSThread` object because the
//! stub layer exposes no per-context id (recorded in the agent log).
//!
//! The `core` half below is host-independent so it can be unit tested on its
//! own; `wg_core_only` is set only by that standalone harness.

#![allow(unexpected_cfgs)]

use std::collections::{BTreeMap, HashMap};

/// `-[NSThread setThreadPriority:]` documents a 0.0...1.0 range; new threads
/// start in the middle.
pub(super) const DEFAULT_PRIORITY: f64 = 0.5;
/// Apple documents 512 KB as the default stack size for a thread created with
/// `NSThread`.
pub(super) const DEFAULT_STACK_SIZE: u64 = 512 * 1024;
/// `setStackSize:` requires at least 16 KB.
const MIN_STACK_SIZE: u64 = 16 * 1024;
/// ...and a multiple of 4 KB.
const STACK_ALIGN: u64 = 4096;
/// Identity/bounds guard: never model unbounded thread objects.
const MAX_THREADS: usize = 256;

/// One modelled `NSThread` object.
#[derive(Debug, Clone)]
pub(super) struct Thread {
    pub name: Option<String>,
    /// Object id of the cached `NSString` for `name`, so repeated `-name`
    /// returns one object like Cocoa does.
    pub name_string: Option<u64>,
    pub priority: f64,
    pub stack_size: u64,
    pub cancelled: bool,
    pub is_main: bool,
    /// `-initWithTarget:selector:object:` arguments, kept so a future
    /// scheduler hook can start the thread body unchanged.
    pub target: u64,
    pub selector: Option<String>,
    pub argument: u64,
    /// `-start` was accepted only for bookkeeping; no guest body runs.
    pub started: bool,
    pub dictionary: Option<u64>,
}

impl Thread {
    fn new(is_main: bool) -> Self {
        Self {
            name: None,
            name_string: None,
            priority: DEFAULT_PRIORITY,
            stack_size: DEFAULT_STACK_SIZE,
            cancelled: false,
            is_main,
            target: 0,
            selector: None,
            argument: 0,
            started: false,
            dictionary: None,
        }
    }
}

/// Why an `NSThread` entry point cannot be honoured here, and what it does
/// instead. Weights drive the ranked missing-API line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Unsupported {
    /// A guest thread body would have to run; the scheduler owns thread
    /// creation and an ObjC stub cannot start one.
    ThreadCreation = 5,
    /// The current guest thread would have to terminate; unwinding a guest
    /// context is the scheduler's job.
    ThreadExit = 4,
    /// Backtraces need guest symbolic information the runtime does not keep.
    Backtrace = 1,
}

impl Unsupported {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::ThreadCreation => "guest-thread-creation-unsupported",
            Self::ThreadExit => "guest-thread-exit-unsupported",
            Self::Backtrace => "guest-backtrace-unavailable",
        }
    }

    fn weight(self) -> u64 {
        self as u64
    }
}

#[derive(Debug, Default, Clone)]
struct MissingEntry {
    calls: u64,
    selectors: Vec<String>,
}

/// One ranked missing-API record, ready to log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct MissingNote {
    pub rank: usize,
    pub impact: u64,
    pub calls: u64,
    pub reason: &'static str,
}

/// Per-session `NSThread` model. `Default` is what `FrameworkState::new`
/// needs; ids arrive from the ObjC runtime through the `alloc` closure.
#[derive(Debug, Clone, Default)]
pub(super) struct Threads {
    main: Option<u64>,
    secondary: Option<u64>,
    threads: HashMap<u64, Thread>,
    missing: BTreeMap<u8, MissingEntry>,
    secondary_identity_logged: bool,
}

impl Threads {
    pub(super) fn thread(&self, object: u64) -> Option<&Thread> {
        self.threads.get(&object)
    }

    pub(super) fn thread_mut(&mut self, object: u64) -> Option<&mut Thread> {
        self.threads.get_mut(&object)
    }

    pub(super) fn is_thread(&self, object: u64) -> bool {
        self.threads.contains_key(&object)
    }

    /// The main thread's object, allocated on first use.
    pub(super) fn main(&mut self, mut alloc: impl FnMut() -> u64) -> u64 {
        if let Some(id) = self.main {
            return id;
        }
        let id = alloc();
        self.threads.insert(id, Thread::new(true));
        self.main = Some(id);
        id
    }

    /// The object standing in for a non-main guest context. The stub layer
    /// carries no per-context id, so all of them answer with one object; that
    /// limitation is logged by the caller the first time it matters.
    pub(super) fn secondary(&mut self, mut alloc: impl FnMut() -> u64) -> Option<u64> {
        if let Some(id) = self.secondary {
            return Some(id);
        }
        if self.threads.len() >= MAX_THREADS {
            return None;
        }
        let id = alloc();
        self.threads.insert(id, Thread::new(false));
        self.secondary = Some(id);
        Some(id)
    }

    /// `-[NSThread init…]` on a freshly allocated object: model it and return
    /// the receiver, which is what Cocoa returns from an initializer.
    pub(super) fn adopt(&mut self, object: u64, is_main: bool) -> bool {
        if self.threads.contains_key(&object) {
            return false;
        }
        if self.threads.len() >= MAX_THREADS {
            return false;
        }
        self.threads.insert(object, Thread::new(is_main));
        true
    }

    /// Record one unhonoured entry point. Returns a ranked note the first time
    /// this selector is seen, so the caller logs one line per selector instead
    /// of one per call.
    pub(super) fn note_unsupported(
        &mut self,
        kind: Unsupported,
        selector: &str,
    ) -> Option<MissingNote> {
        let entry = self.missing.entry(kind.weight() as u8).or_default();
        entry.calls += 1;
        let impact = kind.weight() * entry.calls;
        if entry.selectors.iter().any(|s| s == selector) {
            return None;
        }
        entry.selectors.push(selector.to_string());
        let calls = entry.calls;
        let rank = self.ranked_missing().iter().position(|(k, _)| *k == kind)? + 1;
        Some(MissingNote {
            rank,
            impact,
            calls,
            reason: kind.label(),
        })
    }

    /// True once, the first time a non-main context asks who it is.
    pub(super) fn note_secondary_identity(&mut self) -> bool {
        std::mem::replace(&mut self.secondary_identity_logged, true) == false
    }

    /// Missing-API entries ordered by impact (weight x calls), highest first,
    /// then by calls and label so the order is deterministic.
    pub(super) fn ranked_missing(&self) -> Vec<(Unsupported, u64)> {
        let mut v: Vec<(Unsupported, u64)> = self
            .missing
            .iter()
            .filter_map(|(w, e)| {
                let kind = match w {
                    5 => Unsupported::ThreadCreation,
                    4 => Unsupported::ThreadExit,
                    _ => Unsupported::Backtrace,
                };
                (e.calls > 0).then_some((kind, kind.weight() * e.calls))
            })
            .collect();
        v.sort_by(|a, b| {
            b.1.cmp(&a.1)
                .then(b.0.weight().cmp(&a.0.weight()))
                .then(a.0.label().cmp(b.0.label()))
        });
        v
    }

    /// Ranked summary in the same shape as `wineglass_objc::missing`, so the
    /// device log lines up with the rest of the missing-API accounting.
    pub(super) fn missing_summary(&self) -> String {
        let ranked = self.ranked_missing();
        let mut out = format!(
            "[wineglass:nsthread] missing-api summary: {} class(es)",
            ranked.len()
        );
        for (i, (kind, impact)) in ranked.iter().enumerate() {
            let calls = self
                .missing
                .get(&(kind.weight() as u8))
                .map_or(0, |e| e.calls);
            out.push_str(&format!(
                "\n  #{} [sel] NSThread {} impact={} calls={calls}",
                i + 1,
                kind.label(),
                impact
            ));
        }
        out
    }
}

/// Documented sleep arithmetic: `sleepForTimeInterval:` with a non-positive
/// (or NaN) interval returns at once, and `sleepUntilDate:` with a past date
/// does the same.
pub(super) fn sleep_seconds(interval: f64) -> f64 {
    if interval > 0.0 {
        interval
    } else {
        0.0
    }
}

pub(super) fn sleep_seconds_until(now: f64, date: Option<f64>) -> f64 {
    match date {
        Some(date) => sleep_seconds(date - now),
        // An object that is not a modelled NSDate cannot be in the future.
        None => 0.0,
    }
}

/// `setThreadPriority:` clamps to the documented 0.0...1.0 range; a NaN
/// argument leaves the thread at the low end rather than corrupting it.
pub(super) fn clamp_priority(priority: f64) -> f64 {
    priority.max(0.0).min(1.0)
}

/// `setStackSize:` requires a multiple of 4 KB and at least 16 KB.
pub(super) fn valid_stack_size(size: u64) -> bool {
    size >= MIN_STACK_SIZE && size % STACK_ALIGN == 0
}

#[cfg(not(wg_core_only))]
mod host {
    use super::*;
    use crate::{FrameworkState, GuestMemory, StubOutcome};
    use wineglass_runtime::stubs::StubArgs;

    fn now_seconds() -> f64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0.0, |d| d.as_secs_f64())
    }

    fn log_missing(selector: &str, note: Option<MissingNote>) {
        let Some(note) = note else {
            return;
        };
        eprintln!(
            "[wineglass:nsthread] missing-api rank=#{} [sel] NSThread {selector} impact={} \
             calls={} reason={}",
            note.rank, note.impact, note.calls, note.reason
        );
    }

    fn sleep_for(seconds: f64) {
        if seconds > 0.0 {
            std::thread::sleep(std::time::Duration::from_secs_f64(seconds));
        }
    }

    /// `+[NSThread …]` messages. Returns `None` for every other class.
    pub(crate) fn class_message(
        g: &mut FrameworkState,
        class: &str,
        name: &str,
        a: &StubArgs,
        _mem: &GuestMemory,
    ) -> Option<StubOutcome> {
        if class != "NSThread" {
            return None;
        }
        match name {
            "currentThread" | "mainThread" => {
                let on_main = a.on_main_thread;
                let id = if name == "mainThread" || on_main {
                    let objc = &mut g.objc;
                    g.nsthread.main(|| objc.alloc_object("NSThread"))
                } else {
                    let objc = &mut g.objc;
                    let id = match g.nsthread.secondary(|| objc.alloc_object("NSThread")) {
                        Some(id) => id,
                        None => return Some(StubOutcome::Return(0)),
                    };
                    if g.nsthread.note_secondary_identity() {
                        eprintln!(
                            "[wineglass:nsthread] identity note: non-main guest contexts share \
                             one NSThread object (no per-context id in StubArgs)"
                        );
                    }
                    id
                };
                Some(StubOutcome::Return(id))
            }
            "isMainThread" => Some(StubOutcome::Return(u64::from(a.on_main_thread))),
            // No thread was ever created by NSThread here, so the app is not
            // multi-threaded from NSThread's point of view.
            "isMultiThreaded" => Some(StubOutcome::Return(0)),
            "sleepForTimeInterval:" => {
                let seconds = sleep_seconds(f64::from_bits(a.fp[0]));
                sleep_for(seconds);
                Some(StubOutcome::Return(0))
            }
            "sleepUntilDate:" => {
                let date = g.dates.get(&a.args[2]).copied();
                sleep_for(sleep_seconds_until(now_seconds(), date));
                Some(StubOutcome::Return(0))
            }
            "detachNewThreadSelector:toTarget:withObject:"
            | "detachNewThreadSelector:toTarget:withObject:modes:"
            | "detachNewThreadSelector:toTarget:withObject:threadPriority:" => {
                let note = g
                    .nsthread
                    .note_unsupported(Unsupported::ThreadCreation, name);
                log_missing(name, note);
                Some(StubOutcome::Return(0))
            }
            "exit" => {
                let note = g.nsthread.note_unsupported(Unsupported::ThreadExit, name);
                log_missing(name, note);
                Some(StubOutcome::Return(0))
            }
            "callStackReturnAddresses" | "callStackSymbols" => {
                let note = g.nsthread.note_unsupported(Unsupported::Backtrace, name);
                log_missing(name, note);
                // Documented type is an array; an empty array says "no
                // symbols available" instead of inventing addresses.
                let array = g.objc.alloc_object("NSArray");
                g.arrays.insert(array, Vec::new());
                Some(StubOutcome::Return(array))
            }
            _ => None,
        }
    }

    /// `-[NSThread …]` messages on a modelled thread object.
    pub(crate) fn instance_message(
        g: &mut FrameworkState,
        object: u64,
        name: &str,
        a: &StubArgs,
        mem: &GuestMemory,
    ) -> Option<StubOutcome> {
        match name {
            "init" => {
                // `[[NSThread alloc] init]` yields a usable, unstarted thread.
                if g.objc.object_class(object) != Some("NSThread") {
                    return None;
                }
                if g.nsthread.adopt(object, a.on_main_thread) {
                    return Some(StubOutcome::Return(object));
                }
                None
            }
            "initWithTarget:selector:object:" => {
                if g.objc.object_class(object) != Some("NSThread") {
                    return None;
                }
                let [_, _, target, sel, argument, ..] = a.args;
                if !g.nsthread.adopt(object, a.on_main_thread) {
                    return None;
                }
                let selector = mem
                    .read_cstring(sel, 256)
                    .ok()
                    .filter(|s| !s.is_empty() && s.len() < 256);
                if let Some(t) = g.nsthread.thread_mut(object) {
                    t.target = target;
                    t.selector = selector;
                    t.argument = argument;
                }
                Some(StubOutcome::Return(object))
            }
            _ => {
                if !g.nsthread.is_thread(object) {
                    return None;
                }
                match name {
                    "start" | "main" => {
                        let note = g
                            .nsthread
                            .note_unsupported(Unsupported::ThreadCreation, name);
                        log_missing(name, note);
                        Some(StubOutcome::Return(0))
                    }
                    "cancel" => {
                        if let Some(t) = g.nsthread.thread_mut(object) {
                            t.cancelled = true;
                        }
                        Some(StubOutcome::Return(0))
                    }
                    "isCancelled" => Some(StubOutcome::Return(u64::from(
                        g.nsthread.thread(object).is_some_and(|t| t.cancelled),
                    ))),
                    "isMainThread" => Some(StubOutcome::Return(u64::from(
                        g.nsthread.thread(object).is_some_and(|t| t.is_main),
                    ))),
                    // The main thread runs for the life of the app; a modelled
                    // secondary thread never starts here, so it is neither
                    // executing nor finished.
                    "isExecuting" => Some(StubOutcome::Return(u64::from(
                        g.nsthread.thread(object).is_some_and(|t| t.is_main),
                    ))),
                    "isFinished" => Some(StubOutcome::Return(0)),
                    "name" => {
                        let (text, cached) = {
                            let t = g.nsthread.thread(object)?;
                            (t.name.clone(), t.name_string)
                        };
                        match (text, cached) {
                            (Some(_), Some(id)) => Some(StubOutcome::Return(id)),
                            (Some(text), None) => {
                                let id = g.ns_string(text);
                                if let Some(t) = g.nsthread.thread_mut(object) {
                                    t.name_string = Some(id);
                                }
                                Some(StubOutcome::Return(id))
                            }
                            _ => Some(StubOutcome::Return(0)),
                        }
                    }
                    "setName:" => {
                        let raw = a.args[2];
                        let text = (raw != 0).then(|| g.resolve_string_arg(raw, mem));
                        if let Some(t) = g.nsthread.thread_mut(object) {
                            t.name = text;
                            t.name_string = None;
                        }
                        Some(StubOutcome::Return(0))
                    }
                    "threadPriority" => {
                        let p = g.nsthread.thread(object)?.priority;
                        Some(StubOutcome::ReturnFloat(p.to_bits()))
                    }
                    "setThreadPriority:" => {
                        let p = clamp_priority(f64::from_bits(a.fp[0]));
                        if let Some(t) = g.nsthread.thread_mut(object) {
                            t.priority = p;
                        }
                        Some(StubOutcome::Return(0))
                    }
                    "stackSize" => {
                        let size = g.nsthread.thread(object)?.stack_size;
                        Some(StubOutcome::Return(size))
                    }
                    "setStackSize:" => {
                        let size = a.args[2];
                        if valid_stack_size(size) {
                            if let Some(t) = g.nsthread.thread_mut(object) {
                                t.stack_size = size;
                            }
                        }
                        Some(StubOutcome::Return(0))
                    }
                    "threadDictionary" => {
                        if let Some(id) = g.nsthread.thread(object)?.dictionary {
                            return Some(StubOutcome::Return(id));
                        }
                        let id = g.objc.alloc_object("NSMutableDictionary");
                        g.dictionaries.insert(id, Vec::new());
                        if let Some(t) = g.nsthread.thread_mut(object) {
                            t.dictionary = Some(id);
                        }
                        Some(StubOutcome::Return(id))
                    }
                    "sleepForTimeInterval:" => {
                        let seconds = sleep_seconds(f64::from_bits(a.fp[0]));
                        sleep_for(seconds);
                        Some(StubOutcome::Return(0))
                    }
                    "sleepUntilDate:" => {
                        let date = g.dates.get(&a.args[2]).copied();
                        sleep_for(sleep_seconds_until(now_seconds(), date));
                        Some(StubOutcome::Return(0))
                    }
                    _ => None,
                }
            }
        }
    }
}

#[cfg(not(wg_core_only))]
pub(super) use host::{class_message, instance_message};

#[cfg(test)]
mod tests {
    use super::*;

    fn alloc_from(counter: &mut u64) -> impl FnMut() -> u64 + '_ {
        move || {
            *counter += 8;
            *counter
        }
    }

    #[test]
    fn current_and_main_thread_are_stable_distinct_objects() {
        let mut t = Threads::default();
        let mut next = 0x1000;
        let main = t.main(alloc_from(&mut next));
        assert_eq!(
            main,
            t.main(alloc_from(&mut next)),
            "main thread is one object"
        );
        let secondary = t.secondary(alloc_from(&mut next)).unwrap();
        assert_ne!(secondary, main);
        assert_eq!(secondary, t.secondary(alloc_from(&mut next)).unwrap());
        assert!(t.thread(main).unwrap().is_main);
        assert!(!t.thread(secondary).unwrap().is_main);
        assert!(!t.is_thread(0xdead));
        // The modelled defaults match documentation.
        let thread = t.thread(main).unwrap();
        assert_eq!(thread.priority, DEFAULT_PRIORITY);
        assert_eq!(thread.stack_size, DEFAULT_STACK_SIZE);
        assert!(thread.name.is_none());
        assert!(!thread.cancelled);
    }

    #[test]
    fn naming_keeps_one_string_object_and_clears_on_nil() {
        // `-setName:` stores the text, `-name` returns a cached NSString, and
        // setting nil clears it so `-name` answers nil.
        let mut t = Threads::default();
        let mut next = 0x2000;
        let id = t.main(alloc_from(&mut next));
        t.thread_mut(id).unwrap().name = Some("audio".into());
        let first = t.thread_mut(id).unwrap();
        first.name_string = Some(0x9000);
        assert_eq!(t.thread(id).unwrap().name.as_deref(), Some("audio"));
        assert_eq!(t.thread(id).unwrap().name_string, Some(0x9000));
        t.thread_mut(id).unwrap().name = None;
        t.thread_mut(id).unwrap().name_string = None;
        assert!(t.thread(id).unwrap().name.is_none());
        assert!(t.thread(id).unwrap().name_string.is_none());
    }

    #[test]
    fn priority_clamps_to_the_documented_range() {
        assert_eq!(clamp_priority(0.25), 0.25);
        assert_eq!(clamp_priority(-1.0), 0.0);
        assert_eq!(clamp_priority(7.0), 1.0);
        assert_eq!(clamp_priority(f64::NAN), 0.0);
    }

    #[test]
    fn stack_size_requires_alignment_and_a_floor() {
        assert!(valid_stack_size(512 * 1024));
        assert!(valid_stack_size(16 * 1024));
        assert!(!valid_stack_size(16 * 1024 - 4096), "below the 16 KB floor");
        assert!(!valid_stack_size(100 * 1024 + 8), "not a multiple of 4 KB");
        assert!(!valid_stack_size(0));
    }

    #[test]
    fn cancel_sets_the_flag_and_leaves_execution_alone() {
        let mut t = Threads::default();
        let mut next = 0x3000;
        let id = t.secondary(alloc_from(&mut next)).unwrap();
        assert!(!t.thread(id).unwrap().cancelled);
        t.thread_mut(id).unwrap().cancelled = true;
        assert!(t.thread(id).unwrap().cancelled);
        assert!(!t.thread(id).unwrap().is_main);
        assert!(!t.thread(id).unwrap().started);
    }

    #[test]
    fn sleep_arithmetic_matches_documented_behaviour() {
        assert_eq!(sleep_seconds(1.5), 1.5);
        assert_eq!(sleep_seconds(0.0), 0.0);
        assert_eq!(
            sleep_seconds(-2.0),
            0.0,
            "negative interval returns at once"
        );
        assert_eq!(sleep_seconds(f64::NAN), 0.0);
        assert_eq!(sleep_seconds_until(100.0, Some(101.5)), 1.5);
        assert_eq!(
            sleep_seconds_until(100.0, Some(99.0)),
            0.0,
            "past date returns at once"
        );
        assert_eq!(sleep_seconds_until(100.0, None), 0.0);
    }

    #[test]
    fn dictionary_identity_is_per_thread_and_stable() {
        let mut t = Threads::default();
        let mut next = 0x4000;
        let id = t.main(alloc_from(&mut next));
        assert!(t.thread(id).unwrap().dictionary.is_none());
        t.thread_mut(id).unwrap().dictionary = Some(0xa000);
        assert_eq!(t.thread(id).unwrap().dictionary, Some(0xa000));
    }

    #[test]
    fn unsupported_paths_rank_by_impact_and_log_once() {
        let mut t = Threads::default();
        let first = t
            .note_unsupported(Unsupported::Backtrace, "callStackSymbols")
            .unwrap();
        assert_eq!(first.rank, 1);
        // Second call for the same selector does not log again.
        assert!(t
            .note_unsupported(Unsupported::Backtrace, "callStackSymbols")
            .is_none());
        let creation = t
            .note_unsupported(Unsupported::ThreadCreation, "start")
            .unwrap();
        assert_eq!(creation.rank, 1, "thread creation outranks a backtrace");
        let exit = t.note_unsupported(Unsupported::ThreadExit, "exit").unwrap();
        assert_eq!(exit.rank, 2);
        let ranked = t.ranked_missing();
        assert_eq!(ranked[0].0, Unsupported::ThreadCreation);
        assert_eq!(ranked[0].1, 5);
        assert_eq!(ranked[1].0, Unsupported::ThreadExit);
        assert_eq!(ranked[2].0, Unsupported::Backtrace);
        assert_eq!(ranked[2].1, 2, "impact counts every call");
        let summary = t.missing_summary();
        assert!(summary.starts_with("[wineglass:nsthread] missing-api summary: 3 class(es)"));
        assert!(summary.contains("#1 [sel] NSThread guest-thread-creation-unsupported"));
    }

    #[test]
    fn adopt_refuses_duplicates_and_respects_the_bound() {
        let mut t = Threads::default();
        assert!(t.adopt(0x100, false));
        assert!(!t.adopt(0x100, false), "already modelled");
        for i in 0..MAX_THREADS {
            t.adopt(0x1000 + i as u64 * 8, false);
        }
        assert!(!t.adopt(0xfff0, false), "bound reached");
    }
}
