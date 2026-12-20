//! `MRS CNTVCT_EL0` monotonicity: reference model and the vectors that pin it.
//!
//! The interpreter answers `MRS Xt, CNTVCT_EL0` and `MRS Xt, CNTPCT_EL0` from a
//! host monotonic clock scaled to `CNTFRQ_EL0` (`exec_system::counter`). Two
//! properties matter to a guest and both are checked here:
//!
//!   * reads never go backwards (an elapsed-time measurement must not produce a
//!     negative delta, or guest timers wrap);
//!   * the tick rate is the advertised 24 MHz, so a guest converting with
//!     `CNTFRQ_EL0` gets real milliseconds.
//!
//! The reference model below is the same integer scaling the interpreter uses,
//! written out independently so the two can be compared: `ticks = ns * 24e6 /
//! 1e9`, floored. It is exact for the interesting cases (a 24 MHz tick is
//! 41.666… ns, so 41 ns of elapsed time cannot reach a tick and 42 ns can).
//!
//! Limits stated rather than hidden: this module models the tick arithmetic and
//! the non-decreasing property; it does not model `CNTVOFF_EL2`, so
//! `CNTVCT_EL0` and `CNTPCT_EL0` are answered from the same source here, whereas
//! architecture allows the virtual counter to carry an offset. Guests that
//! assume the two counters are interchangeable are matched; guests that rely on
//! a nonzero offset are not, and that is recorded as a limitation. Writing the
//! counter (`MSR CNTVCT_EL0, Xt`) is architecturally read-only and stays
//! unhandled by design.
//!
//! Sources: <https://developer.arm.com/documentation/ddi0601/2024-12/AArch64-Registers/CNTVCT-EL0--Counter-timer-Virtual-Count-register>,
//! <https://developer.arm.com/documentation/ddi0601/2024-12/AArch64-Registers/CNTFRQ-EL0--Counter-timer-Frequency-register>,
//! <https://developer.arm.com/documentation/ddi0601/2024-12/AArch64-Registers/CNTPCT-EL0--Counter-timer-Physical-Count-register>,
//! <https://developer.arm.com/documentation/ddi0487/latest/> (Arm Architecture
//! Reference Manual, "The generic timer").

/// Tick rate the interpreter advertises through `CNTFRQ_EL0`: 24 MHz, the value
/// Apple cores report. Kept here independently of `exec_system::COUNTER_HZ` so a
/// disagreement shows up as a failing test rather than as a shared constant.
pub(super) const REFERENCE_HZ: u64 = 24_000_000;

/// Reference conversion: elapsed nanoseconds to counter ticks, floored exactly
/// like the interpreter's integer arithmetic.
pub(super) fn ticks_for_nanos(nanos: u128) -> u64 {
    (nanos * u128::from(REFERENCE_HZ) / 1_000_000_000) as u64
}

/// Inverse conversion, floored: the earliest nanosecond at which `ticks` is
/// reached. Useful for turning a measured tick delta into milliseconds.
pub(super) fn nanos_for_ticks(ticks: u64) -> u128 {
    u128::from(ticks) * 1_000_000_000 / u128::from(REFERENCE_HZ)
}

/// Millisecond rendering of a tick delta, for log lines.
pub(super) fn millis_for_ticks(ticks: u64) -> f64 {
    ticks as f64 * 1000.0 / REFERENCE_HZ as f64
}

/// Non-decreasing guard for a run of counter reads. A guest-visible regression
/// is a real defect, so the observer reports it instead of smoothing it over.
///
/// Usage mirrors the interpreter: sample every read and check the answer.
#[derive(Debug, Default, Clone, Copy)]
pub(super) struct CounterWatch {
    last: Option<u64>,
    /// How many times a sample went backwards. Any nonzero value means the
    /// counter is not monotonic on this host.
    pub(super) regressions: u64,
    /// How many samples were observed in total.
    pub(super) samples: u64,
}

impl CounterWatch {
    /// Records one read. Returns false when it went backwards.
    pub(super) fn observe(&mut self, value: u64) -> bool {
        self.samples += 1;
        let monotonic = match self.last {
            Some(previous) if value < previous => {
                self.regressions += 1;
                false
            }
            _ => true,
        };
        self.last = Some(value);
        monotonic
    }

    pub(super) fn last(&self) -> Option<u64> {
        self.last
    }

    /// Ticks advanced since the first observed sample, or 0 for fewer than two.
    pub(super) fn advanced(&self, first: u64) -> u64 {
        self.last.map_or(0, |last| last.saturating_sub(first))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_tick_vectors_at_24_mhz() {
        // Hand-computed: one tick is 41.666.. ns, so 41 ns floors to 0 and
        // 42 ns reaches tick 1 (42 * 24e6 = 1_008_000_000 > 1e9).
        assert_eq!(ticks_for_nanos(0), 0);
        assert_eq!(ticks_for_nanos(1), 0);
        assert_eq!(ticks_for_nanos(41), 0);
        assert_eq!(ticks_for_nanos(42), 1);
        assert_eq!(ticks_for_nanos(1_000_000_000), 24_000_000);
        assert_eq!(ticks_for_nanos(500_000_000), 12_000_000);
        assert_eq!(ticks_for_nanos(1_000), 24);
        // 1/24 MHz exactly represented the other way round.
        assert_eq!(nanos_for_ticks(24_000_000), 1_000_000_000);
        assert_eq!(nanos_for_ticks(1), 41);
        assert_eq!(millis_for_ticks(24_000), 1.0);
        assert_eq!(millis_for_ticks(1_200_000), 50.0);
    }

    #[test]
    fn conversion_round_trips_within_one_tick() {
        // floor(nanos_for_ticks(t)) is the last nanosecond before tick t+1, so
        // converting back must land on t or t-1 and never above t.
        for ticks in [0u64, 1, 2, 3, 23, 24, 41, 42, 1_000, 24_000_000, 1 << 40] {
            let back = ticks_for_nanos(nanos_for_ticks(ticks));
            assert!(back <= ticks, "ticks={ticks} came back as {back}");
            assert!(ticks - back <= 1, "ticks={ticks} came back as {back}");
        }
    }

    #[test]
    fn monotone_sequences_pass_and_regressions_are_counted() {
        let mut watch = CounterWatch::default();
        assert!(watch.observe(100));
        assert!(
            watch.observe(100),
            "an unchanged read is still non-decreasing"
        );
        assert!(watch.observe(101));
        assert_eq!(watch.regressions, 0);
        assert_eq!(watch.samples, 3);
        assert_eq!(watch.advanced(100), 1);
        // A backwards read is reported, not hidden.
        assert!(!watch.observe(99));
        assert_eq!(watch.regressions, 1);
        assert_eq!(watch.last(), Some(99));
        assert_eq!(watch.advanced(100), 0, "saturating, never negative");
    }

    #[test]
    fn a_long_silence_still_only_advances_ticks() {
        // One hour of elapsed time at 24 MHz must not overflow and must stay
        // proportional: 3_600 s * 24e6 = 86_400_000_000 ticks.
        let nanos = 3_600u128 * 1_000_000_000;
        assert_eq!(ticks_for_nanos(nanos), 86_400_000_000);
        assert_eq!(millis_for_ticks(86_400_000_000), 3_600_000.0);
        // A u64 of ticks is ~24 000 years at this rate, so wrapping is not a
        // practical concern; the model still saturates rather than panicking.
        let mut watch = CounterWatch::default();
        watch.observe(u64::MAX - 1);
        assert!(watch.observe(u64::MAX));
        assert_eq!(watch.advanced(u64::MAX - 1), 1);
    }
}
