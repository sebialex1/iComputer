//! The display's refresh rate, asked of the platform and converted to the number
//! the guest is given.
//!
//! Android reports a refresh rate as a `float` in frames per second, from
//! `Display.getRefreshRate()`. The display is reached through the activity's
//! window: `View.getDisplay()` returns "the logical display to which the view's
//! window has been attached", and `null` if the view is not attached, so a query
//! before the first layout legitimately has no answer.
//!
//! iOS reports the same fact as an integer. `UIScreen.maximumFramesPerSecond` is
//! an `NSInteger` — "the maximum number of frames per second a screen can render",
//! up to 120 on ProMotion — and `CADisplayLink.preferredFramesPerSecond` defaults
//! to `0`, "which is equivalent to the display's maximum refresh rate, such as a
//! `UIScreen` instance's `maximumFramesPerSecond` property". So the conversion from
//! Android's float to the guest's integer is part of the contract, not an
//! incidental rounding: the guest only ever sees whole frames per second.
//!
//! Two rules follow, and both are enforced here rather than left to callers:
//!
//! * A rate that is not a plausible refresh rate is not an answer. Android can
//!   report `0.0` while the display is off, and a non-finite value would poison
//!   any period derived from it. Those fall back to [`FALLBACK_HZ`] and the
//!   fallback is visible to the caller, instead of a frame period of infinity.
//! * Rounding is to the nearest whole frame per second. `59.940059` is a 60 Hz
//!   mode that cannot be expressed exactly in binary, and giving the guest 59
//!   would shorten every frame period by about 1.7%.
//!
//! What this is not: a source of the rate for the display-link scheduler. That
//! scheduler hardcodes 60 Hz in `wineglass-frameworks/src/display_link.rs`, which
//! is not this task's file; the patch that hands it this number is in the task log
//! `docs/android-port-handoff/agents/T416.md`.

use std::sync::atomic::{AtomicU32, Ordering};

use android_activity::AndroidApp;

use crate::intent::with_activity;

/// The rate used when the platform gives no usable answer, and the rate the whole
/// host assumed before this query existed. 60 Hz is the mainstream Android and
/// iPhone panel rate, and it is the safe assumption: a guest told 60 on a 120 Hz
/// panel drops frames it never asked to keep, while a guest told 120 on a 60 Hz
/// panel would run its display link twice as fast as the panel can show.
pub const FALLBACK_HZ: u32 = 60;

/// The largest refresh rate treated as plausible. No shipping display is close:
/// the fastest consumer panels are 240-500 Hz, and the bound exists only to reject
/// obvious garbage before it becomes a frame period.
pub const MAX_PLAUSIBLE_HZ: f32 = 1000.0;

/// The smallest refresh rate treated as plausible. Below one frame per second the
/// value is not a display rate any guest could schedule against.
pub const MIN_PLAUSIBLE_HZ: f32 = 1.0;

/// Converts a raw `Display.getRefreshRate()` answer into the whole frames per
/// second the guest is given, or `None` when the answer is not a plausible rate.
///
/// The rounding is to nearest, halves away from zero, which is what
/// `f32::round` does and what an honest 59.94 Hz mode needs to become 60.
pub fn guest_hz(raw: f32) -> Option<u32> {
    if !raw.is_finite() || raw < MIN_PLAUSIBLE_HZ || raw > MAX_PLAUSIBLE_HZ {
        return None;
    }
    Some(raw.round() as u32)
}

/// [`guest_hz`] with the documented fallback, for callers that must always have a
/// rate to hand the guest.
pub fn guest_hz_or_fallback(raw: f32) -> u32 {
    guest_hz(raw).unwrap_or(FALLBACK_HZ)
}

/// The frame period in seconds for a rate, which is what a display link's cadence
/// is built from. `0` has no period, so it is rejected rather than turned into
/// infinity.
pub fn frame_duration(hz: u32) -> Option<f64> {
    if hz == 0 {
        None
    } else {
        Some(1.0 / f64::from(hz))
    }
}

/// Asks the platform for the display's refresh rate, in frames per second.
///
/// The display is reached the way any view reaches it: the activity's window, its
/// decor view, and that view's display. A window that is not attached to a display
/// yet is reported as an error rather than as a rate, so a caller can tell "not
/// yet" from "60 Hz".
pub fn query_raw_hz(app: &AndroidApp) -> Result<f32, String> {
    let mut answered: Option<f32> = None;
    with_activity(app, "display refresh rate", |env, activity| {
        let window = env
            .call_method(activity, "getWindow", "()Landroid/view/Window;", &[])?
            .l()?;
        let decor = env
            .call_method(&window, "getDecorView", "()Landroid/view/View;", &[])?
            .l()?;
        let display = env
            .call_method(&decor, "getDisplay", "()Landroid/view/Display;", &[])?
            .l()?;
        // "null if the view is not currently attached to a window".
        if display.as_raw().is_null() {
            return Ok(());
        }
        let rate = env
            .call_method(&display, "getRefreshRate", "()F", &[])?
            .f()?;
        answered = Some(rate);
        Ok(())
    })?;
    answered.ok_or_else(|| "display refresh rate: the window has no display yet".to_string())
}

/// The rate to give the guest: the platform's answer when it is plausible, and
/// [`FALLBACK_HZ`] otherwise. This never fails, because a guest that asks how fast
/// the screen refreshes must get an answer even before the window is attached.
pub fn query_hz(app: &AndroidApp) -> u32 {
    match query_raw_hz(app) {
        Ok(raw) => guest_hz_or_fallback(raw),
        Err(_) => FALLBACK_HZ,
    }
}

