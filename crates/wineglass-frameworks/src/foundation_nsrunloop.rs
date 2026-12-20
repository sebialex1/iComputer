//! NSRunLoop semantics for guest games.
//!
//! The guest is a single-threaded interpreter driven by the host frame loop,
//! so a run loop never owns the thread here. What this module provides is the
//! observable run-loop contract: stable `currentRunLoop`/`mainRunLoop`
//! identity, mode-aware source sets, timer and perform-selector scheduling,
//! `limitDateForMode:` prediction, and the documented one-pass behaviour of
//! `runMode:beforeDate:` / `acceptInputForMode:beforeDate:` including the
//! "returns immediately when nothing is attached" rule.
//!
//! Selectors whose semantics need to block the calling thread
//! (`run`, `runUntilDate:`, a `runMode:beforeDate:` with a future deadline
//! and no due source) cannot be honoured on a host-driven guest thread.
//! Those paths deliver the safe value, record a ranked missing-API entry, and
//! leave the source set intact so the next host-driven call makes progress.
//!
//! The `engine` module below is dependency-free (std only) so its tests run
//! against the exact semantics the dispatch layer uses.

use std::collections::HashMap;

use super::*;

#[allow(dead_code)]
mod engine {
    /// Upper bound on attached run-loop sources; a runaway guest that keeps
    /// adding timers must not grow host memory without limit.
    pub const MAX_SOURCES: usize = 512;

    /// Mode names as `CFString`/`NSString` values carry them.
    pub const DEFAULT_MODE: &str = "kCFRunLoopDefaultMode";
    pub const COMMON_MODES: &str = "kCFRunLoopCommonModes";
    pub const TRACKING_MODE: &str = "UITrackingRunLoopMode";
    const EVENT_TRACKING_MODE: &str = "NSEventTrackingRunLoopMode";
    const MODAL_MODE: &str = "NSModalPanelRunLoopMode";

