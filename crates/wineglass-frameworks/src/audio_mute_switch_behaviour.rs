//! Ring/Silent switch and session output-mute behaviour for the output path.
//!
//! Documented behaviour implemented here:
//!
//! * Apple's audio-session category table marks exactly two output categories
//!   as "Silenced by the Ring/Silent switch": `AVAudioSessionCategoryAmbient`
//!   and `AVAudioSessionCategorySoloAmbient`. `Playback`, `PlayAndRecord` and
//!   `MultiRoute` are not silenced by it, `Record` is input-only, and
//!   `AudioProcessing` "disables playback (audio output) and disables recording
//!   (audio input)" outright. The default category is `SoloAmbient`, so a guest
//!   that never touches `AVAudioSession` is silenced by the switch.
//! * `AVAudioSession.isOutputMuted` / `setOutputMuted(_:)` is a session-level
//!   mute that is independent of the category and of the switch, and defaults to
//!   `false`.
//!
//! The two sources combine: output is silent if the session asked for mute, or
//! if the category obeys the switch and the switch is silent. A category with no
//! output path is silent for a different reason and is reported as such.
//!
//! Honest gate: the state of the physical switch is device state, not guest
//! state. iOS gives apps no API to read it (the system applies the silence
//! itself), so this module cannot invent it. Where the host has no source for
//! it, the state is `Unknown`, output is never silenced on that basis alone, and
//! a ranked line records that the switch path is unavailable. That is the
//! documented "gated with a logged reason" outcome rather than a fake control.
//!
//! Scope note: this is the decision and the in-place silence stage, matching the
//! shape of `audio_audio_volume_control`'s gain stage. It does not by itself
//! prove the Android output sink calls it; that wiring is the host integration
//! described in the task log.

#![allow(unexpected_cfgs)] // `wg_standalone_core` is a rustc --cfg, not a Cargo feature
/// What the current audio-session category allows the Ring/Silent switch to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputPolicy {
    /// Ambient and SoloAmbient: the switch silences this output.
    SilencedBySilentSwitch,
    /// Playback, PlayAndRecord and MultiRoute: the switch is ignored.
    IgnoresSilentSwitch,
    /// Record has no output, AudioProcessing disables output entirely.
    NoOutput,
}

/// Position of the Ring/Silent switch (or its platform analogue).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SilentSwitch {
    /// Switch in the ring position: audio is audible.
    Ringing,
    /// Switch in the silent position: categories that obey it are silenced.
    Silent,
    /// No source for the switch state on this host.
    Unknown,
}

/// Why output is silent, for logging and for tests.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SilenceReason {
    /// Output is audible as far as this module is concerned.
    None,
    /// The session called `setOutputMuted:YES`.
    SessionOutputMuted,
    /// The category obeys the switch and the switch is silent.
    RingSilentSwitch,
    /// The category has no output path at all.
    NoOutputPath,
    /// The category obeys the switch but its state is unknown here.
    SwitchStateUnknown,
}

/// The decision for one output callback.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OutputPlan {
    /// Whether samples must be replaced with silence.
    pub silenced: bool,
    /// Multiplier to apply to the samples: `0.0` when silenced, else `1.0`.
    /// Per-player volume is a separate stage and multiplies on top of this.
    pub gain: f32,
    /// The reason, for the log line and for tests.
    pub reason: SilenceReason,
}

impl Default for OutputPlan {
    fn default() -> Self {
        Self {
            silenced: false,
            gain: 1.0,
            reason: SilenceReason::None,
        }
    }
}

/// Map an `AVAudioSessionCategory*` symbol to its switch behaviour.
///
/// Returns `None` for an unrecognised symbol so the caller can log it rather
/// than silently applying a default that Apple's table does not support.
pub fn policy_for_category(category: &str) -> Option<OutputPolicy> {
    Some(match category {
        "AVAudioSessionCategoryAmbient" | "AVAudioSessionCategorySoloAmbient" => {
            OutputPolicy::SilencedBySilentSwitch
        }
        "AVAudioSessionCategoryPlayback"
        | "AVAudioSessionCategoryPlayAndRecord"
        | "AVAudioSessionCategoryMultiRoute" => OutputPolicy::IgnoresSilentSwitch,
        "AVAudioSessionCategoryRecord" | "AVAudioSessionCategoryAudioProcessing" => {
            OutputPolicy::NoOutput
        }
        _ => return None,
    })
}

