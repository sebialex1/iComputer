//! `UIScreen.brightness`: documented screen-brightness semantics.
//!
//! Apple documents this property as follows: it is only supported on the main
//! screen; its value is "a number between `0.0` and `1.0`, inclusive, where
//! `0.0` is the minimum brightness and `1.0` is the maximum brightness"; and
//! brightness changes remain in effect until the device is locked, at which
//! point the system restores the setting from Settings or Control Center. The
//! same screen also exposes `wantsSoftwareDimming`, which asks for dimming below
//! the hardware minimum to be emulated in software.
//!
//! What this module implements:
//!
//! * A stored brightness value in `0.0...=1.0`. A write is clamped into that
//!   interval, because the documented domain of the property is that interval;
//!   a non-finite write is refused and leaves the previous value in place
//!   rather than poisoning the state with NaN.
//! * A read returns the value the guest last set. Before the guest has set
//!   anything, the real value is the system's current brightness, which this
//!   runtime cannot observe: the read answers `1.0` (the documented maximum) and
//!   records one ranked missing-API line saying the system value is not
//!   readable, instead of silently inventing a plausible-looking number.
//! * `wantsSoftwareDimming` is stored and reported. Emulating dimming below the
//!   hardware minimum is not implemented, so the request is recorded and logged
//!   once rather than asserted to have taken effect.
//! * Lock-driven restore is not modelled: nothing in this runtime observes a
//!   device lock, so a set value stays until the guest sets another. That is
//!   stated here rather than pretended to be tracked.
//!
//! What this module does not do: change the display backlight. This crate has no
//! path to the platform's brightness control, so every accepted set logs
//! `applied=no reason=no-display-backlight-hook` with the value it stored. The
//! guest-observable value is correct; the physical screen is untouched, and that
//! is visible in the log instead of being implied.
//!
//! Single-display note: this runtime models one display, so the documented
//! "only supported on the main screen" restriction holds by construction: every
//! `UIScreen` here is the main screen.
#![allow(dead_code)]

/// Documented lower bound of `UIScreen.brightness`.
pub const MIN_BRIGHTNESS: f64 = 0.0;
/// Documented upper bound of `UIScreen.brightness`.
pub const MAX_BRIGHTNESS: f64 = 1.0;

/// What a read answered, and whether the value is the guest's or a fallback.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Reading {
    pub value: f64,
    /// True when no value has been set and this is the documented-maximum
    /// fallback for an unreadable system brightness.
    pub is_fallback: bool,
}

/// What a write did.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Write {
    /// The value stored after clamping; `None` when the write was refused.
    pub stored: Option<f64>,
    /// The raw value the caller asked for.
    pub requested: f64,
    /// True when the stored value differs from the request.
    pub clamped: bool,
    /// True when the request was refused because it was not finite.
    pub refused: bool,
}

impl Write {
    pub fn changed(&self) -> bool {
        self.stored.is_some()
    }
}

/// Clamp a requested brightness into the documented interval.
///
/// Returns `None` for a non-finite request: NaN and infinity are not in the
/// documented domain, and storing one would make every later read meaningless.
pub fn clamp_brightness(requested: f64) -> Option<f64> {
    if !requested.is_finite() {
        return None;
    }
    Some(requested.clamp(MIN_BRIGHTNESS, MAX_BRIGHTNESS))
}

/// What a `UIScreen` selector does, decided without touching guest memory.
///
/// The glue matches on this instead of repeating the selector strings, so the
/// mapping is one table that the standalone tests can check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    ReadBrightness,
    WriteBrightness,
    ReadSoftwareDimming,
    WriteSoftwareDimming,
    Unmodelled,
}

/// Route one `UIScreen` selector.
pub fn action_for_selector(selector: &str) -> Action {
    match selector {
        "brightness" => Action::ReadBrightness,
        "setBrightness:" => Action::WriteBrightness,
        "wantsSoftwareDimming" => Action::ReadSoftwareDimming,
        "setWantsSoftwareDimming:" => Action::WriteSoftwareDimming,
        _ => Action::Unmodelled,
    }
}

#[derive(Debug, Clone, Default)]
pub struct BrightnessState {
    set_value: Option<f64>,
    wants_software_dimming: bool,
    writes: u64,
    reads: u64,
    refusals: u64,
    missing: MissingTally,
}

impl BrightnessState {
    pub fn new() -> Self {
        Self::default()
    }

