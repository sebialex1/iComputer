//! `mach_timebase_info`: the documented fraction, the right failure code.
//!
//! Guests convert `mach_absolute_time` ticks to nanoseconds with the fraction
//! this call returns:
//!
//! ```text
//! ns = ticks * numer / denom
//! ```
//!
//! so the pair must agree with whatever `mach_absolute_time` hands out. This
//! runtime answers `mach_absolute_time` in nanoseconds, which makes the correct
//! fraction 1/1 — a legal Apple timebase (Intel Macs report exactly that). A
//! 24 MHz counter instead implies 125/3, because one tick is `1e9 / 24e6 =
//! 125/3` ns exactly; that pair is modelled here too, as arithmetic rather than
//! as a claim about which value a given Apple part reports.
//!
//! Two things the previous stub got wrong, both fixed by the shape of this
//! module:
//!
//!   * **A null out-pointer was reported as success.** The old handler wrote
//!     nothing and returned `KERN_SUCCESS` when `info` was null. In xnu the
//!     user-visible wrapper dereferences `info`, and the underlying
//!     `mach_timebase_info_trap` copies the result out to that address, so an
//!     unusable address surfaces as `KERN_INVALID_ADDRESS` (1). Only a completed
//!     write is `KERN_SUCCESS`.
//!   * **Write failures were ignored.** The old handler discarded the result of
//!     its two writes with `let _ = …` and still returned success, so a guest
//!     pointing at unmapped memory saw `KERN_SUCCESS` with garbage in its struct.
//!
//! A third correction is about vocabulary: `mach_timebase_info` returns a
//! `kern_return_t`, not an `errno` and does not set `errno`. Callers check the
//! return value against `KERN_SUCCESS`.
//!
//! Sources: <https://github.com/apple-oss-distributions/xnu/blob/main/osfmk/mach/kern_return.h>
//! (`KERN_SUCCESS 0`, `KERN_INVALID_ADDRESS 1`, `KERN_INVALID_ARGUMENT 4`),
//! <https://github.com/apple-oss-distributions/xnu/blob/main/osfmk/kern/clock.c>
//! (`mach_timebase_info_trap` copies the timebase out to the caller's address),
//! <https://opensource.apple.com/source/xnu/xnu-3789.41.3/libsyscall/wrappers/mach_timebase_info.c.auto.html>
//! (the user wrapper fills in `info->numer`/`info->denom` and returns
//! `KERN_SUCCESS`), <https://developer.apple.com/documentation/driverkit/mach_timebase_info-c.func>
//! ("Returns fraction to multiply a value in mach tick units with to convert it
//! to nanoseconds", returns `KERN_SUCCESS` if `info` was filled in),
//! <https://developer.apple.com/documentation/apple-silicon/addressing-architectural-differences-in-your-macos-code>
//! (the documented `(machTime * numer) / denom` conversion).

// The conversion helpers exist for the 24 MHz counter path and for tests; the
// wired stub only needs `plan`/`write_outcome`/`Timebase::NANOSECOND`.
#![allow(dead_code)]

/// `KERN_SUCCESS`: the out parameter was filled in.
pub(crate) const KERN_SUCCESS: u64 = 0;
/// `KERN_INVALID_ADDRESS`: the caller's out pointer could not be written.
pub(crate) const KERN_INVALID_ADDRESS: u64 = 1;

/// `struct mach_timebase_info { uint32_t numer; uint32_t denom; }` — two
/// little-endian `uint32_t`s, eight bytes, no padding.
pub(crate) const TIMEBASE_BYTES: usize = 8;

/// The fraction that converts mach ticks to nanoseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Timebase {
    pub numer: u32,
    pub denom: u32,
}

impl Timebase {
    /// The fraction for a counter that counts nanoseconds: this runtime's
    /// `mach_absolute_time` returns nanoseconds, so 1/1 is the consistent pair
    /// (and is what Intel Macs report).
    pub(crate) const NANOSECOND: Timebase = Timebase { numer: 1, denom: 1 };