    /// Which run loop a class accessor asks for.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Role {
        Main,
        Background,
    }

    /// A callback the loop owes to the guest: `target` should receive
    /// `selector` with one object argument.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub enum Action {
        Guest {
            target: u64,
            selector: u64,
            argument: u64,
        },
    }

    /// One attached timer. `interval == 0` is a one-shot.
    #[derive(Clone, Debug, PartialEq)]
    pub struct Timer {
        pub id: u64,
        pub fire_at: f64,
        pub interval: f64,
        pub target: u64,
        pub selector: u64,
        pub mode: String,
    }

    /// One queue of `performSelector:target:argument:order:modes:`.
    #[derive(Clone, Debug, PartialEq)]
    pub struct Perform {
        pub target: u64,
        pub selector: u64,
        pub argument: u64,
        pub order: i64,
        pub modes: Vec<String>,
    }

    /// What one pass of the loop produced.
    #[derive(Clone, Debug, Default, PartialEq)]
    pub struct Step {
        /// Callbacks in dispatch order. The dispatch layer hands back the
        /// first one per message and keeps the rest for the next pass.
        pub actions: Vec<Action>,
        /// Documented `runMode:beforeDate:` result: YES only when a source
        /// was actually processed.
        pub handled: bool,
    }

    /// `CFRunLoopMode` matching. A source scheduled for the running mode
    /// fires; a source scheduled in the common-modes pseudo-mode fires in
    /// every mode that belongs to the common set, and vice versa.
    pub fn mode_matches(scheduled: &str, running: &str) -> bool {
        if scheduled == running {
            return true;
        }
        let is_common_member = |mode: &str| {
            matches!(
                mode,
                DEFAULT_MODE | TRACKING_MODE | EVENT_TRACKING_MODE | MODAL_MODE
            )
        };
        if running == COMMON_MODES {
            return is_common_member(scheduled);
        }
        if scheduled == COMMON_MODES {
            return is_common_member(running);
        }
        false
    }

    fn mode_in(modes: &[String], running: &str) -> bool {
        modes.iter().any(|m| mode_matches(m, running))
    }

    /// Per-run-loop source bookkeeping and the mode stack.
    #[derive(Debug, Clone, Default)]
    pub struct Engine {
        timers: Vec<Timer>,
        ports: Vec<(u64, String)>,
        performs: Vec<Perform>,
        current_mode: Option<String>,
        stopped: bool,
    }

    impl Engine {
        pub fn timer_count(&self) -> usize {
            self.timers.len()
        }

        pub fn port_count(&self) -> usize {
            self.ports.len()
        }

        pub fn perform_count(&self) -> usize {
            self.performs.len()
        }

        /// Attach (or replace by id) a timer. Returns false when the source
        /// table is full.
        pub fn add_timer(&mut self, timer: Timer) -> bool {
            if let Some(slot) = self.timers.iter_mut().find(|t| t.id == timer.id) {
                *slot = timer;
                return true;
            }
            if self.timers.len() + self.ports.len() >= MAX_SOURCES {
                return false;
            }
            self.timers.push(timer);
            true
        }

        pub fn remove_timer(&mut self, id: u64) -> bool {
            let before = self.timers.len();
            self.timers.retain(|t| t.id != id);
            self.timers.len() != before
        }

        pub fn add_port(&mut self, id: u64, mode: &str) -> bool {
            if self.ports.iter().any(|(p, _)| *p == id) {
                return true;
            }
            if self.timers.len() + self.ports.len() >= MAX_SOURCES {
                return false;
            }
            self.ports.push((id, mode.to_string()));
            true
        }

        pub fn remove_port(&mut self, id: u64) -> bool {
            let before = self.ports.len();
            self.ports.retain(|(p, _)| *p != id);
            self.ports.len() != before
        }

        pub fn perform(&mut self, perform: Perform) -> bool {
            if self.performs.len() >= MAX_SOURCES {
                return false;
            }
            self.performs.push(perform);
            true
        }

        /// Drop queued performs that match on all three of target, selector
        /// and argument.
        pub fn cancel_perform(&mut self, target: u64, selector: u64, argument: u64) -> bool {
            let before = self.performs.len();
            self.performs.retain(|p| {
                !(p.target == target && p.selector == selector && p.argument == argument)
            });
            self.performs.len() != before
        }

        /// Documented `limitDateForMode:`: the date of the earliest timer
        /// that can fire in `mode`, or `None` when the mode has no timers.
        pub fn limit_date(&self, mode: &str) -> Option<f64> {
            self.timers
                .iter()
                .filter(|t| mode_matches(&t.mode, mode))
                .map(|t| t.fire_at)
                .reduce(f64::min)
        }

        /// Whether anything at all can deliver in `mode`. Used for the
        /// documented early exit of `runMode:beforeDate:`.
        pub fn has_sources(&self, mode: &str) -> bool {
            self.timers.iter().any(|t| mode_matches(&t.mode, mode))
                || self.ports.iter().any(|(_, m)| mode_matches(m, mode))
                || self.performs.iter().any(|p| mode_in(&p.modes, mode))
        }

        /// One pass. Fires every timer and queued perform that is due at
        /// `now` in `mode`; `input_only` skips timers the way
        /// `acceptInputForMode:beforeDate:` does.
        ///
        /// Ports never deliver on their own: they are host input and the
        /// host has none to offer, so a pass with only ports attached
        /// reports no handling.
        pub fn step(&mut self, mode: &str, now: f64, input_only: bool) -> Step {
            if self.stopped {
                self.stopped = false;
                return Step::default();
            }
            if !self.has_sources(mode) {
                return Step::default();
            }

            let mut actions = Vec::new();
            let mut due: Vec<Timer> = Vec::new();
            if !input_only {
                for timer in &self.timers {
                    if mode_matches(&timer.mode, mode) && timer.fire_at <= now {
                        due.push(timer.clone());
                    }
                }
            }
            due.sort_by(|a, b| {
                a.fire_at
                    .partial_cmp(&b.fire_at)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then(a.id.cmp(&b.id))
            });
            for mut timer in due {
                actions.push(Action::Guest {
                    target: timer.target,
                    selector: timer.selector,
                    argument: timer.id,
                });
                if timer.interval > 0.0 {
                    // Keep cadence: skip slots already missed instead of
                    // replaying them, so a stalled host does not fire a
                    // burst of callbacks.
                    let behind = ((now - timer.fire_at) / timer.interval).floor();
                    timer.fire_at += timer.interval * (behind + 1.0);
                    if let Some(slot) = self.timers.iter_mut().find(|t| t.id == timer.id) {
                        *slot = timer;
                    }
                } else if let Some(pos) = self.timers.iter().position(|t| t.id == timer.id) {
                    self.timers.remove(pos);
                }
            }

            if !input_only {
                let mut ready: Vec<Perform> = self
                    .performs
                    .iter()
                    .filter(|p| mode_in(&p.modes, mode))
                    .cloned()
                    .collect();
                ready.sort_by_key(|p| p.order);
                for perform in ready {
                    actions.push(Action::Guest {
                        target: perform.target,
                        selector: perform.selector,
                        argument: perform.argument,
                    });
                    if let Some(pos) = self.performs.iter().position(|p| *p == perform) {
                        self.performs.remove(pos);
                    }
                }
            }

            Step {
                handled: !actions.is_empty(),
                actions,
            }
        }

        /// Enter/leave the mode a nested `runMode:beforeDate:` runs in.
        pub fn enter_mode(&mut self, mode: &str) {
            self.current_mode = Some(mode.to_string());
        }

        pub fn leave_mode(&mut self) {
            self.current_mode = None;
        }

        pub fn current_mode(&self) -> Option<&str> {
            self.current_mode.as_deref()
        }

        /// `CFRunLoopStop` asks the next pass to end.
        pub fn stop(&mut self) {
            self.stopped = true;
        }
    }

    /// Stable identity for `currentRunLoop` / `mainRunLoop`. Kept separate
    /// from object allocation so the identity rules are testable.
    #[derive(Debug, Clone, Default)]
    pub struct Loops {
        pub main: Option<u64>,
        pub background: Option<u64>,
    }

    impl Loops {
        /// Adopt an id another module already handed out for the main loop
        /// (the display-link owner keeps its own handle).
        pub fn adopt_main(&mut self, id: Option<u64>) {
            if let Some(id) = id {
                self.main = Some(id);
            }
        }

        /// The run loop for `role`, allocating through `alloc` on first use.
        pub fn resolve(&mut self, role: Role, mut alloc: impl FnMut() -> u64) -> u64 {
            let slot = match role {
                Role::Main => &mut self.main,
                Role::Background => &mut self.background,
            };
            match *slot {
                Some(id) => id,
                None => {
                    let id = alloc();
                    *slot = Some(id);
                    id
                }
            }
        }
    }

    /// Ranked missing-API accounting for this module. Kept here (rather than
    /// in the shared log) so the ranking is unit-testable and the module can
    /// report without a host handle.
    #[derive(Debug, Clone, Default)]
    pub struct Missing {
        entries: Vec<(String, u64)>,
    }

    impl Missing {
        /// Record one hit; returns true the first time this name is seen so
        /// the caller can log once.
        pub fn record(&mut self, name: &str) -> bool {
            if let Some(entry) = self.entries.iter_mut().find(|(n, _)| n == name) {
                entry.1 += 1;
                return false;
            }
            self.entries.push((name.to_string(), 1));
            true
        }

        pub fn calls(&self, name: &str) -> u64 {
            self.entries
                .iter()
                .find(|(n, _)| n == name)
                .map(|(_, c)| *c)
                .unwrap_or(0)
        }

        /// Entries ordered by impact (calls, ties broken by name) so the
        /// printed rank is stable.
        pub fn ranked(&self) -> Vec<(String, u64)> {
            let mut ranked = self.entries.clone();
            ranked.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
            ranked
        }

        /// A single ranked line for `name`, e.g.
        /// `rank=#1 NSRunLoop run calls=3 impact=3`.
        pub fn line(&self, name: &str) -> String {
            let ranked = self.ranked();
            match ranked.iter().position(|(n, _)| n == name) {
                Some(index) => {
                    let calls = ranked[index].1;
                    format!(
                        "rank=#{} NSRunLoop {} calls={} impact={}",
                        index + 1,
                        name,
                        calls,
                        calls
                    )
                }
                None => format!("rank=#- NSRunLoop {name} calls=0 impact=0"),
            }
        }

        pub fn is_empty(&self) -> bool {
            self.entries.is_empty()
        }
    }

    /// Documented NSRunLoop API that this layer recognises but cannot honour
    /// on a host-driven thread. Recording these keeps the gap visible instead
    /// of silently returning a fabricated result.
    pub const BLOCKING_API: &[&str] = &[
        "run",
        "runUntilDate:",
        "runMode:beforeDate:",
        "acceptInputForMode:beforeDate:",
        "performBlock:",
        "performInModes:block:",
    ];

    /// Whether `name` is a run-loop API whose blocking form is unsupported.
    pub fn is_blocking_api(name: &str) -> bool {
        BLOCKING_API.contains(&name)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn timer(id: u64, fire_at: f64, interval: f64, mode: &str) -> Timer {
            Timer {
                id,
                fire_at,
                interval,
                target: 0x1000 + id,
                selector: 0x40,
                mode: mode.to_string(),
            }
        }

        #[test]
        fn mode_matching_follows_common_modes_rules() {
            assert!(mode_matches(DEFAULT_MODE, DEFAULT_MODE));
            assert!(!mode_matches(DEFAULT_MODE, TRACKING_MODE));
            // A source in common modes fires while any common member runs.
            assert!(mode_matches(COMMON_MODES, DEFAULT_MODE));
            assert!(mode_matches(COMMON_MODES, TRACKING_MODE));
            // And a source in a common member fires while common modes run.
            assert!(mode_matches(DEFAULT_MODE, COMMON_MODES));
            assert!(mode_matches(MODAL_MODE, COMMON_MODES));
            // A private mode is not part of the common set.
            assert!(!mode_matches("com.example.private", COMMON_MODES));
            assert!(!mode_matches("com.example.private", DEFAULT_MODE));
        }

        #[test]
        fn current_run_loop_identity_is_stable_per_role() {
            let mut loops = Loops::default();
            let mut next = 0x100;
            let mut alloc = || {
                next += 8;
                next
            };
            let main = loops.resolve(Role::Main, &mut alloc);
            let main_again = loops.resolve(Role::Main, &mut alloc);
            let background = loops.resolve(Role::Background, &mut alloc);
            let background_again = loops.resolve(Role::Background, &mut alloc);
            assert_eq!(main, 0x108);
            assert_eq!(main_again, main);
            assert_eq!(background, 0x110);
            assert_eq!(background_again, background);
            assert_ne!(main, background);
        }

        #[test]
        fn main_loop_adopts_an_existing_display_link_handle() {
            let mut loops = Loops::default();
            loops.adopt_main(Some(0x40));
            let mut allocated = false;
            let id = loops.resolve(Role::Main, || {
                allocated = true;
                0x48
            });
            assert_eq!(id, 0x40);
            assert!(!allocated, "adopted id must not allocate a second loop");
        }

        #[test]
        fn empty_mode_returns_immediately_without_handling() {
            let mut engine = Engine::default();
            assert!(!engine.has_sources(DEFAULT_MODE));
            let step = engine.step(DEFAULT_MODE, 10.0, false);
            assert!(!step.handled);
            assert!(step.actions.is_empty());
            assert_eq!(engine.limit_date(DEFAULT_MODE), None);
        }

        #[test]
        fn due_timer_fires_once_and_one_shot_is_removed() {
            let mut engine = Engine::default();
            assert!(engine.add_timer(timer(1, 5.0, 0.0, DEFAULT_MODE)));
            assert!(!engine.step(DEFAULT_MODE, 4.0, false).handled);
            let step = engine.step(DEFAULT_MODE, 5.0, false);
            assert!(step.handled);
            assert_eq!(
                step.actions,
                vec![Action::Guest {
                    target: 0x1001,
                    selector: 0x40,
                    argument: 1
                }]
            );
            assert_eq!(engine.timer_count(), 0);
            assert!(!engine.step(DEFAULT_MODE, 6.0, false).handled);
        }

        #[test]
        fn repeating_timer_rearms_and_skips_missed_slots() {
            let mut engine = Engine::default();
            assert!(engine.add_timer(timer(7, 1.0, 0.5, DEFAULT_MODE)));
            let first = engine.step(DEFAULT_MODE, 1.0, false);
            assert_eq!(first.actions.len(), 1);
            assert!(!engine.step(DEFAULT_MODE, 1.2, false).handled);
            // A 3.0 stall covers slots 1.5/2.0/2.5/3.0: one dispatch, no burst.
            let late = engine.step(DEFAULT_MODE, 3.0, false);
            assert_eq!(late.actions.len(), 1);
            assert!(!engine.step(DEFAULT_MODE, 3.2, false).handled);
        }

        #[test]
        fn timers_only_fire_in_a_matching_mode() {
            let mut engine = Engine::default();
            assert!(engine.add_timer(timer(2, 1.0, 0.0, TRACKING_MODE)));
            assert!(!engine.step(DEFAULT_MODE, 2.0, false).handled);
            assert_eq!(engine.timer_count(), 1);
            assert!(engine.step(TRACKING_MODE, 2.0, false).handled);
        }

        #[test]
        fn common_modes_timer_fires_in_tracking_and_default() {
            let mut engine = Engine::default();
            assert!(engine.add_timer(timer(3, 1.0, 0.0, COMMON_MODES)));
            assert!(engine.step(TRACKING_MODE, 1.0, false).handled);
            assert!(engine.add_timer(timer(4, 1.0, 0.0, COMMON_MODES)));
            assert!(engine.step(DEFAULT_MODE, 1.0, false).handled);
        }

        #[test]
        fn accept_input_only_pass_skips_timers_but_still_reports_sources() {
            let mut engine = Engine::default();
            assert!(engine.add_timer(timer(5, 1.0, 0.0, DEFAULT_MODE)));
            assert!(engine.has_sources(DEFAULT_MODE));
            let step = engine.step(DEFAULT_MODE, 2.0, true);
            assert!(!step.handled);
            assert!(step.actions.is_empty());
            assert_eq!(engine.timer_count(), 1);
        }

        #[test]
        fn limit_date_reports_earliest_timer_in_mode() {
            let mut engine = Engine::default();
            assert!(engine.add_timer(timer(1, 9.0, 0.0, DEFAULT_MODE)));
            assert!(engine.add_timer(timer(2, 3.0, 0.0, DEFAULT_MODE)));
            assert!(engine.add_timer(timer(3, 1.0, 0.0, TRACKING_MODE)));
            assert_eq!(engine.limit_date(DEFAULT_MODE), Some(3.0));
            assert_eq!(engine.limit_date(TRACKING_MODE), Some(1.0));
            assert_eq!(engine.limit_date("com.example.private"), None);
        }

        #[test]
        fn ports_are_sources_that_never_deliver_payload() {
            let mut engine = Engine::default();
            assert!(engine.add_port(0x900, DEFAULT_MODE));
            assert_eq!(engine.port_count(), 1);
            assert!(engine.has_sources(DEFAULT_MODE));
            let step = engine.step(DEFAULT_MODE, 1.0, false);
            assert!(!step.handled);
            assert!(engine.remove_port(0x900));
            assert!(!engine.remove_port(0x900));
            assert!(!engine.has_sources(DEFAULT_MODE));
        }

        #[test]
        fn perform_selector_runs_in_order_and_cancels_by_identity() {
            let mut engine = Engine::default();
            let perform = |order: i64, target: u64| Perform {
                target,
                selector: 0x50,
                argument: 0,
                order,
                modes: vec![DEFAULT_MODE.to_string()],
            };
            assert!(engine.perform(perform(2, 0x20)));
            assert!(engine.perform(perform(1, 0x10)));
            let step = engine.step(DEFAULT_MODE, 1.0, false);
            assert_eq!(
                step.actions,
                vec![
                    Action::Guest {
                        target: 0x10,
                        selector: 0x50,
                        argument: 0
                    },
                    Action::Guest {
                        target: 0x20,
                        selector: 0x50,
                        argument: 0
                    }
                ]
            );
            assert_eq!(engine.perform_count(), 0);

            assert!(engine.perform(perform(0, 0x30)));
            assert!(engine.cancel_perform(0x30, 0x50, 0));
            assert!(!engine.cancel_perform(0x30, 0x50, 0));
            assert!(!engine.has_sources(DEFAULT_MODE));
        }

        #[test]
        fn performs_are_mode_scoped() {
            let mut engine = Engine::default();
            assert!(engine.perform(Perform {
                target: 0x10,
                selector: 0x50,
                argument: 0,
                order: 0,
                modes: vec![TRACKING_MODE.to_string()],
            }));
            assert!(!engine.step(DEFAULT_MODE, 1.0, false).handled);
            assert!(engine.step(TRACKING_MODE, 1.0, false).handled);
        }

        #[test]
        fn nested_run_records_and_clears_current_mode() {
            let mut engine = Engine::default();
            assert_eq!(engine.current_mode(), None);
            engine.enter_mode(DEFAULT_MODE);
            assert_eq!(engine.current_mode(), Some(DEFAULT_MODE));
            engine.leave_mode();
            assert_eq!(engine.current_mode(), None);
        }

        #[test]
        fn stopped_loop_drops_the_next_pass_once() {
            let mut engine = Engine::default();
            assert!(engine.add_timer(timer(1, 1.0, 0.0, DEFAULT_MODE)));
            engine.stop();
            let step = engine.step(DEFAULT_MODE, 5.0, false);
            assert!(!step.handled);
            assert_eq!(engine.timer_count(), 1, "stop must not discard sources");
            assert!(engine.step(DEFAULT_MODE, 5.0, false).handled);
        }

        #[test]
        fn source_table_is_bounded() {
            let mut engine = Engine::default();
            for id in 0..MAX_SOURCES as u64 {
                assert!(engine.add_timer(timer(id, 1.0, 0.0, DEFAULT_MODE)));
            }
            assert!(!engine.add_timer(timer(9999, 1.0, 0.0, DEFAULT_MODE)));
            assert!(!engine.add_port(0x900, DEFAULT_MODE));
        }

        #[test]
        fn replacing_a_timer_by_id_keeps_one_slot() {
            let mut engine = Engine::default();
            assert!(engine.add_timer(timer(1, 1.0, 0.0, DEFAULT_MODE)));
            assert!(engine.add_timer(timer(1, 2.0, 0.0, DEFAULT_MODE)));
            assert_eq!(engine.timer_count(), 1);
            assert_eq!(engine.limit_date(DEFAULT_MODE), Some(2.0));
            assert!(engine.remove_timer(1));
            assert_eq!(engine.timer_count(), 0);
        }

        #[test]
        fn missing_api_ranking_orders_by_calls_then_name() {
            let mut missing = Missing::default();
            assert!(missing.record("run"));
            missing.record("run");
            missing.record("run");
            assert!(missing.record("performBlock:"));
            missing.record("performBlock:");
            assert!(!missing.is_empty());
            assert_eq!(missing.calls("run"), 3);
            assert_eq!(
                missing.ranked(),
                vec![("run".to_string(), 3), ("performBlock:".to_string(), 2)]
            );
            assert_eq!(
                missing.line("run"),
                "rank=#1 NSRunLoop run calls=3 impact=3"
            );
            assert_eq!(
                missing.line("performBlock:"),
                "rank=#2 NSRunLoop performBlock: calls=2 impact=2"
            );
            assert_eq!(
                missing.line("never-seen"),
                "rank=#- NSRunLoop never-seen calls=0 impact=0"
            );
            assert!(is_blocking_api("runUntilDate:"));
            assert!(!is_blocking_api("limitDateForMode:"));
        }
    }
}

