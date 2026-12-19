//! Pure Darwin clock adapters; neither queues nor blocks guest work.
use super::*;
use std::time::{SystemTime, UNIX_EPOCH};

const NOW: u64 = 0;
const FOREVER: u64 = u64::MAX;
const CONTINUOUS_TAG: u64 = 1 << 63;
const WALL_CLOCK_BIT: u64 = 1 << 62;
const WALL_NOW: u64 = !1;
const MAX_TICKS: u64 = WALL_CLOCK_BIT - 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Clock {
    Uptime,
    Continuous,
    Wall,
}

fn adjust_dispatch_time(when: u64, delta: i64, now: impl FnOnce(Clock) -> u64) -> u64 {
    if when == FOREVER {
        return FOREVER;
    }

    // Darwin GCD uses raw positive uptime ticks, tagged continuous ticks,
    // or negated wall-clock nanoseconds. Its three "now" sentinels are not
    // concrete deadlines. This guest's mach_timebase_info reports 1:1.
    let (clock, base) = match when {
        NOW => (Clock::Uptime, now(Clock::Uptime).max(1)),
        CONTINUOUS_TAG => (Clock::Continuous, now(Clock::Continuous).max(1)),
        WALL_NOW => (Clock::Wall, now(Clock::Wall)),
        value if value & CONTINUOUS_TAG == 0 => (Clock::Uptime, value),
        value if value & WALL_CLOCK_BIT == 0 => (Clock::Continuous, value & !CONTINUOUS_TAG),
        value => (Clock::Wall, value.wrapping_neg()),
    };
    if base > MAX_TICKS {
        return FOREVER;
    }

    let target = i128::from(base) + i128::from(delta);
    if target >= i128::from(MAX_TICKS) {
        return FOREVER;
    }
    match clock {
        Clock::Uptime => target.max(1) as u64,
        Clock::Continuous => CONTINUOUS_TAG | (target.max(1) as u64),
        Clock::Wall => {
            if target < 1 {
                WALL_NOW
            } else {
                (target as u64).wrapping_neg()
            }
        }
    }
}

fn host_clock(which: Clock) -> u64 {
    match which {
        // The current runtime provides a single host monotonic clock source
        // for its 1:1 guest mach timebase. Preserve the encoded domain, but
        // do not claim a separate suspend-aware clock or scheduler yet.
        Clock::Uptime | Clock::Continuous => wineglass_host::monotonic_nanos(),
        Clock::Wall => SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |time| time.as_nanos().min(u128::from(u64::MAX)) as u64),
    }
}

fn time_difference(later: u64, earlier: u64) -> f64 {
    // Darwin AArch64 time_t is a signed LP64 long. Widen before subtracting:
    // converting the two operands first can lose small differences.
    (i128::from(later as i64) - i128::from(earlier as i64)) as f64
}

pub(super) fn install(reg: &mut StubRegistry) {
    reg.register(
        "dispatch_time",
        stub_handler(|a, _, _| {
            StubOutcome::Return(adjust_dispatch_time(
                a.args[0],
                a.args[1] as i64,
                host_clock,
            ))
        }),
    );
    reg.register(
        "difftime",
        stub_handler(|a, _, _| {
            StubOutcome::ReturnFloat(time_difference(a.args[0], a.args[1]).to_bits())
        }),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::GuestMemory;

    #[test]
    fn applies_signed_nanoseconds_and_uses_the_matching_now_clock() {
        let clock = |which| match which {
            Clock::Uptime => 500,
            Clock::Continuous => 750,
            Clock::Wall => 1000,
        };
        assert_eq!(adjust_dispatch_time(NOW, 123, clock), 623);
        assert_eq!(adjust_dispatch_time(623, -100, |_| unreachable!()), 523);
        assert_eq!(
            adjust_dispatch_time(CONTINUOUS_TAG, 75, clock),
            CONTINUOUS_TAG | 825
        );
        let wall = adjust_dispatch_time(WALL_NOW, 250, clock);
        assert_eq!(wall, 1250u64.wrapping_neg());
        assert_eq!(
            adjust_dispatch_time(wall, -100, |_| unreachable!()),
            1150u64.wrapping_neg()
        );
    }

    #[test]
    fn keeps_forever_and_handles_limits_without_wrapping_into_another_clock() {
        let unused = |_| unreachable!();
        assert_eq!(adjust_dispatch_time(FOREVER, i64::MIN, unused), FOREVER);
        assert_eq!(adjust_dispatch_time(MAX_TICKS - 1, 1, unused), FOREVER);
        assert_eq!(adjust_dispatch_time(MAX_TICKS + 1, -2, unused), FOREVER);
        assert_eq!(adjust_dispatch_time(120, i64::MAX, unused), FOREVER);
        assert_eq!(adjust_dispatch_time(120, i64::MIN, unused), 1);
        assert_eq!(
            adjust_dispatch_time(CONTINUOUS_TAG | 120, -120, unused),
            CONTINUOUS_TAG | 1
        );
        assert_eq!(
            adjust_dispatch_time(120u64.wrapping_neg(), -121, unused),
            WALL_NOW
        );
        assert_eq!(adjust_dispatch_time(NOW, 0, |_| 0), 1);
    }

    #[test]
    fn signed_time_t_is_subtracted_before_rounding_to_float() {
        assert_eq!(time_difference((-100i64) as u64, (-40i64) as u64), -60.0);
        assert_eq!(
            time_difference(9_007_199_254_740_993, 9_007_199_254_740_992),
            1.0
        );
        assert_eq!(
            time_difference(i64::MAX as u64, i64::MIN as u64),
            18_446_744_073_709_551_616.0
        );
    }

    #[test]
    fn writes_difftime_to_scalar_fp_and_dispatch_deadline_to_integer_return() {
        let mut reg = StubRegistry::new();
        install(&mut reg);
        let mut mem = GuestMemory::new();
        assert_eq!(
            reg.dispatch("_difftime", [40, 100, 0, 0, 0, 0, 0, 0], 0, 0, 0, &mut mem),
            Some(StubOutcome::ReturnFloat((-60.0f64).to_bits()))
        );
        assert_eq!(
            reg.dispatch(
                "_dispatch_time",
                [100, (-60i64) as u64, 0, 0, 0, 0, 0, 0],
                0,
                0,
                0,
                &mut mem
            ),
            Some(StubOutcome::Return(40))
        );
    }
}
