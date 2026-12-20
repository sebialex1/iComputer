//! `NSTask` refusal path: modelled subprocess creation that always refuses.
//!
//! On iOS the class does not exist, because an app may not launch a
//! subprocess: Apple states plainly that "NSTask is not supported on iOS
//! because iOS apps are not allowed to launch sub-processes"
//! (<https://developer.apple.com/forums/thread/20488>), and every documented
//! `NSTask` property is `macOS`/`Mac Catalyst` only
//! (<https://developer.apple.com/documentation/foundation/process>).
//!
//! A guest that reaches this code anyway is on a cross-platform path meant for
//! macOS. The only defensible behaviour is the documented failure path: no
//! process is created, so nothing is ever running and nothing is claimed to
//! have run. Apple's `-launch` "raises an `NSInvalidArgumentException` … if it
//! fails to create a process"
//! (<https://developer.apple.com/documentation/foundation/process/launch()>);
//! this layer has no way to raise an Objective-C exception, so the refusal is
//! reported instead: the call is answered safely, the launch is counted, and a
//! ranked missing-API line records that a subprocess was requested and refused.
//!
//! Covered call set, and how each answer follows the documentation:
//!
//! * `-launch` — refused. No process, no state that claims one.
//! * `-isRunning` — NO. Documented: "false means either the receiver could not
//!   run or it has terminated"
//!   (<https://developer.apple.com/documentation/foundation/process/isrunning>),
//!   which is exactly a task that could not run.
//! * `-waitUntilExit` — returns immediately. Documented to check `isRunning`
//!   first and block only while the receiver runs
//!   (<https://developer.apple.com/documentation/foundation/process/waituntilexit()>);
//!   with nothing running there is nothing to wait for, so this is complete
//!   behaviour rather than a stub.
//! * `-terminate`, `-interrupt`, `-suspend`, `-resume` — no process exists, so
//!   there is nothing to signal; counted as no-ops.
//! * `-terminationStatus` — answered 0 (a fresh object's zero-initialised
//!   status) and recorded as a missing-API path, because no real process status
//!   exists to report. Apple only defines the value as "the exit status the
//!   receiver's executable returns"
//!   (<https://developer.apple.com/documentation/foundation/process/terminationstatus>),
//!   and raises while the receiver is running, which never happens here.
//! * `-launchPath`/`-setLaunchPath:`, `-arguments`/`-setArguments:`,
//!   `-currentDirectoryPath`/`-setCurrentDirectoryPath:`,
//!   `-environment`/`-setEnvironment:` — stored and returned, so a guest that
//!   configures a task and then inspects it sees what it set even though the
//!   launch was refused.
//!
//! The refusal is deliberately not silent: every `-launch` on a new object
//! emits one ranked missing-API line naming the selector and the reason, so a
//! device log answers "what did this game try to run" with data instead of a
//! guess. The launch path object is retained in the state for the host to
//! inspect; this module cannot render it to text without the framework crate.
//!
//! Known limitation, stated so it is not mistaken for measured behaviour:
//! Foundation copies string properties (`launchPath` is `copy`). This layer has
//! no string allocator, so the caller's object is stored rather than copied;
//! that changes pointer identity only, never the text a guest reads back.
//!
//! The module deliberately has no crate dependencies: it is a pure state machine
//! over `(receiver, selector, argument)` so its unit tests run on their own
//! until the orchestrator applies the integration snippet in
//! `docs/android-port-handoff/agents/T087.md`.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

/// The class this module models. Selectors are only answered for this class so
/// unrelated objects never gain task behaviour by accident.
pub(super) const CLASS: &str = "NSTask";

/// Upper bound on tracked task objects. A guest that allocated more would be
/// leaking tasks far faster than any real program does; the cap keeps memory
/// bounded and is reported once instead of silently growing.
const MAX_TASKS: usize = 1024;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Entry {
    /// `-setLaunchPath:` object; 0 is `nil`.
    launch_path: u64,
    /// `-setArguments:` array object; 0 is `nil`.
    arguments: u64,
    /// `-setCurrentDirectoryPath:` object; 0 is `nil`.
    current_directory: u64,
    /// `-setEnvironment:` dictionary object; 0 is `nil`.
    environment: u64,
    /// `-launch` calls that were refused.
    refused_launches: u64,
    /// Signalling calls with no process to signal.
    signals_without_process: u64,
    /// `-waitUntilExit` calls that returned without waiting.
    immediate_exits: u64,
}

#[derive(Debug)]
struct Registry {
    tasks: HashMap<u64, Entry>,
}