/// The category `AVAudioSession` reports before the guest sets one.
pub const DEFAULT_CATEGORY: &str = "AVAudioSessionCategorySoloAmbient";

/// Mute state for one audio session.
#[derive(Clone, Copy, Debug)]
pub struct MuteState {
    policy: OutputPolicy,
    switch: SilentSwitch,
    output_muted: bool,
}

impl Default for MuteState {
    fn default() -> Self {
        Self {
            policy: OutputPolicy::SilencedBySilentSwitch,
            switch: SilentSwitch::Unknown,
            output_muted: false,
        }
    }
}

impl MuteState {
    /// Start from a session category symbol; `None` keeps the documented
    /// default category and reports the unrecognised one to the caller.
    pub fn with_category(category: &str) -> (Self, Option<&'static str>) {
        let mut state = Self::default();
        match policy_for_category(category) {
            Some(policy) => {
                state.policy = policy;
                (state, None)
            }
            None => (state, Some("unknown audio-session category")),
        }
    }

    /// Record the category the guest selected.
    pub fn set_category(&mut self, category: &str) -> bool {
        match policy_for_category(category) {
            Some(policy) => {
                self.policy = policy;
                true
            }
            None => false,
        }
    }

    /// Record the device switch position. `Unknown` is a real value here: it
    /// means no host source exists, not "assume ringing".
    pub fn set_switch(&mut self, switch: SilentSwitch) {
        self.switch = switch;
    }

    pub fn policy(&self) -> OutputPolicy {
        self.policy
    }

    /// `AVAudioSession.setOutputMuted:` — defaults to false.
    pub fn set_output_muted(&mut self, muted: bool) {
        self.output_muted = muted;
    }

    pub fn output_muted(&self) -> bool {
        self.output_muted
    }

    /// Decide whether this output callback is silent, and why.
    pub fn plan(&self) -> OutputPlan {
        let reason = if self.output_muted {
            // The session-level mute silences output for every category.
            SilenceReason::SessionOutputMuted
        } else {
            match self.policy {
                OutputPolicy::NoOutput => SilenceReason::NoOutputPath,
                OutputPolicy::IgnoresSilentSwitch => SilenceReason::None,
                OutputPolicy::SilencedBySilentSwitch => match self.switch {
                    SilentSwitch::Silent => SilenceReason::RingSilentSwitch,
                    SilentSwitch::Ringing => SilenceReason::None,
                    // Never silence on an unknown switch: silence is audible
                    // only as absence, so guessing would be a fake control.
                    SilentSwitch::Unknown => SilenceReason::SwitchStateUnknown,
                },
            }
        };
        let silenced = matches!(
            reason,
            SilenceReason::SessionOutputMuted
                | SilenceReason::RingSilentSwitch
                | SilenceReason::NoOutputPath
        );
        OutputPlan {
            silenced,
            gain: if silenced { 0.0 } else { 1.0 },
            reason,
        }
    }

    /// One log line when the switch path cannot be decided on this host.
    /// Returns `None` when the switch state is known or does not matter.
    pub fn gate_reason(&self) -> Option<&'static str> {
        match (self.policy, self.switch) {
            (OutputPolicy::SilencedBySilentSwitch, SilentSwitch::Unknown) if !self.output_muted => {
                Some(
                    "ring/silent switch state has no host source; \
                     audio left audible rather than guessed silent",
                )
            }
            _ => None,
        }
    }
}

/// Result of the in-place silence stage, with numbers for the log.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Silenced {
    /// Samples visited (frames times channels).
    pub samples: usize,
    /// Samples that were non-zero before the stage ran.
    pub nonzero_before: usize,
    /// Samples that are non-zero after it.
    pub nonzero_after: usize,
    /// Root-mean-square before, in sample units.
    pub rms_before: f32,
    /// Root-mean-square after.
    pub rms_after: f32,
}

/// Apply a plan in place to interleaved Float32 PCM.
///
/// Silence only ever zeroes samples: it never reallocates, never changes the
/// length, and never touches the frame count, so the output callback keeps its
/// buffer depth and adds no latency. Returns the measured before/after numbers
/// so the caller can log them instead of asserting silence.
pub fn apply_plan(samples: &mut [f32], plan: OutputPlan) -> Silenced {
    if plan.silenced {
        return apply_silence(samples);
    }
    let rms_before = rms(samples);
    let nonzero = samples.iter().filter(|s| **s != 0.0).count();
    Silenced {
        samples: samples.len(),
        nonzero_before: nonzero,
        nonzero_after: nonzero,
        rms_before,
        rms_after: rms_before,
    }
}