/// A timer the NSTimer implementation has described to us. The run loop owns
/// scheduling; the timer owner owns identity and invalidation.
#[derive(Clone, Debug)]
pub(super) struct TimerMeta {
    pub fire_at: f64,
    pub interval: f64,
    pub target: u64,
    pub selector: u64,
}

/// Everything this module keeps per `FrameworkState`.
#[derive(Debug, Clone, Default)]
pub(super) struct RunLoops {
    loops: engine::Loops,
    engines: HashMap<u64, engine::Engine>,
    timers: HashMap<u64, TimerMeta>,
    missing: engine::Missing,
}

impl RunLoops {
    fn engine(&mut self, object: u64) -> &mut engine::Engine {
        self.engines.entry(object).or_default()
    }

    /// Record an unsupported path and log its ranked line the first time it
    /// is seen. One line per distinct gap keeps the log readable while the
    /// ranking reflects real call counts.
    fn note_missing(&mut self, name: &str) {
        let first = self.missing.record(name);
        if first {
            eprintln!(
                "[wineglass:nsrunloop] missing-api {}",
                self.missing.line(name)
            );
        }
    }
}

#[allow(dead_code)]
/// Describe a timer to the run loop. Called by the NSTimer bridge once it
/// knows the fire date, repeat interval and target/selector. Attaching it
/// still requires the guest's `addTimer:forMode:`.
pub(super) fn register_timer(
    g: &mut FrameworkState,
    timer: u64,
    fire_at: f64,
    interval: f64,
    target: u64,
    selector: u64,
) {
    g.nsrunloop.timers.insert(
        timer,
        TimerMeta {
            fire_at,
            interval: interval.max(0.0),
            target,
            selector,
        },
    );
}