    /// The fraction for a counter running at `hz`, reduced: a 24 MHz counter
    /// gives 125/3 because one tick is `1e9 / 24e6` ns. Reduces by the greatest
    /// common divisor and returns `None` for a zero frequency or a fraction that
    /// does not reduce to a pair of `u32`s.
    pub(crate) fn for_hz(hz: u64) -> Option<Timebase> {
        if hz == 0 {
            return None;
        }
        let divisor = gcd(1_000_000_000, hz);
        let numer = 1_000_000_000u64 / divisor;
        let denom = hz / divisor;
        Some(Timebase {
            numer: u32::try_from(numer).ok()?,
            denom: u32::try_from(denom).ok()?,
        })
    }

    /// True for a usable fraction: both halves nonzero (a zero `denom` would
    /// divide by zero in every guest conversion).
    pub(crate) fn is_usable(self) -> bool {
        self.numer != 0 && self.denom != 0
    }

    /// `ns = ticks * numer / denom`, exact in 128 bits and saturating at
    /// `u64::MAX` instead of wrapping.
    pub(crate) fn ticks_to_nanos(self, ticks: u64) -> u64 {
        if !self.is_usable() {
            return 0;
        }
        let nanos = u128::from(ticks) * u128::from(self.numer) / u128::from(self.denom);
        u64::try_from(nanos).unwrap_or(u64::MAX)
    }

    /// `ticks = ns * denom / numer`, the inverse guests use for deadlines.
    pub(crate) fn nanos_to_ticks(self, nanos: u64) -> u64 {
        if !self.is_usable() {
            return 0;
        }
        let ticks = u128::from(nanos) * u128::from(self.denom) / u128::from(self.numer);
        u64::try_from(ticks).unwrap_or(u64::MAX)
    }

    /// The `mach_timebase_info` payload for this fraction.
    pub(crate) fn encode(self) -> [u8; TIMEBASE_BYTES] {
        let mut bytes = [0u8; TIMEBASE_BYTES];
        bytes[0..4].copy_from_slice(&self.numer.to_le_bytes());
        bytes[4..8].copy_from_slice(&self.denom.to_le_bytes());
        bytes
    }
}

fn gcd(a: u64, b: u64) -> u64 {
    let (mut a, mut b) = (a, b);
    while b != 0 {
        let t = a % b;
        a = b;
        b = t;
    }
    a
}

/// What the stub should do for one `mach_timebase_info(info)` call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Plan {
    /// Write these eight bytes at the caller's address; report `KERN_SUCCESS` if
    /// the write completes, `KERN_INVALID_ADDRESS` if it faults.
    Write([u8; TIMEBASE_BYTES]),
    /// The out pointer is null: nothing can be written, so report
    /// `KERN_INVALID_ADDRESS` as xnu's copy-out does.
    NullOutPointer,
}

/// Decides the call from the out-pointer alone. xnu distinguishes nothing else:
/// there is no size or flag argument and the timebase cannot fail once it is
/// known, so only the address decides success.
pub(crate) fn plan(info_ptr: u64, timebase: Timebase) -> Plan {
    if info_ptr == 0 {
        Plan::NullOutPointer
    } else {
        Plan::Write(timebase.encode())
    }
}