    /// `UIScreen.brightness` getter.
    pub fn brightness(&mut self) -> Reading {
        self.reads += 1;
        match self.set_value {
            Some(value) => Reading {
                value,
                is_fallback: false,
            },
            None => {
                if let Some(line) =
                    self.missing
                        .record("brightness (system value)", true, 0)
                {
                    eprintln!("[wineglass:uiscreen] {line}");
                }
                Reading {
                    value: MAX_BRIGHTNESS,
                    is_fallback: true,
                }
            }
        }
    }

    /// `UIScreen.brightness` setter. Always answers with what happened, so the
    /// caller can log the applied/refused outcome.
    pub fn set_brightness(&mut self, requested: f64) -> Write {
        match clamp_brightness(requested) {
            Some(stored) => {
                self.set_value = Some(stored);
                self.writes += 1;
                Write {
                    stored: Some(stored),
                    requested,
                    clamped: stored != requested,
                    refused: false,
                }
            }
            None => {
                self.refusals += 1;
                Write {
                    stored: None,
                    requested,
                    clamped: false,
                    refused: true,
                }
            }
        }
    }

    /// The last accepted value, if the guest ever set one.
    pub fn last_set(&self) -> Option<f64> {
        self.set_value
    }

    pub fn wants_software_dimming(&self) -> bool {
        self.wants_software_dimming
    }

    /// Returns true when this call turned the request on, so the caller can log
    /// the unimplemented soft-dimming path once per real change.
    pub fn set_wants_software_dimming(&mut self, wants: bool) -> bool {
        let changed = wants != self.wants_software_dimming;
        self.wants_software_dimming = wants;
        changed
    }

    pub fn writes(&self) -> u64 {
        self.writes
    }

    pub fn reads(&self) -> u64 {
        self.reads
    }

    pub fn refusals(&self) -> u64 {
        self.refusals
    }

    pub fn note_unsupported(
        &mut self,
        selector: &str,
        on_main_thread: bool,
        call_site: u64,
    ) -> Option<String> {
        self.missing.record(selector, on_main_thread, call_site)
    }

    pub fn missing_distinct(&self) -> usize {
        self.missing.distinct()
    }
}

// ---- Ranked missing-API accounting ---------------------------------------
// Same weights as the shared missing-API log so ranks are comparable: a call
// counts once, a main-thread call four more, and every call may consume a
// fabricated default, so it counts once more.

#[derive(Debug, Clone, Default)]
struct MissingHit {
    calls: u64,
    main_calls: u64,
    first_site: u64,
}

#[derive(Debug, Clone, Default)]
pub struct MissingTally {
    entries: Vec<(String, MissingHit)>,
}

fn impact(hit: &MissingHit) -> u64 {
    hit.calls + hit.main_calls * 4 + hit.calls
}

impl MissingTally {
    fn record(&mut self, selector: &str, on_main_thread: bool, call_site: u64) -> Option<String> {
        let first = !self.entries.iter().any(|(name, _)| name == selector);
        if first {
            self.entries.push((
                selector.to_owned(),
                MissingHit {
                    calls: 0,
                    main_calls: 0,
                    first_site: call_site,
                },
            ));
        }
        let hit = self
            .entries
            .iter_mut()
            .find(|(name, _)| name == selector)
            .map(|(_, hit)| hit)?;
        hit.calls += 1;
        if on_main_thread {
            hit.main_calls += 1;
        }
        let (calls, main_calls, first_site, score) =
            (hit.calls, hit.main_calls, hit.first_site, impact(hit));
        if !first {
            return None;
        }
        let mut ranked: Vec<(&str, u64)> = self
            .entries
            .iter()
            .map(|(name, hit)| (name.as_str(), impact(hit)))
            .collect();
        ranked.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
        let rank = ranked.iter().position(|(name, _)| *name == selector)?;
        Some(format!(
            "[wineglass:uiscreen] missing-API rank #{}/{} [sel] UIScreen {selector} impact={score} calls={calls} main={main_calls} first_site=0x{first_site:x}",
            rank + 1,
            ranked.len(),
        ))
    }

    fn distinct(&self) -> usize {
        self.entries.len()
    }
}

#[cfg(not(wg_standalone_core))]
mod guest {
    use super::BrightnessState;
    use crate::{FrameworkState, GuestMemory, StubOutcome};
    use wineglass_runtime::stubs::StubArgs;

    const CLASS: &str = "UIScreen";