#[allow(dead_code)]
/// Invalidate a timer described by `register_timer`.
pub(super) fn forget_timer(g: &mut FrameworkState, timer: u64) {
    g.nsrunloop.timers.remove(&timer);
    for engine in g.nsrunloop.engines.values_mut() {
        engine.remove_timer(timer);
    }
}

/// `+[NSRunLoop currentRunLoop]` / `+[NSRunLoop mainRunLoop]`.
pub(super) fn class_message(
    g: &mut FrameworkState,
    class: &str,
    name: &str,
    a: &wineglass_runtime::stubs::StubArgs,
    _mem: &GuestMemory,
) -> Option<StubOutcome> {
    if class != "NSRunLoop" {
        return None;
    }
    let role = match name {
        "mainRunLoop" => engine::Role::Main,
        "currentRunLoop" if a.on_main_thread => engine::Role::Main,
        "currentRunLoop" => engine::Role::Background,
        _ => return None,
    };
    if role == engine::Role::Main {
        // The display-link owner may already hold the main-loop handle;
        // adopt it so both modules name the same object.
        let existing = g.main_run_loop;
        g.nsrunloop.loops.adopt_main(existing);
    }
    let id = g
        .nsrunloop
        .loops
        .resolve(role, || g.objc.alloc_object("NSRunLoop"));
    if role == engine::Role::Main {
        g.main_run_loop = Some(id);
    }
    Some(StubOutcome::Return(id))
}