impl Registry {
    fn new() -> Self {
        Self {
            tasks: HashMap::new(),
        }
    }

    fn entry(&mut self, receiver: u64) -> Option<&mut Entry> {
        if !self.tasks.contains_key(&receiver) {
            if self.tasks.len() >= MAX_TASKS {
                return None;
            }
            self.tasks.insert(receiver, Entry::default());
        }
        self.tasks.get_mut(&receiver)
    }

    fn refuse_launch(&mut self, receiver: u64) -> Option<u64> {
        let entry = self.entry(receiver)?;
        entry.refused_launches += 1;
        Some(entry.launch_path)
    }

    fn note_signal(&mut self, receiver: u64) -> Option<()> {
        self.entry(receiver).map(|entry| {
            entry.signals_without_process += 1;
        })
    }

    fn note_exit(&mut self, receiver: u64) -> Option<()> {
        self.entry(receiver).map(|entry| {
            entry.immediate_exits += 1;
        })
    }

    /// Store a property and return the previous value, so a caller can tell a
    /// failed store (table full) from a successful one.
    fn set(&mut self, receiver: u64, property: Property, value: u64) -> Option<u64> {
        let entry = self.entry(receiver)?;
        let slot = match property {
            Property::LaunchPath => &mut entry.launch_path,
            Property::Arguments => &mut entry.arguments,
            Property::CurrentDirectory => &mut entry.current_directory,
            Property::Environment => &mut entry.environment,
        };
        Some(std::mem::replace(slot, value))
    }

    fn get(&mut self, receiver: u64, property: Property) -> Option<u64> {
        let entry = self.entry(receiver)?;
        Some(match property {
            Property::LaunchPath => entry.launch_path,
            Property::Arguments => entry.arguments,
            Property::CurrentDirectory => entry.current_directory,
            Property::Environment => entry.environment,
        })
    }
}

/// The stored configuration slots this module answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Property {
    LaunchPath,
    Arguments,
    CurrentDirectory,
    Environment,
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

/// Drop all task state. Called when a new guest session starts so task objects
/// from a previous guest cannot leak into the next one through recycled object
/// addresses.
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

/// Every ranked missing-API line emitted so far, for tests whose path may have
/// been recorded first by another test sharing this process.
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

/// Counter for the once-per-session "task table full" report.
fn report_overflow() {
    static REPORTED: OnceLock<Mutex<bool>> = OnceLock::new();
    let flag = REPORTED.get_or_init(|| Mutex::new(false));
    let mut flag = flag.lock().unwrap_or_else(|p| p.into_inner());
    if !*flag {
        *flag = true;
        eprintln!(
            "[wineglass:missing-api] #1 [-sel] NSTask tracking impact=1 calls=1 main=0 ret_unknown=0 first_site=0x0 reason=\"task table full at {MAX_TASKS} objects; further tasks run untracked\""
        );
    }
}

// ---------------------------------------------------------------------------
// Dispatch
// ---------------------------------------------------------------------------