    pub(super) fn instance_message(
        g: &mut FrameworkState,
        receiver: u64,
        sel: &str,
        a: &StubArgs,
        _mem: &mut GuestMemory,
    ) -> Option<StubOutcome> {
        if g.objc.object_class(receiver)? != CLASS {
            return None;
        }
        match super::action_for_selector(sel) {
            super::Action::ReadBrightness => {
                let reading = g.screen_brightness.brightness();
                if reading.is_fallback {
                    eprintln!(
                        "[wineglass:uiscreen] brightness read fallback value={:.3} reason=system-value-unreadable",
                        reading.value
                    );
                }
                Some(StubOutcome::ReturnFloat(reading.value.to_bits()))
            }
            super::Action::WriteBrightness => {
                let requested = f64::from_bits(a.fp[0]);
                let write = g.screen_brightness.set_brightness(requested);
                match write.stored {
                    Some(stored) => {
                        eprintln!(
                            "[wineglass:uiscreen] brightness set requested={requested:.3} stored={stored:.3} clamped={} applied=no reason=no-display-backlight-hook",
                            write.clamped
                        );
                    }
                    None => {
                        eprintln!(
                            "[wineglass:uiscreen] brightness refused requested={requested} reason=not-finite"
                        );
                        if let Some(line) =
                            g.screen_brightness
                                .note_unsupported("setBrightness: (non-finite)", a.on_main_thread, a.call_site)
                        {
                            eprintln!("{line}");
                        }
                    }
                }
                Some(StubOutcome::Return(0))
            }
            super::Action::ReadSoftwareDimming => Some(StubOutcome::Return(u64::from(
                g.screen_brightness.wants_software_dimming(),
            ))),
            super::Action::WriteSoftwareDimming => {
                let wants = a.args[2] != 0;
                if g.screen_brightness.set_wants_software_dimming(wants) && wants {
                    // Below-hardware-minimum dimming needs a software dimming
                    // layer this runtime does not have; the request is stored
                    // and reported, not silently dropped.
                    eprintln!(
                        "[wineglass:uiscreen] software-dimming requested applied=no reason=no-software-dimming-layer"
                    );
                }
                Some(StubOutcome::Return(0))
            }
            super::Action::Unmodelled => None,
        }
    }

    /// Direct access for tests in other modules.
    pub(super) fn state(g: &FrameworkState) -> &BrightnessState {
        &g.screen_brightness
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_before_any_write_is_the_documented_maximum_fallback() {
        let mut state = BrightnessState::new();
        let reading = state.brightness();
        // The system brightness is unobservable here, so the documented maximum
        // is the answer and the reading says it is a fallback.
        assert_eq!(reading.value, MAX_BRIGHTNESS);
        assert!(reading.is_fallback);
        assert_eq!(state.reads(), 1);
        assert_eq!(state.writes(), 0);
        // Only the first fallback read logs.
        let first = state.missing_distinct();
        assert_eq!(first, 1);
        assert!(state.brightness().is_fallback);
        assert_eq!(state.missing_distinct(), 1);
    }

    #[test]
    fn write_then_read_returns_the_written_value() {
        let mut state = BrightnessState::new();
        let write = state.set_brightness(0.42);
        assert_eq!(write.stored, Some(0.42));
        assert!(!write.clamped);
        assert!(!write.refused);
        assert!(write.changed());
        assert_eq!(state.writes(), 1);

        let reading = state.brightness();
        assert_eq!(reading.value, 0.42);
        // A real stored value is not a fallback, so nothing is logged for it.
        assert!(!reading.is_fallback);
        assert_eq!(state.missing_distinct(), 0);
    }

    #[test]
    fn bounds_are_inclusive_and_documented() {
        assert_eq!(clamp_brightness(0.0), Some(0.0));
        assert_eq!(clamp_brightness(1.0), Some(1.0));
        let mut state = BrightnessState::new();
        assert_eq!(state.set_brightness(0.0).stored, Some(0.0));
        assert_eq!(state.brightness().value, 0.0);
        assert_eq!(state.set_brightness(1.0).stored, Some(1.0));
        assert_eq!(state.brightness().value, 1.0);
    }

    #[test]
    fn out_of_range_writes_are_clamped_into_the_documented_interval() {
        let mut state = BrightnessState::new();
        let high = state.set_brightness(4.5);
        assert_eq!(high.stored, Some(1.0));
        assert!(high.clamped);
        assert_eq!(high.requested, 4.5);
        let low = state.set_brightness(-2.0);
        assert_eq!(low.stored, Some(0.0));
        assert!(low.clamped);
        assert_eq!(state.brightness().value, 0.0);
    }

    #[test]
    fn non_finite_writes_are_refused_and_keep_the_previous_value() {
        let mut state = BrightnessState::new();
        state.set_brightness(0.6);
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let write = state.set_brightness(bad);
            assert!(write.refused, "{bad}");
            assert_eq!(write.stored, None);
            assert!(!write.changed());
        }
        assert_eq!(state.refusals(), 3);
        // The earlier value survives, and no NaN reached the stored state.
        assert_eq!(state.brightness().value, 0.6);
    }

