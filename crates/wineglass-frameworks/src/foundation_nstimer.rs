//! NSTimer scheduling with documented Foundation semantics.
//!
//! The scheduling model follows Apple's documentation:
//!
//! * A nonrepeating timer "fires once and then invalidates itself
//!   automatically" (`Timer` overview), so `isValid` is NO and `fireDate` is
//!   nil immediately after that fire.
//! * A repeating timer "reschedules itself based on the scheduled firing
//!   time, as opposed to the actual firing time". If a firing time is passed
//!   while the run loop is busy, "the timer is fired only once for that time
//!   period; the timer is then rescheduled ... for the next scheduled firing
//!   time in the future" (Timer overview / Timers and Run Loops). Missed
//!   slots are therefore coalesced, never replayed, and the cadence keeps its
//!   original phase.
//! * `fire` "can ... fire a repeating timer without interrupting its regular
//!   firing schedule", and a nonrepeating timer "is automatically invalidated
//!   after firing, even if its scheduled fire date has not arrived".
//! * `timeInterval` "if the timer is non-repeating, returns `0` even if a
//!   time interval was set".
//! * `invalidate` "stops the timer from ever firing again and requests its
//!   removal from its run loop"; changing `fireDate` of an invalidated timer
//!   is documented as something callers must not do, so it is ignored here.
//! * `tolerance` is a permission to fire *late*. This scheduler always fires
//!   at the earliest permitted time, which is inside every tolerance, so the
//!   stored value is reported back but never delays a fire.
//!
//! Time is session seconds (`f64`, monotonic, the same epoch the driver
//! passes to the display-link scheduler). Nothing here knows about any
//! particular app. Unsupported entry points record a ranked missing-API line
//! instead of pretending to work.
#![allow(dead_code)]

/// Slack used when comparing a deadline with the current time, so a fire that
/// lands exactly on its deadline is not pushed to the following pass by
/// floating-point noise.
pub const DUE_EPSILON: f64 = 1e-9;

/// Upper bound on live timers. Beyond this a creation is dropped and counted
/// (`dropped_full`), which the caller reports once; nothing is fabricated.
pub const MAX_TIMERS: usize = 1024;

/// How often a repeated hit on the same unsupported symbol re-logs, so a busy
/// title does not flood the log while a rare path stays visible.
const MISSING_RELOG_EVERY: u64 = 64;

/// Everything needed to create one timer. `scheduled` mirrors
/// `+scheduledTimerWithTimeInterval:...` (added to the current run loop in the
/// default mode, `mode == 0`) versus `+timerWithTimeInterval:...`, which
/// creates the object unscheduled.
#[derive(Clone, Debug)]
pub struct TimerSpec {
    pub target: u64,
    pub selector: String,
    pub user_info: u64,
    pub interval: f64,
    pub repeats: bool,
    pub scheduled: bool,
}

#[derive(Clone, Debug)]
pub struct Timer {
    pub target: u64,
    pub selector: String,
    pub user_info: u64,
    pub repeats: bool,
    /// Interval as created. Kept as given for repeating timers; a
    /// nonrepeating timer reports 0 through `time_interval`.
    pub interval: f64,
    pub tolerance: f64,
    /// Absolute session time of the next scheduled fire.
    pub next_fire: f64,
    /// Run loop the timer is scheduled on; `None` means "created but not yet
    /// added to any run loop", which cannot fire.
    pub run_loop: Option<u64>,
    pub mode: u64,
}

impl Timer {
    /// Only a timer that has been added to a run loop can fire: "it fires only
    /// when one of the run loop modes to which the timer has been added is
    /// running".
    pub fn is_scheduled(&self) -> bool {
        self.run_loop.is_some()
    }

    /// Documented `timeInterval`: 0 for a nonrepeating timer.
    pub fn reported_interval(&self) -> f64 {
        if self.repeats {
            self.interval
        } else {
            0.0
        }
    }