/// Silence a block in place, for a callback that already resolved its plan on
/// the session thread and must not take a lock here.
pub fn apply_silence(samples: &mut [f32]) -> Silenced {
    let nonzero_before = samples.iter().filter(|s| **s != 0.0).count();
    let rms_before = rms(samples);
    for sample in samples.iter_mut() {
        *sample = 0.0;
    }
    Silenced {
        samples: samples.len(),
        nonzero_before,
        nonzero_after: samples.iter().filter(|s| **s != 0.0).count(),
        rms_before,
        rms_after: rms(samples),
    }
}

/// Root-mean-square of a block, `0.0` for an empty block or a non-finite one.
pub fn rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum: f64 = samples
        .iter()
        .map(|s| {
            let v = *s as f64;
            v * v
        })
        .sum();
    let value = (sum / samples.len() as f64).sqrt();
    if value.is_finite() {
        value as f32
    } else {
        0.0
    }
}

/// Milliseconds of audio one callback buffer holds. `None` for nonsense rates.
pub fn buffer_latency_ms(frames: u32, sample_rate: u32) -> Option<f32> {
    if frames == 0 || sample_rate == 0 {
        return None;
    }
    Some(frames as f32 * 1000.0 / sample_rate as f32)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(category: &str, switch: SilentSwitch) -> MuteState {
        let (mut state, unknown) = MuteState::with_category(category);
        assert!(unknown.is_none(), "{category} should be recognised");
        state.set_switch(switch);
        state
    }

    #[test]
    fn apple_category_table_is_reproduced_exactly() {
        // Table B-1: only Ambient and SoloAmbient are silenced by the switch.
        for name in [
            "AVAudioSessionCategoryAmbient",
            "AVAudioSessionCategorySoloAmbient",
        ] {
            assert_eq!(
                policy_for_category(name),
                Some(OutputPolicy::SilencedBySilentSwitch),
                "{name}"
            );
        }
        // Playback, PlayAndRecord and MultiRoute continue with the switch silent.
        for name in [
            "AVAudioSessionCategoryPlayback",
            "AVAudioSessionCategoryPlayAndRecord",
            "AVAudioSessionCategoryMultiRoute",
        ] {
            assert_eq!(
                policy_for_category(name),
                Some(OutputPolicy::IgnoresSilentSwitch),
                "{name}"
            );
        }
        // Record is input only; AudioProcessing disables playback outright.
        for name in [
            "AVAudioSessionCategoryRecord",
            "AVAudioSessionCategoryAudioProcessing",
        ] {
            assert_eq!(
                policy_for_category(name),
                Some(OutputPolicy::NoOutput),
                "{name}"
            );
        }
        // An unknown symbol must not silently become a default.
        assert_eq!(policy_for_category("AVAudioSessionCategoryNope"), None);
        // The documented default category obeys the switch.
        assert_eq!(
            policy_for_category(DEFAULT_CATEGORY),
            Some(OutputPolicy::SilencedBySilentSwitch)
        );
    }

    #[test]
    fn silent_switch_silences_ambient_but_not_playback() {
        let ambient = state("AVAudioSessionCategoryAmbient", SilentSwitch::Silent).plan();
        assert!(ambient.silenced);
        assert_eq!(ambient.gain, 0.0);
        assert_eq!(ambient.reason, SilenceReason::RingSilentSwitch);

        let playback = state("AVAudioSessionCategoryPlayback", SilentSwitch::Silent).plan();
        assert!(!playback.silenced);
        assert_eq!(playback.gain, 1.0);
        assert_eq!(playback.reason, SilenceReason::None);
    }

    #[test]
    fn ringing_switch_leaves_every_output_category_audible() {
        for name in [
            "AVAudioSessionCategoryAmbient",
            "AVAudioSessionCategorySoloAmbient",
            "AVAudioSessionCategoryPlayback",
            "AVAudioSessionCategoryPlayAndRecord",
            "AVAudioSessionCategoryMultiRoute",
        ] {
            let plan = state(name, SilentSwitch::Ringing).plan();
            assert!(!plan.silenced, "{name}");
            assert_eq!(plan.gain, 1.0, "{name}");
            assert_eq!(plan.reason, SilenceReason::None, "{name}");
        }
    }

    #[test]
    fn unknown_switch_state_never_silences_and_is_gated() {
        let solo = state("AVAudioSessionCategorySoloAmbient", SilentSwitch::Unknown);
        let plan = solo.plan();
        // The safe direction: audible, with the reason recorded.
        assert!(!plan.silenced);
        assert_eq!(plan.gain, 1.0);
        assert_eq!(plan.reason, SilenceReason::SwitchStateUnknown);
        assert!(solo.gate_reason().is_some());

        // A category that ignores the switch does not need a gate at all.
        let playback = state("AVAudioSessionCategoryPlayback", SilentSwitch::Unknown);
        assert_eq!(playback.plan().reason, SilenceReason::None);
        assert!(playback.gate_reason().is_none());
    }

    #[test]
    fn session_output_mute_overrides_any_category() {
        for name in [
            "AVAudioSessionCategoryAmbient",
            "AVAudioSessionCategoryPlayback",
            "AVAudioSessionCategoryPlayAndRecord",
        ] {
            let mut state = state(name, SilentSwitch::Ringing);
            assert!(!state.output_muted(), "{name} defaults to unmuted");
            state.set_output_muted(true);
            let plan = state.plan();
            assert!(plan.silenced, "{name}");
            assert_eq!(plan.reason, SilenceReason::SessionOutputMuted, "{name}");
            // A muted session needs no switch gate.
            assert!(state.gate_reason().is_none(), "{name}");
        }
    }

    #[test]
    fn no_output_categories_are_silent_for_their_own_reason() {
        for name in [
            "AVAudioSessionCategoryRecord",
            "AVAudioSessionCategoryAudioProcessing",
        ] {
            let plan = state(name, SilentSwitch::Ringing).plan();
            assert!(plan.silenced, "{name}");
            assert_eq!(plan.gain, 0.0, "{name}");
            assert_eq!(plan.reason, SilenceReason::NoOutputPath, "{name}");
        }
    }

    #[test]
    fn silence_zeroes_every_sample_and_preserves_the_buffer() {
        // 512 frames of stereo at amplitude 0.5: 1024 samples, RMS 0.5 * 0.5?
        // No: a constant 0.5 block has RMS exactly 0.5.
        let mut samples = vec![0.5f32; 512 * 2];
        let plan = state("AVAudioSessionCategoryAmbient", SilentSwitch::Silent).plan();
        let measured = apply_plan(&mut samples, plan);
        assert_eq!(measured.samples, 1024);
        assert_eq!(measured.nonzero_before, 1024);
        assert_eq!(measured.nonzero_after, 0);
        assert!(
            (measured.rms_before - 0.5).abs() < 1e-6,
            "{}",
            measured.rms_before
        );
        assert_eq!(measured.rms_after, 0.0);
        // Length is untouched, so the callback buffer depth is unchanged.
        assert_eq!(samples.len(), 1024);
        assert!(samples.iter().all(|s| *s == 0.0));
    }

    #[test]
    fn unmuted_output_is_bit_identical_and_idempotent() {
        let mut samples = vec![0.25f32, -0.5, 0.125, 0.0];
        let before = samples.clone();
        let plan = state("AVAudioSessionCategoryPlayback", SilentSwitch::Silent).plan();
        let measured = apply_plan(&mut samples, plan);
        assert_eq!(samples, before);
        assert_eq!(measured.nonzero_before, measured.nonzero_after);
        assert_eq!(measured.rms_before, measured.rms_after);

        // Applying silence twice must not change the result or the numbers.
        let mute = state("AVAudioSessionCategoryAmbient", SilentSwitch::Silent).plan();
        let first = apply_plan(&mut samples, mute);
        let second = apply_plan(&mut samples, mute);
        assert_eq!(first.nonzero_after, 0);
        assert_eq!(second.nonzero_before, 0);
        assert_eq!(second.nonzero_after, 0);
        assert_eq!(second.rms_after, 0.0);
    }

    #[test]
    fn buffer_depth_maps_to_a_latency_in_milliseconds() {
        // The virtual output the session reports is 256 frames at 44.1 kHz.
        let ms = buffer_latency_ms(256, 44_100).unwrap();
        assert!((ms - 5.805).abs() < 0.001, "{ms}");
        // A smaller buffer is proportionally shorter; silence adds nothing.
        let small = buffer_latency_ms(128, 44_100).unwrap();
        assert!((small - 2.902).abs() < 0.001, "{small}");
        assert_eq!(buffer_latency_ms(0, 44_100), None);
        assert_eq!(buffer_latency_ms(256, 0), None);
    }

    #[test]
    fn direct_silence_matches_a_silent_plan() {
        let mut via_plan = vec![0.25f32, -0.75, 0.5, 0.125, 0.0, -0.5];
        let mut direct = via_plan.clone();
        let plan = state("AVAudioSessionCategoryPlayback", SilentSwitch::Ringing).plan();
        let muted = OutputPlan {
            silenced: true,
            gain: 0.0,
            reason: SilenceReason::SessionOutputMuted,
        };
        assert_eq!(plan.silenced, false);
        let a = apply_plan(&mut via_plan, muted);
        let b = apply_silence(&mut direct);
        assert_eq!(via_plan, direct);
        assert_eq!(a.nonzero_before, 5);
        assert_eq!(a.nonzero_after, 0);
        assert_eq!(b.nonzero_before, 5);
        assert_eq!(b.nonzero_after, 0);
        assert_eq!(a.rms_before, b.rms_before);
        // Hand check: RMS of [0.25, -0.75, 0.5, 0.125, 0, -0.5] is
        // sqrt((0.0625 + 0.5625 + 0.25 + 0.015625 + 0 + 0.25) / 6)
        // = sqrt(1.140625 / 6) = sqrt(0.19010416...) = 0.4360093...
        assert!((a.rms_before - 0.4360093).abs() < 1e-6, "{}", a.rms_before);
        assert_eq!(a.rms_after, 0.0);
    }

    #[test]
    fn unknown_category_keeps_the_documented_default() {
        let (mut parsed, problem) = MuteState::with_category("AVAudioSessionCategoryNotAThing");
        assert_eq!(problem, Some("unknown audio-session category"));
        // Falls back to SoloAmbient, which obeys the switch.
        assert_eq!(parsed.policy(), OutputPolicy::SilencedBySilentSwitch);
        assert!(!parsed.set_category("AVAudioSessionCategoryNope2"));
        // A rejected category must not change the live policy.
        assert_eq!(parsed.policy(), OutputPolicy::SilencedBySilentSwitch);
    }
}