fn mode_name(g: &FrameworkState, ptr: u64, mem: &GuestMemory) -> String {
    if ptr == 0 {
        return engine::DEFAULT_MODE.to_string();
    }
    let text = g.resolve_string_arg(ptr, mem);
    if text.is_empty() {
        engine::DEFAULT_MODE.to_string()
    } else {
        text
    }
}

fn nsstring(g: &mut FrameworkState, text: &str) -> u64 {
    let obj = g.objc.alloc_object("NSString");
    g.strings.insert(obj, text.to_string());
    obj
}

fn nsdate(g: &mut FrameworkState, when: f64) -> u64 {
    let obj = g.objc.alloc_object("NSDate");
    g.dates.insert(obj, when);
    obj
}

/// Turn the first owed action into a guest call. The remaining actions are
/// re-queued on the same run loop in the same mode, so no callback is lost
/// and ordering survives across host-driven passes.
fn dispatch_first(
    g: &mut FrameworkState,
    object: u64,
    mode: &str,
    actions: Vec<engine::Action>,
) -> Option<StubOutcome> {
    let mut owed: std::collections::VecDeque<engine::Action> = actions.into();
    let first = owed.pop_front()?;
    for action in owed {
        let engine::Action::Guest {
            target,
            selector,
            argument,
        } = action;
        if let Some(engine) = g.nsrunloop.engines.get_mut(&object) {
            engine.perform(engine::Perform {
                target,
                selector,
                argument,
                order: 0,
                modes: vec![mode.to_string()],
            });
        }
    }
    let engine::Action::Guest {
        target,
        selector,
        argument,
    } = first;
    let class = g.objc.object_class(target).map(str::to_owned);
    let name = g.objc.selector_name(selector).map(str::to_owned);
    let imp = match (class, name) {
        (Some(class), Some(name)) => g.objc.lookup_guest_imp(&class, &name),
        _ => None,
    };
    let Some(imp) = imp else {
        // A timer or perform whose target has no guest IMP (a block or a
        // class that was never indexed) cannot be delivered.
        g.nsrunloop.note_missing("guest callback target has no IMP");
        return None;
    };
    // A delivered one-shot timer is no longer valid; keep NSTimer's view of
    // the run loop consistent with what was just delivered.
    foundation_nstimer::note_delivered(g, argument);
    Some(StubOutcome::CallGuestWithArgs(
        imp,
        [target, selector, argument, 0, 0, 0, 0, 0],
    ))
}