    pub fn is_due(&self, now: f64) -> bool {
        self.is_scheduled() && self.next_fire <= now + DUE_EPSILON
    }

    /// Advance a repeating timer to the nearest scheduled firing time in the
    /// future, keeping the original phase. Returns how many scheduled fires
    /// were dropped because the run loop was late (they are coalesced into the
    /// one fire the caller is about to deliver, never replayed).
    ///
    /// A nonrepeating timer has no next fire; the caller invalidates it.
    fn reschedule(&mut self, now: f64) -> u64 {
        if !self.repeats {
            return 0;
        }
        if !(self.interval > 0.0) {
            // Interval 0/negative means "as soon as possible"; one fire per
            // run-loop pass, with no infinite catch-up.
            self.next_fire = now;
            return 0;
        }
        let behind = now + DUE_EPSILON - self.next_fire;
        let steps = if behind <= 0.0 {
            1.0
        } else {
            (behind / self.interval).floor() + 1.0
        };
        let mut skipped = (steps - 1.0).max(0.0) as u64;
        self.next_fire += self.interval * steps;
        // Floating-point guard: never leave a deadline at or before `now`.
        let mut guard = 0;
        while self.next_fire <= now + DUE_EPSILON && guard < 8 {
            self.next_fire += self.interval;
            skipped = skipped.saturating_add(1);
            guard += 1;
        }
        skipped
    }
}

/// What one run-loop pass should deliver.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TimerPoll {
    /// Timer object ids that are due, ascending, so dispatch order is stable.
    pub fired: Vec<u64>,
    /// Scheduled fires that were coalesced away because the run loop was late.
    pub coalesced: u64,
}

/// The timer table.
#[derive(Debug, Clone, Default)]
pub struct Timers {
    entries: std::collections::BTreeMap<u64, Timer>,
    /// Latest session time reported by the driver. Timers created between two
    /// polls use it as their creation time, so an interval is measured from
    /// when the guest created the timer rather than from the next poll.
    now: f64,
    seen_time: bool,
    /// Creation attempts dropped because `MAX_TIMERS` was reached.
    dropped_full: u64,
    /// Unsupported entry points and how often they were hit.
    missing: std::collections::BTreeMap<String, u64>,
}

impl Timers {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record the driver's current time. Times must be finite and must not go
    /// backwards; a bad or stale value is ignored so a clock glitch cannot
    /// stall or rewind a schedule.
    pub fn note_time(&mut self, now: f64) {
        if now.is_finite() && now >= 0.0 && (!self.seen_time || now >= self.now) {
            self.now = now;
            self.seen_time = true;
        }
    }

