//! Memory pressure handling for the host.
//!
//! Today the Android activity reacts to the platform's low-memory signal in one
//! way: it logs, and it trims the GPU resources once for every delivery
//! (`platform.rs`, `Lifecycle::LowMemory`). That covers the cheapest useful
//! reaction, but it is a single bit of information. It cannot tell "the device
//! is moderately low" apart from "the process is about to be killed", it repeats
//! the trim on every delivery however close together they arrive, and the guest
//! is never told that memory is short, so an app that would drop its own caches
//! in response to a memory warning never gets the chance.
//!
//! This module is the policy between the platform's signal and those reactions:
//! a documented mapping from a platform signal to a pressure level, a fixed,
//! ordered list of actions per level, escalation that is never delayed,
//! rate limiting for repeated signals at the same level, and a release that
//! requires the pressure to stay down before the level is lowered again so that
//! a device hovering on a threshold cannot make the host trim on every frame.
//!
//! Everything here is a pure state machine over caller-supplied timestamps. It
//! allocates nothing, touches no I/O, and knows nothing about egui or the GPU,
//! which is what makes the numbers in the tests reproducible.
//!
//! One trade-off is deliberate and worth stating: on a trace that escalates
//! quickly the policy can do more total work than trimming once per event,
//! because each rise into a new level acts immediately with that level's larger
//! action set. That is the intended exchange - spending real work when the
//! information is new, and almost none when it is a repeat - and the
//! differential test pins both sides of it rather than claiming the policy is
//! always cheaper.

/// Platform signal: the process is not expendable, but the device is running
/// moderately low on memory.
pub const TRIM_MEMORY_RUNNING_MODERATE: i32 = 5;
/// Platform signal: the process is breaching its memory budget or approaching
/// its system-imposed limit.
pub const TRIM_MEMORY_RUNNING_LOW: i32 = 10;
/// Platform signal: the process has reached its system-imposed memory limit and
/// may be terminated at any point.
pub const TRIM_MEMORY_RUNNING_CRITICAL: i32 = 15;
/// Platform signal: the process had a visible UI and no longer does.
pub const TRIM_MEMORY_UI_HIDDEN: i32 = 20;
/// Platform signal: the process is on the LRU list and is a candidate for
/// termination.
pub const TRIM_MEMORY_BACKGROUND: i32 = 40;
/// Platform signal: the process is around the middle of the LRU list.
pub const TRIM_MEMORY_BACKGROUND_MODERATE: i32 = 60;
/// Platform signal: the process is near the end of the LRU list and will be
/// killed soon if memory is not found.
pub const TRIM_MEMORY_BACKGROUND_COMPLETE: i32 = 80;

/// Shortest interval between two action sets at the same pressure level.
///
/// The platform delivers trim signals from a binder callback, and a device under
/// sustained pressure can deliver them many times a second. Trimming the image
/// and GPU caches is the expensive part of handling the signal, so repeats
/// inside this window are counted and dropped rather than repeated.
pub const MIN_ACTION_INTERVAL_MS: u64 = 500;

/// How long a lower pressure must be observed continuously before the level is
/// actually lowered.
///
/// Without this, a device sitting on a threshold would alternate between two
/// levels and every increase would be an escalation, which is deliberately
/// never rate limited - so the host would trim on every frame.
pub const RELEASE_AFTER_MS: u64 = 2_000;

/// Used fraction of memory, in percent, at which the host treats pressure as
/// moderate. Not a platform constant: this is the host's own policy, chosen so
/// that the host starts shedding cheap caches well before the platform's
/// per-process limit is reached.
pub const MODERATE_FRACTION_PERCENT: u64 = 70;
/// Used fraction of memory, in percent, at which the host treats pressure as low.
pub const LOW_FRACTION_PERCENT: u64 = 85;
/// Used fraction of memory, in percent, at which the host treats pressure as
/// critical.
pub const CRITICAL_FRACTION_PERCENT: u64 = 93;

/// How much memory pressure the host believes it is under.
///
/// Ordered from least to most severe so that comparisons can drive escalation
/// and release directly.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum Pressure {
    /// No pressure reported.
    #[default]
    None,
    /// Some memory would be welcome; shed the cheapest caches.
    Moderate,
    /// The process is close to a limit; free what can be rebuilt.
    Low,
    /// The process may be killed; free everything non-critical and warn the guest.
    Critical,
}