/// `-[NSRunLoop ...]`.
pub(super) fn instance_message(
    g: &mut FrameworkState,
    object: u64,
    name: &str,
    a: &wineglass_runtime::stubs::StubArgs,
    mem: &GuestMemory,
) -> Option<StubOutcome> {
    if g.objc.object_class(object) != Some("NSRunLoop") {
        return None;
    }
    let now = wineglass_host::unix_time_f64();
    match name {
        "getCFRunLoop" => Some(StubOutcome::Return(object)),
        "currentMode" => {
            let mode = g.nsrunloop.engine(object).current_mode().map(str::to_owned);
            Some(StubOutcome::Return(match mode {
                Some(mode) => nsstring(g, &mode),
                None => 0,
            }))
        }
        "limitDateForMode:" => {
            let mode = mode_name(g, a.args[2], mem);
            let limit = g.nsrunloop.engine(object).limit_date(&mode);
            Some(StubOutcome::Return(match limit {
                Some(when) => nsdate(g, when),
                None => 0,
            }))
        }
        "addTimer:forMode:" => {
            let timer = a.args[2];
            let mode = mode_name(g, a.args[3], mem);
            let meta = g.nsrunloop.timers.get(&timer).cloned();
            match meta {
                Some(meta) => {
                    let attached = g.nsrunloop.engine(object).add_timer(engine::Timer {
                        id: timer,
                        fire_at: meta.fire_at,
                        interval: meta.interval,
                        target: meta.target,
                        selector: meta.selector,
                        mode,
                    });
                    if !attached {
                        g.nsrunloop
                            .note_missing("addTimer:forMode: source table full");
                    }
                }
                None => g
                    .nsrunloop
                    .note_missing("addTimer:forMode: unregistered timer"),
            }
            Some(StubOutcome::Return(0))
        }
        "addPort:forMode:" => {
            let mode = mode_name(g, a.args[3], mem);
            if !g.nsrunloop.engine(object).add_port(a.args[2], &mode) {
                g.nsrunloop
                    .note_missing("addPort:forMode: source table full");
            }
            Some(StubOutcome::Return(0))
        }
        "removePort:forMode:" => {
            g.nsrunloop.engine(object).remove_port(a.args[2]);
            Some(StubOutcome::Return(0))
        }
        "performSelector:target:argument:order:modes:" => {
            let perform = engine::Perform {
                target: a.args[2],
                selector: a.args[3],
                argument: a.args[4],
                order: a.args[5] as i64,
                // The modes array is not readable here; the documented
                // default when it cannot be resolved is the default mode.
                modes: vec![engine::DEFAULT_MODE.to_string()],
            };
            if !g.nsrunloop.engine(object).perform(perform) {
                g.nsrunloop
                    .note_missing("performSelector:target:argument:order:modes: queue full");
            }
            Some(StubOutcome::Return(0))
        }
        "cancelPerformSelector:target:argument:" => {
            g.nsrunloop
                .engine(object)
                .cancel_perform(a.args[2], a.args[3], a.args[4]);
            Some(StubOutcome::Return(0))
        }
        "runMode:beforeDate:" | "acceptInputForMode:beforeDate:" => {
            let mode = mode_name(g, a.args[2], mem);
            let deadline = g.dates.get(&a.args[3]).copied().unwrap_or(now);
            let input_only = name == "acceptInputForMode:beforeDate:";
            let engine = g.nsrunloop.engine(object);
            let had_sources = engine.has_sources(&mode);
            // `currentMode` reports the mode the receiver is running in, so
            // the mode a pass ran in stays set for the guest callback and is
            // cleared by the next run-loop message.
            engine.leave_mode();
            let step = engine.step(&mode, now, input_only);
            engine.enter_mode(&mode);
            if !had_sources {
                // Documented: with no input sources or timers attached the
                // call exits immediately and `runMode:beforeDate:` is NO.
                return Some(StubOutcome::Return(0));
            }
            let reached_deadline = now >= deadline;
            if !step.handled && !reached_deadline {
                // A faithful implementation would block until the deadline
                // or the next source; this pass cannot wait.
                g.nsrunloop.note_missing(name);
            }
            if let Some(outcome) = dispatch_first(g, object, &mode, step.actions) {
                return Some(outcome);
            }
            if input_only {
                // `acceptInputForMode:beforeDate:` returns void.
                return Some(StubOutcome::Return(0));
            }
            // Documented: YES when a source was processed or the timeout was
            // reached; with sources attached every pass here ends at the
            // timeout because no wait is possible.
            Some(StubOutcome::Return(1))
        }
        "run" | "runUntilDate:" => {
            let mode = engine::DEFAULT_MODE.to_string();
            let engine = g.nsrunloop.engine(object);
            engine.leave_mode();
            let step = engine.step(&mode, now, false);
            engine.enter_mode(&mode);
            // `run` never returns and `runUntilDate:` blocks until the date;
            // neither is possible on the host-driven guest thread.
            g.nsrunloop.note_missing(name);
            if let Some(outcome) = dispatch_first(g, object, &mode, step.actions) {
                return Some(outcome);
            }
            Some(StubOutcome::Return(0))
        }
        _ => {
            if engine::is_blocking_api(name) {
                g.nsrunloop.note_missing(name);
            }
            None
        }
    }
}