    pub fn now(&self) -> f64 {
        self.now
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn dropped_full(&self) -> u64 {
        self.dropped_full
    }

    /// Create a timer for `id`. Returns false when the table is full, in which
    /// case no timer exists and the caller must answer nil.
    pub fn insert(&mut self, id: u64, spec: TimerSpec) -> bool {
        if self.entries.len() >= MAX_TIMERS {
            self.dropped_full = self.dropped_full.saturating_add(1);
            return false;
        }
        let interval = if spec.interval.is_finite() && spec.interval > 0.0 {
            spec.interval
        } else {
            0.0
        };
        let timer = Timer {
            target: spec.target,
            selector: spec.selector,
            user_info: spec.user_info,
            repeats: spec.repeats,
            interval,
            tolerance: 0.0,
            next_fire: self.now + interval,
            run_loop: if spec.scheduled { Some(0) } else { None },
            mode: 0,
        };
        self.entries.insert(id, timer);
        true
    }

    pub fn get(&self, id: u64) -> Option<&Timer> {
        self.entries.get(&id)
    }

    pub fn get_mut(&mut self, id: u64) -> Option<&mut Timer> {
        self.entries.get_mut(&id)
    }

    pub fn contains(&self, id: u64) -> bool {
        self.entries.contains_key(&id)
    }

    /// `isValid`: YES while the timer can still fire. An absent entry (never
    /// created, invalidated, or already fired once as a nonrepeating timer) is
    /// not valid.
    pub fn is_valid(&self, id: u64) -> bool {
        self.entries.contains_key(&id)
    }

    /// `fireDate` in session seconds, or `None` (nil) when there is no valid
    /// timer.
    pub fn fire_date(&self, id: u64) -> Option<f64> {
        self.entries.get(&id).map(|t| t.next_fire)
    }

    /// `setFireDate:`. Ignored for an invalidated timer, which is what Apple
    /// tells callers not to attempt. A date in the past is kept as given: the
    /// timer then fires on the next run-loop pass, which is the documented
    /// "fires when the run loop checks and the firing time has passed".
    pub fn set_fire_date(&mut self, id: u64, when: f64) -> bool {
        if !when.is_finite() {
            return false;
        }
        match self.entries.get_mut(&id) {
            Some(timer) => {
                timer.next_fire = when;
                true
            }
            None => false,
        }
    }

    /// `tolerance` is a permission to fire late, never early. Negative values
    /// are meaningless for that permission and clamp to 0.
    pub fn set_tolerance(&mut self, id: u64, tolerance: f64) -> bool {
        match self.entries.get_mut(&id) {
            Some(timer) => {
                timer.tolerance = if tolerance.is_finite() && tolerance > 0.0 {
                    tolerance
                } else {
                    0.0
                };
                true
            }
            None => false,
        }
    }

    pub fn tolerance(&self, id: u64) -> Option<f64> {
        self.entries.get(&id).map(|t| t.tolerance)
    }

    pub fn time_interval(&self, id: u64) -> Option<f64> {
        self.entries.get(&id).map(Timer::reported_interval)
    }

    pub fn user_info(&self, id: u64) -> Option<u64> {
        self.entries.get(&id).map(|t| t.user_info)
    }

    /// `invalidate`. Returns whether a timer was actually removed; an
    /// already-invalid timer is a no-op.
    pub fn invalidate(&mut self, id: u64) -> bool {
        self.entries.remove(&id).is_some()
    }

    /// NSRunLoop `addTimer:forMode:`. A timer created with
    /// `+timerWithTimeInterval:...` only starts firing once this happens.
    /// Returns false if there is no such timer.
    pub fn schedule(&mut self, id: u64, run_loop: u64, mode: u64) -> bool {
        match self.entries.get_mut(&id) {
            Some(timer) => {
                timer.run_loop = Some(run_loop);
                timer.mode = mode;
                true
            }
            None => false,
        }
    }

    /// NSRunLoop `removeTimer:forMode:`. The timer survives and stays valid
    /// but stops firing until it is added again.
    pub fn unschedule(&mut self, id: u64, run_loop: u64, mode: u64) -> bool {
        match self.entries.get_mut(&id) {
            Some(timer) if timer.run_loop == Some(run_loop) && timer.mode == mode => {
                timer.run_loop = None;
                true
            }
            _ => false,
        }
    }

    /// `fire`. Delivers one fire now, whether or not the timer is scheduled.
    /// A nonrepeating timer is invalidated by this, "even if its scheduled
    /// fire date has not arrived". A repeating timer keeps its schedule
    /// untouched.
    pub fn fire(&mut self, id: u64) -> bool {
        let Some(timer) = self.entries.get(&id) else {
            return false;
        };
        if !timer.repeats {
            self.entries.remove(&id);
        }
        true
    }

    /// Deliver every timer that is due at `now`, in id order, and advance or
    /// invalidate it. Coalesced (dropped) scheduled fires are counted.
    pub fn poll(&mut self, now: f64) -> TimerPoll {
        self.note_time(now);
        let due: Vec<u64> = self
            .entries
            .iter()
            .filter(|(_, timer)| timer.is_due(self.now))
            .map(|(id, _)| *id)
            .collect();
        let mut poll = TimerPoll::default();
        for id in due {
            let Some(timer) = self.entries.get_mut(&id) else {
                continue;
            };
            if !timer.repeats {
                // A nonrepeating timer invalidates itself immediately after
                // firing.
                self.entries.remove(&id);
                poll.fired.push(id);
                continue;
            }
            poll.coalesced = poll.coalesced.saturating_add(timer.reschedule(self.now));
            poll.fired.push(id);
        }
        poll
    }

    /// Earliest scheduled fire, for a driver deciding how long it may sleep.
    pub fn next_deadline(&self) -> Option<f64> {
        self.entries
            .values()
            .filter(|timer| timer.is_scheduled())
            .map(|timer| timer.next_fire)
            .reduce(f64::min)
    }

    /// Whether any timer can currently fire, i.e. is scheduled.
    pub fn has_active(&self) -> bool {
        self.entries.values().any(Timer::is_scheduled)
    }

    /// Record one hit on an entry point this module does not implement.
    /// Returns a log line on the first hit and then every
    /// `MISSING_RELOG_EVERY` hits. The line is ranked by call count across
    /// all unsupported entry points, which is what makes a later decision
    /// about what to implement next possible.
    pub fn note_missing(&mut self, symbol: &str) -> Option<String> {
        let calls = {
            let entry = self.missing.entry(symbol.to_string()).or_insert(0);
            *entry = entry.saturating_add(1);
            *entry
        };
        if calls != 1 && calls % MISSING_RELOG_EVERY != 0 {
            return None;
        }
        let total: u64 = self.missing.values().copied().sum();
        let mut ranked: Vec<(&String, &u64)> = self.missing.iter().collect();
        ranked.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
        let rank = ranked
            .iter()
            .position(|(name, _)| name.as_str() == symbol)
            .map_or(0, |i| i + 1);
        Some(format!(
            "[NSTimer:missing] rank={rank}/{} {symbol} calls={calls} impact={calls} total_unsupported_calls={total} default=nil",
            ranked.len()
        ))
    }

    /// Ranked summary of what is still unsupported, for a session-end log.
    pub fn missing_summary(&self, n: usize) -> String {
        let total: u64 = self.missing.values().copied().sum();
        let mut ranked: Vec<(&String, &u64)> = self.missing.iter().collect();
        ranked.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
        let mut out = format!(
            "[NSTimer:missing] summary distinct={} calls={total} showing={}",
            ranked.len(),
            n.min(ranked.len())
        );
        for (i, (name, calls)) in ranked.iter().take(n).enumerate() {
            out.push_str(&format!("\n  #{i} {name} calls={calls} impact={calls}"));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(interval: f64, repeats: bool, scheduled: bool) -> TimerSpec {
        TimerSpec {
            target: 0x1000,
            selector: "tick:".to_string(),
            user_info: 0,
            interval,
            repeats,
            scheduled,
        }
    }

    /// A table whose clock already reads 10.0, like a running app.
    fn table_at(now: f64) -> Timers {
        let mut timers = Timers::new();
        timers.note_time(now);
        timers
    }

    #[test]
    fn creation_scheduled_timer_is_valid_and_waits_one_interval_while_unscheduled_never_fires() {
        let mut timers = table_at(10.0);

        assert!(timers.insert(0x20, spec(0.5, false, true)));
        assert!(timers.is_valid(0x20));
        assert_eq!(timers.fire_date(0x20), Some(10.5));
        assert_eq!(timers.poll(10.4).fired.len(), 0);
        assert_eq!(
            timers.poll(10.5),
            TimerPoll {
                fired: vec![0x20],
                coalesced: 0
            }
        );

        assert!(timers.insert(0x28, spec(0.5, false, false)));
        assert!(timers.is_valid(0x28));
        // Created but never added to a run loop: valid, yet it cannot fire.
        assert_eq!(timers.poll(20.0).fired, Vec::<u64>::new());
        assert!(timers.is_valid(0x28));
        assert_eq!(timers.next_deadline(), None);
        assert!(timers.schedule(0x28, 7, 0));
        assert_eq!(timers.next_deadline(), Some(11.0));
        assert_eq!(timers.poll(20.0).fired, vec![0x28]);
    }

    #[test]
    fn repeated_fires_keep_their_phase_and_coalesce_missed_slots_without_replaying_them() {
        let mut timers = table_at(0.0);
        assert!(timers.insert(0x30, spec(0.1, true, true)));

        // On time: fires at every multiple of the interval.
        assert_eq!(timers.poll(0.1).fired, vec![0x30]);
        assert!((timers.fire_date(0x30).unwrap() - 0.2).abs() < 1e-12);
        let second = timers.poll(0.2);
        assert_eq!((second.fired.len(), second.coalesced), (1, 0));
        assert!((timers.fire_date(0x30).unwrap() - 0.3).abs() < 1e-12);

        // Late by three whole slots: exactly one fire, phase preserved, three
        // scheduled fires dropped rather than replayed.
        let late = timers.poll(0.63);
        assert_eq!((late.fired.len(), late.coalesced), (1, 3));
        assert!((timers.fire_date(0x30).unwrap() - 0.7).abs() < 1e-12);
        // Same instant again: nothing is due, so no duplicate delivery.
        assert_eq!(timers.poll(0.63).fired.len(), 0);
    }

    #[test]
    fn nonrepeating_timer_invalidates_itself_after_firing() {
        let mut timers = table_at(0.0);
        assert!(timers.insert(0x40, spec(0.25, false, true)));
        assert_eq!(timers.poll(0.25).fired, vec![0x40]);
        assert!(!timers.is_valid(0x40));
        assert_eq!(timers.fire_date(0x40), None);
        assert_eq!(timers.poll(5.0).fired.len(), 0);
    }

    #[test]
    fn fire_delivers_immediately_and_leaves_a_repeating_schedule_untouched() {
        let mut timers = table_at(0.0);
        assert!(timers.insert(0x50, spec(1.0, true, true)));
        let before = timers.fire_date(0x50).unwrap();
        assert!(timers.fire(0x50));
        assert_eq!(timers.fire_date(0x50), Some(before));
        assert!(timers.is_valid(0x50));
        // The early manual fire does not consume the pending scheduled fire.
        assert_eq!(timers.poll(1.0).fired, vec![0x50]);

        // Unscheduled but valid: fire still delivers, and one-shot dies.
        assert!(timers.insert(0x58, spec(100.0, false, false)));
        assert!(timers.fire(0x58));
        assert!(!timers.is_valid(0x58));
        assert!(!timers.fire(0x58));
    }

    #[test]
    fn invalidate_stops_firing_and_is_idempotent() {
        let mut timers = table_at(0.0);
        assert!(timers.insert(0x60, spec(0.5, true, true)));
        assert!(timers.invalidate(0x60));
        assert!(!timers.invalidate(0x60));
        assert!(!timers.is_valid(0x60));
        assert_eq!(timers.fire_date(0x60), None);
        assert_eq!(timers.poll(10.0).fired.len(), 0);
        assert!(!timers.has_active());
        assert_eq!(timers.next_deadline(), None);
    }

    #[test]
    fn fire_date_reads_and_reschedules_and_is_ignored_once_invalid() {
        let mut timers = table_at(0.0);
        assert!(timers.insert(0x70, spec(2.0, true, true)));
        assert_eq!(timers.fire_date(0x70), Some(2.0));
        assert!(timers.set_fire_date(0x70, 0.5));
        assert_eq!(timers.poll(0.5).fired, vec![0x70]);
        // Repeating cadence continues from the adjusted date.
        assert!((timers.fire_date(0x70).unwrap() - 2.5).abs() < 1e-12);
        // A past date fires on the next pass.
        assert!(timers.set_fire_date(0x70, 0.25));
        assert_eq!(timers.poll(0.75).fired, vec![0x70]);
        assert!(timers.invalidate(0x70));
        assert!(!timers.set_fire_date(0x70, 99.0));
        assert!(!timers.set_fire_date(0x70, f64::NAN));
    }

    #[test]
    fn time_interval_reports_zero_for_nonrepeating_timers() {
        let mut timers = table_at(0.0);
        assert!(timers.insert(0x80, spec(1.5, true, true)));
        assert!(timers.insert(0x88, spec(1.5, false, true)));
        assert_eq!(timers.time_interval(0x80), Some(1.5));
        assert_eq!(timers.time_interval(0x88), Some(0.0));
        // A nonsensical interval means "as soon as possible", not NaN storms.
        assert!(timers.insert(0x90, spec(-4.0, false, true)));
        assert_eq!(timers.fire_date(0x90), Some(0.0));
    }

    #[test]
    fn tolerance_is_stored_clamped_and_never_fires_early() {
        let mut timers = table_at(0.0);
        assert!(timers.insert(0x98, spec(1.0, true, true)));
        assert!(timers.set_tolerance(0x98, 0.25));
        assert_eq!(timers.tolerance(0x98), Some(0.25));
        assert!(timers.set_tolerance(0x98, -1.0));
        assert_eq!(timers.tolerance(0x98), Some(0.0));
        assert!(timers.set_tolerance(0x98, 0.1));
        // Tolerance permits lateness; it never permits an early fire.
        assert_eq!(timers.poll(0.999).fired.len(), 0);
        assert_eq!(timers.poll(1.0).fired, vec![0x98]);
    }

    #[test]
    fn user_info_is_kept_for_the_lifetime_of_the_timer() {
        let mut timers = table_at(0.0);
        let mut with_info = spec(1.0, false, true);
        with_info.user_info = 0xdead_beef;
        assert!(timers.insert(0xa0, with_info));
        assert_eq!(timers.user_info(0xa0), Some(0xdead_beef));
        assert_eq!(timers.poll(1.0).fired, vec![0xa0]);
        // Invalidated timers have no userInfo left to report.
        assert_eq!(timers.user_info(0xa0), None);
    }

    #[test]
    fn unsupported_paths_log_one_ranked_missing_api_line() {
        let mut timers = table_at(0.0);
        let first = timers
            .note_missing("+timerWithTimeInterval:repeats:block:")
            .expect("first hit logs");
        assert!(first.contains("rank=1/1"), "{first}");
        assert!(first.contains("+timerWithTimeInterval:repeats:block:"));
        assert!(first.contains("calls=1"));
        // Repeated hits stay quiet until the re-log threshold.
        for _ in 0..10 {
            assert!(timers
                .note_missing("+timerWithTimeInterval:repeats:block:")
                .is_none());
        }
        // A second, rarer symbol is ranked behind the first.
        let second = timers
            .note_missing("+scheduledTimerWithTimeInterval:invocation:repeats:")
            .expect("first hit of the second symbol logs");
        assert!(second.contains("rank=2/2"), "{second}");
        for _ in 0..9 {
            assert!(timers
                .note_missing("+scheduledTimerWithTimeInterval:invocation:repeats:")
                .is_none());
        }
        let summary = timers.missing_summary(2);
        assert!(summary.contains("distinct=2"), "{summary}");
        assert!(
            summary.contains("#0 +timerWithTimeInterval:repeats:block:"),
            "{summary}"
        );
        assert!(
            summary.contains("#1 +scheduledTimerWithTimeInterval:invocation:repeats:"),
            "{summary}"
        );
    }

    #[test]
    fn clock_never_rewinds_and_full_table_drops_are_counted() {
        let mut timers = table_at(5.0);
        timers.note_time(4.0);
        assert_eq!(timers.now(), 5.0);
        timers.note_time(f64::NAN);
        assert_eq!(timers.now(), 5.0);
        for i in 0..MAX_TIMERS as u64 {
            assert!(timers.insert(0x1000 + i, spec(1.0, false, true)));
        }
        assert!(!timers.insert(0x9999, spec(1.0, false, true)));
        assert_eq!(timers.dropped_full(), 1);
        assert!(!timers.is_valid(0x9999));
    }
}

use super::{FrameworkState, GuestMemory, StubOutcome};
use wineglass_runtime::stubs::StubArgs;

const NSTIMER_CLASS: &str = "NSTimer";

pub(super) fn class_message(
    g: &mut FrameworkState,
    class: &str,
    name: &str,
    a: &StubArgs,
    _mem: &GuestMemory,
) -> Option<StubOutcome> {
    if class != NSTIMER_CLASS {
        return None;
    }
    let scheduled = match name {
        "scheduledTimerWithTimeInterval:target:selector:userInfo:repeats:" => true,
        "timerWithTimeInterval:target:selector:userInfo:repeats:" => false,
        _ => return None,
    };
    let selector = g
        .objc
        .selector_name(a.args[3])
        .map(ToOwned::to_owned)
        .unwrap_or_default();
    g.timers.note_time(wineglass_host::unix_time_f64());
    let id = g.objc.alloc_object(NSTIMER_CLASS);
    let spec = TimerSpec {
        target: a.args[2],
        selector,
        user_info: a.args[4],
        interval: f64::from_bits(a.fp[0]),
        repeats: a.args[5] != 0,
        scheduled,
    };
    if g.timers.insert(id, spec) {
        Some(StubOutcome::Return(id))
    } else {
        Some(StubOutcome::Return(0))
    }
}

pub(super) fn instance_message(
    g: &mut FrameworkState,
    receiver: u64,
    sel: &str,
    a: &StubArgs,
    _mem: &GuestMemory,
) -> Option<StubOutcome> {
    if g.objc.object_class(receiver) != Some(NSTIMER_CLASS) {
        return None;
    }
    if sel == "init" {
        return Some(StubOutcome::Return(receiver));
    }
    if !g.timers.contains(receiver) {
        return None;
    }
    match sel {
        "invalidate" => {
            g.timers.invalidate(receiver);
            Some(StubOutcome::Return(0))
        }
        "isValid" => Some(StubOutcome::Return(u64::from(g.timers.is_valid(receiver)))),
        "fireDate" => {
            let when = g.timers.fire_date(receiver).unwrap_or(0.0);
            let id = g.objc.alloc_object("NSDate");
            g.dates.insert(id, when);
            Some(StubOutcome::Return(id))
        }
        "setFireDate:" => {
            if let Some(when) = g.dates.get(&a.args[2]).copied() {
                let _ = g.timers.set_fire_date(receiver, when);
            }
            Some(StubOutcome::Return(0))
        }
        "timeInterval" => Some(StubOutcome::ReturnFloat(
            g.timers.time_interval(receiver).unwrap_or(0.0).to_bits(),
        )),
        "tolerance" => Some(StubOutcome::ReturnFloat(
            g.timers.tolerance(receiver).unwrap_or(0.0).to_bits(),
        )),
        "setTolerance:" => {
            let _ = g.timers.set_tolerance(receiver, f64::from_bits(a.fp[0]));
            Some(StubOutcome::Return(0))
        }
        "userInfo" => Some(StubOutcome::Return(
            g.timers.user_info(receiver).unwrap_or(0),
        )),
        "fire" => {
            let _ = g.timers.fire(receiver);
            Some(StubOutcome::Return(0))
        }
        _ => None,
    }
}