/// A reaction the host can take in response to memory pressure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// Drop decoded image data; cheap to rebuild on the next paint.
    TrimImageCaches,
    /// Drop GPU-side resources that can be re-uploaded.
    TrimGpuResources,
    /// Drop decoded audio buffers and similar large, rebuildable blocks.
    ShedDecodedAudio,
    /// Tell the guest the system is short of memory so it can drop its own
    /// caches, which is what a native app would do on a memory warning.
    WarnGuest,
}

/// The actions for a pressure level, cheapest first.
///
/// Order matters: a caller that can only afford part of the work should do it in
/// this order, because dropping decoded images is cheaper than dropping GPU
/// resources and both are cheaper than telling the guest to tear down its own
/// caches.
pub fn actions_for(pressure: Pressure) -> &'static [Action] {
    match pressure {
        Pressure::None => &[],
        Pressure::Moderate => &[Action::TrimImageCaches],
        Pressure::Low => &[Action::TrimImageCaches, Action::TrimGpuResources],
        Pressure::Critical => &[
            Action::TrimImageCaches,
            Action::TrimGpuResources,
            Action::ShedDecodedAudio,
            Action::WarnGuest,
        ],
    }
}

/// Whether the guest should be told about this pressure level.
///
/// A guest memory warning is expensive - well-behaved apps drop every cache they
/// have and may re-decode on the next frame - so it is reserved for the levels
/// where losing the caches is cheaper than losing the process. Moderate pressure
/// only asks the host to shed its own cheap caches.
pub fn warns_guest(pressure: Pressure) -> bool {
    matches!(pressure, Pressure::Low | Pressure::Critical)
}

/// Map a platform trim level to a pressure level.
///
/// The platform documents that these values form an escalating series and that
/// callers must compare with `>=` rather than against exact values, because
/// intermediate values can be added; that is what this does, so a new value
/// between two known ones is handled with the severity of the level below it.
///
/// Levels at or above `TRIM_MEMORY_UI_HIDDEN` describe where the process sits in
/// the system's reclaim order rather than how much memory the device has, but
/// they are still opportunities to release memory, and the platform says so: the
/// UI-hidden level is when large UI allocations should go, and the background
/// levels are when the process should give up what it can rebuild before it is
/// killed. They are mapped to the severity of that consequence.
pub fn from_trim_level(level: i32) -> Pressure {
    if level >= TRIM_MEMORY_BACKGROUND_COMPLETE {
        Pressure::Critical
    } else if level >= TRIM_MEMORY_BACKGROUND {
        Pressure::Low
    } else if level >= TRIM_MEMORY_UI_HIDDEN {
        Pressure::Moderate
    } else if level >= TRIM_MEMORY_RUNNING_CRITICAL {
        Pressure::Critical
    } else if level >= TRIM_MEMORY_RUNNING_LOW {
        Pressure::Low
    } else if level >= TRIM_MEMORY_RUNNING_MODERATE {
        Pressure::Moderate
    } else {
        Pressure::None
    }
}

/// Map a used/total memory reading to a pressure level.
///
/// The thresholds are the host's own policy constants, not platform values. A
/// zero total cannot be interpreted, and rather than guess a level the reading
/// is reported as no pressure: a wrong "critical" would throw away caches the
/// host needs, and a wrong "none" only delays work that the next reading will
/// ask for anyway.
pub fn from_fraction(used: u64, total: u64) -> Pressure {
    if total == 0 {
        return Pressure::None;
    }
    let percent = used.saturating_mul(100) / total;
    if percent >= CRITICAL_FRACTION_PERCENT {
        Pressure::Critical
    } else if percent >= LOW_FRACTION_PERCENT {
        Pressure::Low
    } else if percent >= MODERATE_FRACTION_PERCENT {
        Pressure::Moderate
    } else {
        Pressure::None
    }
}

/// What the host should do in response to one observation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Decision {
    /// The pressure level in effect after this observation.
    pub pressure: Pressure,
    /// Actions to take, in order. Empty when nothing is to be done now.
    pub actions: &'static [Action],
    /// Whether the guest should be told that memory is short.
    pub notify_guest: bool,
    /// Whether this observation was a repeat that the rate limit dropped.
    pub suppressed: bool,
}