// ---- Bridge-facing integration -------------------------------------------
//
// Compiled only inside the crate. The mute state lives on the output stage the
// PCM sink owns, so the silence decision made for a session property write is
// the one the next output callback applies. `MuteState` is already `Copy` and
// lock-free, which is what lets the callback resolve silence without taking the
// session lock.

#[cfg(not(wg_standalone_core))]
use crate::FrameworkState;
#[cfg(not(wg_standalone_core))]
use wineglass_runtime::stubs::StubOutcome;

/// `-[AVAudioSession isOutputMuted]`, from the live output stage.
#[cfg(not(wg_standalone_core))]
pub(crate) fn session_is_output_muted(g: &mut FrameworkState) -> StubOutcome {
    let muted = g
        .audio_bridge
        .as_ref()
        .is_some_and(|bridge| bridge.output_muted());
    StubOutcome::Return(u64::from(muted))
}

/// `-[AVAudioSession setOutputMuted:]`: applies from the next output callback.
#[cfg(not(wg_standalone_core))]
pub(crate) fn session_set_output_muted(g: &mut FrameworkState, muted: bool) -> StubOutcome {
    if let Some(bridge) = &g.audio_bridge {
        bridge.set_output_muted(muted);
    }
    StubOutcome::Return(0)
}

/// Sync the bridge's switch policy with the category the guest selected, so a
/// category change takes effect on the next buffer rather than at the next
/// stream start. Returns false for a symbol Apple's table does not define.
#[cfg(not(wg_standalone_core))]
pub(crate) fn session_set_category(g: &mut FrameworkState, category: &str) -> bool {
    match &g.audio_bridge {
        Some(bridge) => bridge.set_output_category(category),
        None => policy_for_category(category).is_some(),
    }
}

/// One diagnostic line the first time a category obeys the switch and the host
/// has no source for the switch position. The guest path calls this after a
/// category change so the gap is visible in logcat, not silent.
#[cfg(not(wg_standalone_core))]
pub(crate) fn session_gate_line(g: &mut FrameworkState) -> Option<String> {
    let bridge = g.audio_bridge.as_ref()?;
    bridge.output_switch_gate()
}