    #[test]
    fn last_set_reports_nothing_until_a_write_is_accepted() {
        let mut state = BrightnessState::new();
        assert_eq!(state.last_set(), None);
        state.set_brightness(f64::NAN);
        assert_eq!(state.last_set(), None);
        state.set_brightness(0.25);
        assert_eq!(state.last_set(), Some(0.25));
    }

    #[test]
    fn software_dimming_request_is_stored_and_reported_once_per_change() {
        let mut state = BrightnessState::new();
        assert!(!state.wants_software_dimming());
        assert!(state.set_wants_software_dimming(true));
        assert!(state.wants_software_dimming());
        // Asking again for the same value is not a change, so nothing new is
        // logged by the caller.
        assert!(!state.set_wants_software_dimming(true));
        assert!(state.set_wants_software_dimming(false));
        assert!(!state.wants_software_dimming());
    }

    #[test]
    fn unsupported_screen_selectors_are_ranked() {
        let mut state = BrightnessState::new();
        let first = state
            .note_unsupported("setOverscanCompensation:", true, 0x6001)
            .expect("first hit logs");
        assert!(first.contains("missing-API rank #1/1"), "{first}");
        assert!(first.contains("UIScreen setOverscanCompensation:"), "{first}");
        assert!(first.contains("main=1"), "{first}");
        assert!(state
            .note_unsupported("setOverscanCompensation:", false, 0x6002)
            .is_none());
        state
            .note_unsupported("brightnessDidChangeNotification", false, 0x6003)
            .expect("new selector logs");
        assert_eq!(state.missing_distinct(), 2);
    }
}

#[cfg(test)]
mod routing_tests {
    use super::*;

    #[test]
    fn selector_routing_is_one_table() {
        assert_eq!(action_for_selector("brightness"), Action::ReadBrightness);
        assert_eq!(action_for_selector("setBrightness:"), Action::WriteBrightness);
        assert_eq!(
            action_for_selector("wantsSoftwareDimming"),
            Action::ReadSoftwareDimming
        );
        assert_eq!(
            action_for_selector("setWantsSoftwareDimming:"),
            Action::WriteSoftwareDimming
        );
        // A getter is not a setter: `brightness:` alone is not a brightness
        // selector, and neither is a lookalike.
        for unmodelled in [
            "brightness:",
            "setbrightness:",
            "scale",
            "nativeBrightness",
            "brightnessDidChangeNotification",
        ] {
            assert_eq!(action_for_selector(unmodelled), Action::Unmodelled, "{unmodelled}");
        }
    }

    /// Cost of the pure state machine, measured rather than asserted.
    ///
    /// This number is only about this module: it times the in-memory clamp,
    /// store and read, with no guest memory, dispatch or logging involved. It
    /// says nothing about the cost of a real `objc_msgSend`.
    #[test]
    fn measured_cost_of_the_state_machine() {
        const OPS: u64 = 1_000_000;
        let mut state = BrightnessState::new();
        let started = std::time::Instant::now();
        for i in 0..OPS {
            let value = (i % 1000) as f64 / 1000.0;
            let _ = state.set_brightness(value);
            let _ = state.brightness();
        }
        let elapsed = started.elapsed();
        let per_pair = elapsed.as_nanos() as f64 / OPS as f64;
        eprintln!(
            "[measure] uiscreen brightness: {OPS} set+read pairs in {:?} = {per_pair:.1} ns/pair",
            elapsed
        );
        assert_eq!(state.writes(), OPS);
        assert_eq!(state.reads(), OPS);
        // A pair is a few clamps and branches; anything near a microsecond would
        // mean the model is doing far more work than it should.
        assert!(per_pair < 1000.0, "unexpectedly slow: {per_pair} ns/pair");
    }
}