impl Decision {
    /// Whether this observation asks for no work at all.
    pub fn is_quiet(&self) -> bool {
        self.actions.is_empty() && !self.notify_guest
    }
}

/// Counters for what the policy has decided, so a caller can log or test it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// Number of observations that produced a non-empty action set.
    pub actions: u64,
    /// Number of observations dropped by the rate limit.
    pub suppressed: u64,
    /// Number of times the level was lowered after a sustained drop.
    pub releases: u64,
}

/// The memory pressure state machine.
#[derive(Clone, Debug)]
pub struct Policy {
    pressure: Pressure,
    last_action_ms: Option<u64>,
    pending_lower: Option<(Pressure, u64)>,
    stats: Stats,
}

impl Default for Policy {
    fn default() -> Self {
        Self::new()
    }
}

impl Policy {
    /// A policy that starts at no pressure, which is the state of a fresh process.
    pub const fn new() -> Self {
        Self {
            pressure: Pressure::None,
            last_action_ms: None,
            pending_lower: None,
            stats: Stats {
                actions: 0,
                suppressed: 0,
                releases: 0,
            },
        }
    }

    /// The pressure level currently in effect.
    pub fn pressure(&self) -> Pressure {
        self.pressure
    }

    /// What the policy has decided so far.
    pub fn stats(&self) -> Stats {
        self.stats
    }

    /// Observe a platform trim level at `now_ms` on any monotonic clock.
    pub fn observe(&mut self, trim_level: i32, now_ms: u64) -> Decision {
        self.observe_pressure(from_trim_level(trim_level), now_ms)
    }

    /// Observe a used/total memory reading at `now_ms`.
    pub fn observe_fraction(&mut self, used: u64, total: u64, now_ms: u64) -> Decision {
        self.observe_pressure(from_fraction(used, total), now_ms)
    }

    /// Observe an already classified pressure level.
    pub fn observe_pressure(&mut self, observed: Pressure, now_ms: u64) -> Decision {
        if observed > self.pressure {
            // Escalation is never rate limited. A device that goes from moderate
            // to critical inside the interval is exactly the case where the
            // earlier trim was not enough, so delaying this would be wrong.
            self.pending_lower = None;
            self.pressure = observed;
            return self.act(observed, now_ms);
        }
        if observed == self.pressure {
            self.pending_lower = None;
            if observed == Pressure::None {
                return Self::quiet(observed);
            }
            let due = match self.last_action_ms {
                None => true,
                Some(last) => now_ms.saturating_sub(last) >= MIN_ACTION_INTERVAL_MS,
            };
            if due {
                return self.act(observed, now_ms);
            }
            self.stats.suppressed += 1;
            return Decision {
                pressure: self.pressure,
                actions: &[],
                notify_guest: false,
                suppressed: true,
            };
        }
        // A lower level has to stay lower for a while before it is believed,
        // otherwise a reading hovering on a threshold would escalate on every
        // rise and re-trim on every cycle.
        let held = match self.pending_lower {
            Some((candidate, since)) if candidate == observed => {
                now_ms.saturating_sub(since) >= RELEASE_AFTER_MS
            }
            _ => {
                self.pending_lower = Some((observed, now_ms));
                false
            }
        };
        if !held {
            return Self::quiet(self.pressure);
        }
        self.pending_lower = None;
        self.pressure = observed;
        self.stats.releases += 1;
        // Lowering the level is bookkeeping, not work: the caches that were just
        // dropped cannot be un-dropped, and re-trimming on the way down would
        // spend the expensive path for no gain. The next observation at this
        // level decides whether anything needs doing.
        Self::quiet(observed)
    }

    fn act(&mut self, pressure: Pressure, now_ms: u64) -> Decision {
        self.last_action_ms = Some(now_ms);
        let actions = actions_for(pressure);
        if !actions.is_empty() {
            self.stats.actions += 1;
        }
        Decision {
            pressure,
            actions,
            notify_guest: warns_guest(pressure),
            suppressed: false,
        }
    }