/// The rate published at startup, with `0` meaning "nobody has published one".
static PUBLISHED_HZ: AtomicU32 = AtomicU32::new(0);

/// Asks the platform once and remembers the answer for the rest of the process.
///
/// The guest's launch path does not carry the `AndroidApp` — it is handed a bundle
/// and a mailbox on a worker — so the rate is published where the activity is in
/// hand and read where the display link is built. This is the same shape the
/// import callback uses to hand a picker result back across the JNI boundary.
pub fn publish(app: &AndroidApp) -> u32 {
    let hz = query_hz(app);
    PUBLISHED_HZ.store(hz, Ordering::Relaxed);
    hz
}

/// The rate published by [`publish`], or [`FALLBACK_HZ`] if nothing published one
/// yet. A guest that launches before the query has run therefore behaves exactly
/// as it did before this module existed.
pub fn current_hz() -> u32 {
    match PUBLISHED_HZ.load(Ordering::Relaxed) {
        0 => FALLBACK_HZ,
        hz => hz,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whole_rates_pass_through_unchanged() {
        for hz in [1u32, 24, 30, 48, 60, 90, 120, 144, 240] {
            assert_eq!(guest_hz(hz as f32), Some(hz), "{hz} Hz");
        }
    }

    #[test]
    fn binary_inexact_panel_rates_round_to_the_nominal_rate() {
        // The rates Android actually reports for common modes: 1080p60 panels
        // report 59.94 or 60.000004, and high-refresh panels report values such as
        // 119.88 or 89.999. All of them are the nominal integer the guest expects.
        let cases = [
            (59.940_059_f32, 60u32),
            (60.000_004, 60),
            (59.999_996, 60),
            (119.880_119, 120),
            (120.000_24, 120),
            (89.999_43, 90),
            (143.999_11, 144),
        ];
        for (raw, expected) in cases {
            assert_eq!(guest_hz(raw), Some(expected), "raw {raw}");
        }
    }

    #[test]
    fn implausible_answers_are_refused_rather_than_guessed() {
        // A display that is off can report zero, and non-finite values must never
        // reach a frame period.
        for raw in [
            0.0f32,
            -1.0,
            -60.0,
            0.5,
            f32::NAN,
            f32::INFINITY,
            f32::NEG_INFINITY,
            MAX_PLAUSIBLE_HZ + 1.0,
            f32::MAX,
        ] {
            assert_eq!(guest_hz(raw), None, "raw {raw}");
        }
        // The bounds themselves are accepted.
        assert_eq!(guest_hz(MIN_PLAUSIBLE_HZ), Some(1));
        assert_eq!(guest_hz(MAX_PLAUSIBLE_HZ), Some(1000));
    }

    #[test]
    fn the_fallback_is_used_only_when_there_is_no_answer() {
        assert_eq!(guest_hz_or_fallback(f32::NAN), FALLBACK_HZ);
        assert_eq!(guest_hz_or_fallback(0.0), FALLBACK_HZ);
        assert_eq!(guest_hz_or_fallback(120.0), 120);
        // And the fallback is the rate the host assumed before this query existed.
        assert_eq!(FALLBACK_HZ, 60);
    }

    #[test]
    fn frame_durations_match_the_rates() {
        assert_eq!(frame_duration(60), Some(1.0 / 60.0));
        assert_eq!(frame_duration(120), Some(1.0 / 120.0));
        // A 60 Hz period is 16.666... ms and a 120 Hz period is half of it, which
        // is the whole point of asking: the guest's cadence halves.
        let sixty = frame_duration(60).expect("60 Hz");
        let one_twenty = frame_duration(120).expect("120 Hz");
        assert!((sixty - 0.016_666_666_666_666_666).abs() < 1e-15);
        assert!((one_twenty * 2.0 - sixty).abs() < 1e-15);
        assert_eq!(frame_duration(0), None);
    }

    #[test]
    fn rounding_agrees_with_a_reference_across_the_plausible_range() {
        // Differential check against f64 rounding: every plausible rate must map to
        // the same integer as an independent implementation, including the quarter
        // steps where f32 rounding could differ from f64 rounding.
        let mut checked = 0u32;
        let mut step = MIN_PLAUSIBLE_HZ;
        while step <= 240.0 {
            let expected = (f64::from(step)).round() as u32;
            assert_eq!(guest_hz(step), Some(expected), "raw {step}");
            checked += 1;
            step += 0.25;
        }
        assert!(checked > 900, "checked only {checked} rates");
    }

    #[test]
    fn the_published_rate_is_what_the_guest_reads_back() {
        // The launch path cannot see the activity, so the rate it schedules against
        // must survive a publish/read across that boundary. Only this test touches
        // the static, so the value it reads is the one it published.
        assert_eq!(publish_from(120.0), 120);
        assert_eq!(current_hz(), 120);
        assert_eq!(publish_from(90.0), 90);
        assert_eq!(current_hz(), 90);
    }

    /// [`publish`] without an activity: the same store and load, so the test does
    /// not need a Java VM.
    fn publish_from(raw: f32) -> u32 {
        let hz = guest_hz_or_fallback(raw);
        PUBLISHED_HZ.store(hz, Ordering::Relaxed);
        hz
    }
}