/// The `kern_return_t` for a call whose write already happened.
pub(crate) fn write_outcome(wrote: bool) -> u64 {
    if wrote {
        KERN_SUCCESS
    } else {
        KERN_INVALID_ADDRESS
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nanosecond_timebase_is_one_to_one_and_encodes_le() {
        let tb = Timebase::NANOSECOND;
        assert_eq!(tb.encode(), [1, 0, 0, 0, 1, 0, 0, 0]);
        assert_eq!(tb.ticks_to_nanos(1), 1);
        assert_eq!(tb.ticks_to_nanos(1_000), 1_000);
        assert_eq!(tb.nanos_to_ticks(1_000), 1_000);
        assert!(tb.is_usable());
    }

    #[test]
    fn a_24_mhz_counter_reduces_to_125_over_3() {
        let tb = Timebase::for_hz(24_000_000).unwrap();
        assert_eq!(
            tb,
            Timebase {
                numer: 125,
                denom: 3
            }
        );
        // One tick is exactly 125/3 ns; 24 ticks are exactly 1000 ns.
        assert_eq!(tb.ticks_to_nanos(24), 1_000);
        assert_eq!(tb.ticks_to_nanos(1), 41, "floored, as the fraction implies");
        assert_eq!(tb.nanos_to_ticks(1_000), 24);
        assert_eq!(tb.encode(), [125, 0, 0, 0, 3, 0, 0, 0]);
        // Other plausible rates reduce too.
        assert_eq!(
            Timebase::for_hz(1_000_000_000).unwrap(),
            Timebase { numer: 1, denom: 1 }
        );
        assert_eq!(
            Timebase::for_hz(1_000).unwrap(),
            Timebase {
                numer: 1_000_000,
                denom: 1
            }
        );
        assert_eq!(Timebase::for_hz(0), None, "zero frequency has no fraction");
    }

    #[test]
    fn conversion_saturates_instead_of_wrapping() {
        let tb = Timebase::for_hz(24_000_000).unwrap();
        assert_eq!(tb.ticks_to_nanos(u64::MAX), u64::MAX, "saturated");
        // Nanoseconds to ticks divides by 125, so the largest input still fits.
        assert_eq!(
            tb.nanos_to_ticks(u64::MAX),
            (u64::MAX as u128 * 3 / 125) as u64
        );
        assert_eq!(tb.nanos_to_ticks(u64::MAX), 442_721_857_769_029_238);
        // A fraction whose denominator exceeds its numerator multiplies upward
        // and saturates there.
        let stretching = Timebase { numer: 1, denom: 3 };
        assert_eq!(stretching.nanos_to_ticks(u64::MAX), u64::MAX, "saturated");
        assert_eq!(
            stretching.nanos_to_ticks(1_000),
            3_000,
            "exact when it fits"
        );
        // A zero denominator is unusable and cannot divide by zero.
        let broken = Timebase { numer: 1, denom: 0 };
        assert!(!broken.is_usable());
        assert_eq!(broken.ticks_to_nanos(123), 0);
        assert_eq!(broken.nanos_to_ticks(123), 0);
        let zero_numer = Timebase { numer: 0, denom: 1 };
        assert!(!zero_numer.is_usable());
        assert_eq!(zero_numer.nanos_to_ticks(123), 0);
    }

    #[test]
    fn success_path_writes_both_halves() {
        let plan = plan(0x10_0000, Timebase::NANOSECOND);
        assert_eq!(plan, Plan::Write([1, 0, 0, 0, 1, 0, 0, 0]));
        // The caller's write completed, so the return is KERN_SUCCESS.
        assert_eq!(write_outcome(true), KERN_SUCCESS);
        assert_eq!(write_outcome(true), 0);
    }

    #[test]
    fn null_out_pointer_reports_invalid_address_not_success() {
        // The old stub returned KERN_SUCCESS here without writing anything.
        assert_eq!(plan(0, Timebase::NANOSECOND), Plan::NullOutPointer);
        assert_eq!(KERN_INVALID_ADDRESS, 1, "xnu kern_return.h");
        assert_eq!(write_outcome(false), KERN_INVALID_ADDRESS);
        assert_ne!(write_outcome(false), KERN_SUCCESS);
    }

    #[test]
    fn a_failed_write_is_not_reported_as_success() {
        // The old stub ignored write failures and still returned success.
        for wrote in [false, true] {
            let outcome = write_outcome(wrote);
            assert_eq!(outcome == KERN_SUCCESS, wrote);
        }
    }

    #[test]
    fn conversion_matches_the_documented_formula() {
        // ns = (machTime * numer) / denom, as Apple's migration note writes it.
        for (hz, ticks, expect) in [
            (1_000_000_000u64, 1_234_567u64, 1_234_567u64),
            (24_000_000, 24, 1_000),
        ] {
            let tb = Timebase::for_hz(hz).unwrap();
            let ns = (u128::from(ticks) * u128::from(tb.numer) / u128::from(tb.denom)) as u64;
            assert_eq!(ns, expect, "hz={hz} ticks={ticks}");
            assert_eq!(tb.ticks_to_nanos(ticks), expect);
        }
    }
}