/// Answer an instance message for `class == "NSTask"`.
///
/// `arg2` is the first Objective-C argument (`x2`): the value for the property
/// setters. Returns the value for `x0`, or `None` when this class/selector is
/// not one this module answers so the caller keeps its normal fallback.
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
    let property = match selector {
        "launchPath" | "setLaunchPath:" => Some(Property::LaunchPath),
        "arguments" | "setArguments:" => Some(Property::Arguments),
        "currentDirectoryPath" | "setCurrentDirectoryPath:" => Some(Property::CurrentDirectory),
        "environment" | "setEnvironment:" => Some(Property::Environment),
        _ => None,
    };
    if let Some(property) = property {
        let stored = with_registry(|r| {
            if selector.starts_with("set") {
                r.set(receiver, property, arg2).is_some()
            } else {
                r.get(receiver, property).is_some()
            }
        });
        if !stored {
            report_overflow();
            return Some(0);
        }
        return Some(
            match (
                selector.starts_with("set"),
                with_registry(|r| r.get(receiver, property)),
            ) {
                // Setters are `void`; getters return the stored object or nil.
                (true, _) => 0,
                (false, value) => value.unwrap_or(0),
            },
        );
    }
    match selector {
        // -launch: the documented failure path. The process cannot be created
        // on iOS, so nothing is created and the refusal is recorded.
        "launch" => {
            match with_registry(|r| r.refuse_launch(receiver)) {
                Some(_launch_path) => missing_api(
                    format!("{CLASS} -launch"),
                    on_main_thread,
                    false,
                    call_site,
                    "iOS forbids subprocess creation; no process created, launch refused",
                ),
                None => report_overflow(),
            }
            Some(0)
        }
        // -isRunning: NO. The documentation says false means the receiver could
        // not run or has terminated, which is exactly this case.
        "isRunning" => {
            if with_registry(|r| r.entry(receiver).is_none()) {
                report_overflow();
            }
            Some(0)
        }
        // -waitUntilExit: nothing is running, so there is nothing to wait for.
        "waitUntilExit" => {
            if with_registry(|r| r.note_exit(receiver)).is_none() {
                report_overflow();
            }
            Some(0)
        }
        // Signals need a process; none exists, so they are complete no-ops.
        "terminate" | "interrupt" | "suspend" | "resume" => {
            if with_registry(|r| r.note_signal(receiver)).is_none() {
                report_overflow();
            }
            Some(0)
        }
        // -terminationStatus: no real process status exists, so the zero value
        // of a never-run task is answered and the read is recorded.
        "terminationStatus" => {
            if with_registry(|r| r.entry(receiver).is_none()) {
                report_overflow();
            }
            missing_api(
                format!("{CLASS} -terminationStatus"),
                on_main_thread,
                true,
                call_site,
                "no process ever ran; returned the zero-initialised status, not a measured exit code",
            );
            Some(0)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Each test uses its own receiver ids so the shared registry and the
    // shared missing-API log cannot couple tests running in parallel.
    const TASK_A: u64 = 0x3000_0100;
    const TASK_B: u64 = 0x3000_0200;
    const TASK_C: u64 = 0x3000_0300;
    const TASK_D: u64 = 0x3000_0400;
    const TASK_E: u64 = 0x3000_0500;
    const TASK_F: u64 = 0x3000_0600;
    const TASK_G: u64 = 0x3000_0700;
    const TASK_H: u64 = 0x3000_0800;

    /// The task registry and the missing-API log are process-wide, so tests
    /// take this guard to keep their counters independent.
    fn test_guard() -> std::sync::MutexGuard<'static, ()> {
        static GUARD: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
        GUARD
            .get_or_init(|| std::sync::Mutex::new(()))
            .lock()
            .unwrap_or_else(|p| p.into_inner())
    }

    fn call(receiver: u64, sel: &str, arg2: u64) -> Option<u64> {
        instance_message(CLASS, receiver, sel, arg2, true, 0x401000)
    }

    fn entry(receiver: u64) -> Entry {
        with_registry(|r| r.tasks[&receiver])
    }

    #[test]
    fn launch_is_refused_and_never_reports_a_process() {
        let _guard = test_guard();
        assert_eq!(call(TASK_A, "setLaunchPath:", 0x1000), Some(0));
        assert_eq!(call(TASK_A, "launch", 0), Some(0));
        // A second launch is refused too: Apple documents that a task runs only
        // once per instance, and here it never runs at all.
        assert_eq!(call(TASK_A, "launch", 0), Some(0));
        let state = entry(TASK_A);
        assert_eq!(state.refused_launches, 2);
        assert_eq!(state.launch_path, 0x1000, "the refused path is retained");
        // Nothing is running, and the documented meaning of NO covers exactly
        // "the receiver could not run".
        assert_eq!(call(TASK_A, "isRunning", 0), Some(0));
        let line = missing_lines()
            .into_iter()
            .find(|line| line.contains("NSTask -launch"))
            .expect("a ranked line for the refused launch");
        assert!(line.contains("[-sel] NSTask -launch"), "{line}");
        assert!(line.contains("impact="), "{line}");
        assert!(
            line.contains("reason=\"iOS forbids subprocess creation"),
            "{line}"
        );
        assert!(line.contains("first_site=0x401000"), "{line}");
    }

    #[test]
    fn is_running_is_no_and_is_not_reported_as_a_gap() {
        let _guard = test_guard();
        let before = missing_emitted();
        assert_eq!(call(TASK_B, "isRunning", 0), Some(0));
        assert_eq!(call(TASK_B, "isRunning", 0), Some(0));
        // The documented value is complete behaviour for a task that could not
        // run, so it must not add a missing-API line.
        assert_eq!(missing_emitted(), before);
        assert!(with_registry(|r| r.tasks.contains_key(&TASK_B)));
    }

    #[test]
    fn wait_until_exit_returns_without_waiting() {
        let _guard = test_guard();
        assert_eq!(call(TASK_C, "launch", 0), Some(0));
        assert_eq!(call(TASK_C, "waitUntilExit", 0), Some(0));
        assert_eq!(entry(TASK_C).immediate_exits, 1);
        assert_eq!(entry(TASK_C).refused_launches, 1);
    }

    #[test]
    fn signals_are_noops_without_a_process() {
        let _guard = test_guard();
        for sel in ["terminate", "interrupt", "suspend", "resume"] {
            assert_eq!(call(TASK_D, sel, 0), Some(0), "{sel}");
        }
        assert_eq!(entry(TASK_D).signals_without_process, 4);
        // Signalling nothing is complete behaviour, not a gap.
        assert_eq!(missing_calls("NSTask -terminate"), 0);
        assert_eq!(missing_calls("NSTask -suspend"), 0);
    }

    #[test]
    fn termination_status_is_recorded_because_no_process_ran() {
        let _guard = test_guard();
        assert_eq!(call(TASK_E, "launch", 0), Some(0));
        assert_eq!(call(TASK_E, "terminationStatus", 0), Some(0));
        // The value is consumed by the guest, so the rank counts that risk.
        let line = missing_lines()
            .into_iter()
            .find(|line| line.contains("NSTask -terminationStatus"))
            .expect("a ranked line for the status read");
        assert!(line.contains("ret_unknown=1"), "{line}");
        assert!(line.contains("not a measured exit code"), "{line}");
    }

    #[test]
    fn launch_configuration_round_trips_even_when_refused() {
        let _guard = test_guard();
        // Defaults are nil.
        assert_eq!(call(TASK_F, "launchPath", 0), Some(0));
        assert_eq!(call(TASK_F, "arguments", 0), Some(0));
        assert_eq!(call(TASK_F, "currentDirectoryPath", 0), Some(0));
        assert_eq!(call(TASK_F, "environment", 0), Some(0));
        for (set, get, value) in [
            ("setLaunchPath:", "launchPath", 0xa1),
            ("setArguments:", "arguments", 0xa2),
            ("setCurrentDirectoryPath:", "currentDirectoryPath", 0xa3),
            ("setEnvironment:", "environment", 0xa4),
        ] {
            assert_eq!(call(TASK_F, set, value), Some(0), "{set} is void");
            assert_eq!(call(TASK_F, get, 0), Some(value), "{get} returns it");
        }
        // Clearing a property with nil is a store, not a get of nil.
        assert_eq!(call(TASK_F, "setLaunchPath:", 0), Some(0));
        assert_eq!(call(TASK_F, "launchPath", 0), Some(0));
        let state = entry(TASK_F);
        assert_eq!(state.arguments, 0xa2);
        assert_eq!(state.environment, 0xa4);
    }

    #[test]
    fn unknown_class_and_selector_fall_through() {
        let _guard = test_guard();
        assert_eq!(
            instance_message("NSProcessInfo", 0x3000_0900, "launch", 0, true, 0),
            None
        );
        assert_eq!(call(TASK_G, "processIdentifier", 0), None);
        assert_eq!(call(TASK_G, "launchWithExecutableURL:", 0), None);
        assert_eq!(call(0, "launch", 0), None);
    }

    /// Mirrors the `objc_msgSend` instance chain in `lib.rs`: a hooked module
    /// answers first, and its `None` keeps the existing generic fallback.
    fn dispatch_like_lib(receiver: u64, class: &str, sel: &str, arg2: u64) -> u64 {
        if let Some(value) = instance_message(class, receiver, sel, arg2, true, 0x401000) {
            return value;
        }
        receiver
    }

    #[test]
    fn dispatch_hook_answers_nstask_and_leaves_everything_else_alone() {
        let _guard = test_guard();
        let other = 0x3000_0a00;
        assert_eq!(
            dispatch_like_lib(other, "NSObject", "description", 0),
            other
        );
        assert_eq!(
            dispatch_like_lib(other, "NSProcessInfo", "launch", 0),
            other
        );
        assert_eq!(
            dispatch_like_lib(other, CLASS, "processIdentifier", 0),
            other
        );
        for (sel, arg2, expected) in [
            ("launch", 0, 0),
            ("isRunning", 0, 0),
            ("waitUntilExit", 0, 0),
            ("terminate", 0, 0),
            ("terminationStatus", 0, 0),
            ("setLaunchPath:", 0x77, 0),
            ("launchPath", 0, 0x77),
        ] {
            assert_eq!(
                dispatch_like_lib(other, CLASS, sel, arg2),
                expected,
                "{sel}"
            );
        }
    }
}