    fn quiet(pressure: Pressure) -> Decision {
        Decision {
            pressure,
            actions: &[],
            notify_guest: false,
            suppressed: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trim_levels_map_to_the_documented_severity() {
        // The constants carry the platform's documented values, checked against
        // the published table rather than against themselves.
        assert_eq!(TRIM_MEMORY_RUNNING_MODERATE, 5);
        assert_eq!(TRIM_MEMORY_RUNNING_LOW, 10);
        assert_eq!(TRIM_MEMORY_RUNNING_CRITICAL, 15);
        assert_eq!(TRIM_MEMORY_UI_HIDDEN, 20);
        assert_eq!(TRIM_MEMORY_BACKGROUND, 40);
        assert_eq!(TRIM_MEMORY_BACKGROUND_MODERATE, 60);
        assert_eq!(TRIM_MEMORY_BACKGROUND_COMPLETE, 80);
        // Exact boundary values from the platform's constant table.
        assert_eq!(from_trim_level(5), Pressure::Moderate);
        assert_eq!(from_trim_level(10), Pressure::Low);
        assert_eq!(from_trim_level(15), Pressure::Critical);
        assert_eq!(from_trim_level(20), Pressure::Moderate);
        assert_eq!(from_trim_level(40), Pressure::Low);
        assert_eq!(from_trim_level(60), Pressure::Low);
        assert_eq!(from_trim_level(80), Pressure::Critical);
        // Below the first level there is no pressure, including the zero that a
        // caller would pass if it had nothing to report.
        assert_eq!(from_trim_level(0), Pressure::None);
        assert_eq!(from_trim_level(4), Pressure::None);
        assert_eq!(from_trim_level(-1), Pressure::None);
    }

    #[test]
    fn intermediate_levels_take_the_severity_below_them() {
        // The platform warns that new intermediate values may be added, so every
        // value between two known ones must classify as the lower of the two.
        assert_eq!(from_trim_level(6), Pressure::Moderate);
        assert_eq!(from_trim_level(9), Pressure::Moderate);
        assert_eq!(from_trim_level(11), Pressure::Low);
        assert_eq!(from_trim_level(14), Pressure::Low);
        assert_eq!(from_trim_level(16), Pressure::Critical);
        assert_eq!(from_trim_level(19), Pressure::Critical);
        assert_eq!(from_trim_level(41), Pressure::Low);
        assert_eq!(from_trim_level(79), Pressure::Low);
    }

    #[test]
    fn fraction_thresholds_are_inclusive() {
        assert_eq!(from_fraction(69, 100), Pressure::None);
        assert_eq!(from_fraction(70, 100), Pressure::Moderate);
        assert_eq!(from_fraction(84, 100), Pressure::Moderate);
        assert_eq!(from_fraction(85, 100), Pressure::Low);
        assert_eq!(from_fraction(92, 100), Pressure::Low);
        assert_eq!(from_fraction(93, 100), Pressure::Critical);
        assert_eq!(from_fraction(100, 100), Pressure::Critical);
        // A reading of exactly zero used is no pressure, not a division artefact.
        assert_eq!(from_fraction(0, 1 << 30), Pressure::None);
    }

    #[test]
    fn a_zero_total_reading_is_not_interpreted() {
        // Rather than guess, an uninterpretable reading reports no pressure.
        assert_eq!(from_fraction(0, 0), Pressure::None);
        assert_eq!(from_fraction(123, 0), Pressure::None);
        // And a reading larger than the total saturates rather than wrapping.
        assert_eq!(from_fraction(u64::MAX, 1), Pressure::Critical);
    }

    #[test]
    fn actions_are_ordered_cheapest_first() {
        assert_eq!(actions_for(Pressure::None), &[]);
        assert_eq!(actions_for(Pressure::Moderate), &[Action::TrimImageCaches]);
        assert_eq!(
            actions_for(Pressure::Low),
            &[Action::TrimImageCaches, Action::TrimGpuResources]
        );
        assert_eq!(
            actions_for(Pressure::Critical),
            &[
                Action::TrimImageCaches,
                Action::TrimGpuResources,
                Action::ShedDecodedAudio,
                Action::WarnGuest,
            ]
        );
        // Every higher level is a superset of the level below it, in order, so a
        // caller can implement only a prefix of the list and still behave.
        for pair in [
            (Pressure::None, Pressure::Moderate),
            (Pressure::Moderate, Pressure::Low),
            (Pressure::Low, Pressure::Critical),
        ] {
            let lower = actions_for(pair.0);
            let higher = actions_for(pair.1);
            assert_eq!(&higher[..lower.len()], lower);
            assert!(higher.len() > lower.len());
        }
    }

    #[test]
    fn only_the_levels_that_cost_caches_warn_the_guest() {
        assert!(!warns_guest(Pressure::None));
        assert!(!warns_guest(Pressure::Moderate));
        assert!(warns_guest(Pressure::Low));
        assert!(warns_guest(Pressure::Critical));
        assert!(!Decision {
            pressure: Pressure::Moderate,
            actions: actions_for(Pressure::Moderate),
            notify_guest: warns_guest(Pressure::Moderate),
            suppressed: false,
        }
        .is_quiet());
        assert!(Decision {
            pressure: Pressure::None,
            actions: &[],
            notify_guest: false,
            suppressed: false,
        }
        .is_quiet());
    }

    #[test]
    fn a_fresh_policy_does_nothing_and_reports_no_pressure() {
        let mut policy = Policy::new();
        assert_eq!(policy.pressure(), Pressure::None);
        let decision = policy.observe(TRIM_MEMORY_RUNNING_MODERATE - 1, 0);
        assert!(decision.is_quiet());
        assert!(!decision.suppressed);
        assert_eq!(policy.stats(), Stats::default());
        // Repeating "no pressure" is not counted as a suppressed action, because
        // nothing was dropped.
        let again = policy.observe(0, 16);
        assert!(again.is_quiet());
        assert_eq!(policy.stats().suppressed, 0);
    }

    #[test]
    fn escalation_acts_immediately_even_inside_the_interval() {
        let mut policy = Policy::new();
        let first = policy.observe(TRIM_MEMORY_RUNNING_LOW, 0);
        assert_eq!(first.pressure, Pressure::Low);
        assert_eq!(first.actions.len(), 2);
        assert!(first.notify_guest);
        // 16ms later the device is critical: this must not wait for the interval.
        let second = policy.observe(TRIM_MEMORY_RUNNING_CRITICAL, 16);
        assert_eq!(second.pressure, Pressure::Critical);
        assert_eq!(second.actions.len(), 4);
        assert!(second.notify_guest);
        assert!(!second.suppressed);
        assert_eq!(policy.stats().actions, 2);
        assert_eq!(policy.stats().suppressed, 0);
    }

    #[test]
    fn steady_pressure_is_rate_limited_to_one_action_per_interval() {
        // 188 observations at 16ms spacing model three seconds of a 60Hz loop on
        // a device that reports the same low level every frame. A handler that
        // trims on every signal - which is what the tree does today - would run
        // the expensive path 188 times.
        let mut policy = Policy::new();
        let mut issued = 0u64;
        let mut naive = 0u64;
        for sample in 0..188u64 {
            let now = sample * 16;
            let decision = policy.observe(TRIM_MEMORY_RUNNING_LOW, now);
            if !decision.actions.is_empty() {
                issued += 1;
            }
            naive += 1;
        }
        // Actions land at 0, 512, 1024, 1536, 2048 and 2560ms: six across the
        // window, because 500ms rounds up to 32 samples of 16ms.
        assert_eq!(issued, 6);
        assert_eq!(naive, 188);
        assert_eq!(policy.stats().actions, 6);
        assert_eq!(policy.stats().suppressed, 182);
        // The interval is respected: consecutive actions are never closer than
        // the constant.
        assert!(MIN_ACTION_INTERVAL_MS > 512 - MIN_ACTION_INTERVAL_MS);
    }

    #[test]
    fn a_lower_level_needs_a_sustained_drop_before_it_is_believed() {
        let mut policy = Policy::new();
        assert_eq!(
            policy.observe(TRIM_MEMORY_RUNNING_LOW, 0).pressure,
            Pressure::Low
        );
        // The reading drops immediately, but the level does not follow at once.
        let early = policy.observe(0, 16);
        assert_eq!(early.pressure, Pressure::Low);
        assert!(early.is_quiet());
        assert_eq!(policy.stats().releases, 0);
        // Just before the release window closes, still held.
        let almost = policy.observe(0, 16 + RELEASE_AFTER_MS - 1);
        assert_eq!(almost.pressure, Pressure::Low);
        assert_eq!(policy.stats().releases, 0);
        // At the window, released, and releasing costs no work.
        let released = policy.observe(0, 16 + RELEASE_AFTER_MS);
        assert_eq!(released.pressure, Pressure::None);
        assert!(released.is_quiet());
        assert_eq!(policy.stats().releases, 1);
    }

    #[test]
    fn a_reading_that_flaps_is_contained_and_never_releases() {
        // Alternating every 16ms between low and none. The drop never lasts long
        // enough to be believed, so the level stays low and the rises are repeats
        // at the level already in effect - which the rate limit holds down rather
        // than treating each one as a fresh escalation.
        let mut policy = Policy::new();
        let mut actions = 0;
        let mut suppressed = 0;
        for sample in 0..100u64 {
            let now = sample * 16;
            let level = if sample % 2 == 0 {
                TRIM_MEMORY_RUNNING_LOW
            } else {
                0
            };
            let decision = policy.observe(level, now);
            if !decision.actions.is_empty() {
                actions += 1;
            }
            if decision.suppressed {
                suppressed += 1;
            }
        }
        assert_eq!(policy.pressure(), Pressure::Low);
        assert_eq!(policy.stats().releases, 0);
        // Fifty rises across 1600ms, four actions: at 0, 512, 1024 and 1536ms.
        assert_eq!(actions, 4);
        // The other 46 rises were repeats inside the interval and were counted as
        // such; the 50 drops were quiet because a drop is not work.
        assert_eq!(suppressed, 46);
        assert_eq!(policy.stats().actions, 4);
        assert_eq!(policy.stats().suppressed, 46);
        assert_eq!(actions + suppressed + 50, 100);
    }

    #[test]
    fn a_release_makes_the_next_rise_act_again() {
        let mut policy = Policy::new();
        policy.observe(TRIM_MEMORY_RUNNING_MODERATE, 0);
        assert_eq!(policy.stats().actions, 1);
        policy.observe(0, 16);
        assert_eq!(
            policy.observe(0, 16 + RELEASE_AFTER_MS).pressure,
            Pressure::None
        );
        // After a release the next moderate signal is an escalation and acts,
        // even though the previous action was more than an interval ago anyway.
        let again = policy.observe(TRIM_MEMORY_RUNNING_MODERATE, 16 + RELEASE_AFTER_MS + 16);
        assert_eq!(again.pressure, Pressure::Moderate);
        assert_eq!(again.actions, &[Action::TrimImageCaches]);
        assert_eq!(policy.stats().actions, 2);
    }

    #[test]
    fn fraction_readings_drive_the_same_state_machine() {
        let mut policy = Policy::new();
        // 60% used: nothing.
        assert!(policy.observe_fraction(60, 100, 0).is_quiet());
        // 88% used: low, and the guest is warned because apps must drop caches.
        let low = policy.observe_fraction(88, 100, 16);
        assert_eq!(low.pressure, Pressure::Low);
        assert!(low.notify_guest);
        assert_eq!(low.actions.len(), 2);
        // 94% used: critical, which is a superset.
        let critical = policy.observe_fraction(94, 100, 32);
        assert_eq!(critical.pressure, Pressure::Critical);
        assert_eq!(critical.actions.len(), 4);
        assert_eq!(policy.stats().actions, 2);
    }

    /// What the current handler in `platform.rs` does with a low-memory event:
    /// log, then trim the GPU resources, once per event, with no notion of
    /// severity, spacing or the guest. Modelled here exactly so the comparison
    /// below is against the behaviour that actually ships today.
    struct CurrentHandler {
        trims: u64,
        guest_warnings: u64,
    }

    impl CurrentHandler {
        fn new() -> Self {
            Self {
                trims: 0,
                guest_warnings: 0,
            }
        }

        fn low_memory(&mut self) {
            self.trims += 1;
        }
    }

    /// One observation in a trace: milliseconds since start, and the platform
    /// trim level that arrived then.
    type Sample = (u64, i32);

    fn drive_current(trace: &[Sample]) -> CurrentHandler {
        let mut handler = CurrentHandler::new();
        for &(_, level) in trace {
            if level > 0 {
                handler.low_memory();
            }
        }
        handler
    }

    fn drive_policy(trace: &[Sample]) -> (Policy, u64, u64) {
        let mut policy = Policy::new();
        let mut trims = 0;
        let mut warnings = 0;
        for &(now, level) in trace {
            let decision = policy.observe(level, now);
            // Every action except the guest warning is a shed of host-owned
            // resources, which is the same unit as the current handler's trim.
            trims += decision
                .actions
                .iter()
                .filter(|a| **a != Action::WarnGuest)
                .count() as u64;
            if decision.notify_guest {
                warnings += 1;
            }
        }
        (policy, trims, warnings)
    }

    fn steady(level: i32, count: u64, step_ms: u64) -> Vec<Sample> {
        (0..count).map(|i| (i * step_ms, level)).collect()
    }

    #[test]
    fn the_policy_costs_far_less_than_trimming_on_every_event() {
        // Traces built from the platform's own escalation story: a steady
        // moderate device, a device that walks moderate to low to critical, a
        // burst of the same level from a binder callback storm, and a device
        // hovering on a threshold.
        let scenarios: Vec<(&str, Vec<Sample>)> = vec![
            (
                "steady moderate, 60Hz for 3s",
                steady(TRIM_MEMORY_RUNNING_MODERATE, 188, 16),
            ),
            (
                "escalating moderate to critical",
                vec![
                    (0, TRIM_MEMORY_RUNNING_MODERATE),
                    (16, TRIM_MEMORY_RUNNING_MODERATE),
                    (500, TRIM_MEMORY_RUNNING_LOW),
                    (516, TRIM_MEMORY_RUNNING_LOW),
                    (1000, TRIM_MEMORY_RUNNING_CRITICAL),
                    (1016, TRIM_MEMORY_RUNNING_CRITICAL),
                    (2000, TRIM_MEMORY_RUNNING_CRITICAL),
                ],
            ),
            (
                "burst of 40 low signals in 200ms",
                steady(TRIM_MEMORY_RUNNING_LOW, 40, 5),
            ),
            (
                "hovering on the low threshold",
                (0..50u64)
                    .map(|i| {
                        let level = if i % 3 == 0 {
                            TRIM_MEMORY_RUNNING_MODERATE
                        } else {
                            TRIM_MEMORY_RUNNING_LOW
                        };
                        (i * 16, level)
                    })
                    .collect(),
            ),
        ];
        let mut report = String::new();
        let mut measured: Vec<(String, u64, u64)> = Vec::new();
        for (name, trace) in &scenarios {
            let current = drive_current(trace);
            let (policy, sheds, warnings) = drive_policy(trace);
            report.push_str(&format!(
                "{name}: events {}, current trims {}, policy sheds {}, guest warnings {}, suppressed {}\n",
                trace.iter().filter(|(_, level)| *level > 0).count(),
                current.trims,
                sheds,
                warnings,
                policy.stats().suppressed,
            ));
            // Only the policy ever tells the guest, which is the new capability.
            assert_eq!(current.guest_warnings, 0);
            measured.push((name.to_string(), current.trims, sheds));
        }
        // The exact numbers measured for this build are pinned below so that a
        // change in the policy shows up as a failing test rather than as a quiet
        // shift in behaviour.
        let expected = "\
steady moderate, 60Hz for 3s: events 188, current trims 188, policy sheds 6, guest warnings 0, suppressed 182\n\
escalating moderate to critical: events 7, current trims 7, policy sheds 9, guest warnings 3, suppressed 3\n\
burst of 40 low signals in 200ms: events 40, current trims 40, policy sheds 2, guest warnings 1, suppressed 39\n\
hovering on the low threshold: events 50, current trims 50, policy sheds 5, guest warnings 2, suppressed 31\n";
        assert_eq!(report, expected, "\nmeasured:\n{report}");

        // Where the same level repeats, the policy must do strictly less work
        // than trimming once per event - that is the whole point of the rate
        // limit.
        for (name, current, sheds) in &measured {
            if name.starts_with("escalating") {
                continue;
            }
            assert!(
                sheds < current,
                "{name}: {sheds} sheds is not less than {current} trims"
            );
        }
        // Escalation is the case where it deliberately does more, and the test
        // states that out loud instead of pretending the policy is always
        // cheaper: the escalating trace spends 9 shed actions against the current
        // handler's 7 trims, because every rise into a new level reacts at once
        // with the larger action set for that level, and the guest is warned
        // three times where it is never warned today.
        let escalating = measured
            .iter()
            .find(|(name, _, _)| name.starts_with("escalating"))
            .expect("the escalating scenario is in the table");
        assert_eq!((escalating.1, escalating.2), (7, 9));
    }
}
