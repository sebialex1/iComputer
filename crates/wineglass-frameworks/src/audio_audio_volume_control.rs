//! Per-player audio volume control, and an honest gate for system volume.
//!
//! Documented behaviour implemented here:
//!
//! * `AVAudioPlayer.volume` "supports values ranging from `0.0` for silence to
//!   `1.0` for full volume", relative to other audio output — i.e. a linear
//!   amplitude multiplier on the player's samples, not a perceptual curve.
//! * `setVolume(_:fadeDuration:)` "changes the audio player's volume over a
//!   duration of time", so a fade is a linear interpolation from the current
//!   gain to the requested gain across that many frames rather than a jump.
//! * `AVAudioSession.outputVolume` is `{ get }` — "Only the user can directly
//!   set the system volume". A programmatic system-volume change is therefore
//!   not implemented here at all: it is gated, and it logs a ranked
//!   missing-API line, because silently pretending to change the system volume
//!   would be a fake control.
//!
//! The gain stage is allocation-free and operates in place on interleaved
//! Float32 PCM, so it can run inside an output callback without taking a lock or
//! touching guest state. Gain is advanced once per frame (not per sample) so
//! every channel of a frame sees the same gain and the stereo image cannot
//! shift during a fade.
//!
//! Scope note: this is the mixing arithmetic and its bookkeeping. It does not
//! by itself prove the Android AAudio sink is wired to it; that is the host
//! integration described in the task log.

#![allow(unexpected_cfgs)] // `wg_standalone_core` is a rustc --cfg, not a Cargo feature
pub const MIN_VOLUME: f32 = 0.0;
pub const MAX_VOLUME: f32 = 1.0;

/// Why a volume operation could not be performed the way the guest asked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VolumeFailure {
    /// Read-only system property: no error to raise, just a logged gap.
    ReadOnlySystemVolume,
    /// The player has no samples to fade across (fade duration with no rate).
    ZeroFadeRate,
}

/// One player's volume state.
#[derive(Clone, Copy, Debug)]
pub struct VolumeControl {
    /// Gain currently applied to samples.
    current: f32,
    /// Gain the player is heading towards.
    target: f32,
    /// Frames left in the active fade; 0 means `current == target`.
    ramp_frames: u32,
    /// Per-frame gain increment while `ramp_frames > 0`.
    ramp_step: f32,
    /// Applied on top of the user gain, for `setMuted:`-style control.
    muted: bool,
}

impl Default for VolumeControl {
    fn default() -> Self {
        Self::new()
    }
}

impl VolumeControl {
    /// A fresh player starts at full volume, matching the documented default
    /// volume of `1.0` for mixer inputs.
    pub fn new() -> Self {
        Self {
            current: MAX_VOLUME,
            target: MAX_VOLUME,
            ramp_frames: 0,
            ramp_step: 0.0,
            muted: false,
        }
    }

    /// The gain that will be applied to the next frame.
    pub fn gain(&self) -> f32 {
        if self.muted {
            0.0
        } else {
            self.current
        }
    }

    /// The requested gain, ignoring mute. `AVAudioPlayer.volume` reads back the
    /// value that was set even while a fade is still running.
    pub fn requested_gain(&self) -> f32 {
        self.target
    }

    pub fn is_fading(&self) -> bool {
        self.ramp_frames > 0
    }

    pub fn muted(&self) -> bool {
        self.muted
    }

    /// Clamp into the documented `0.0 ... 1.0` range. Out-of-range values are
    /// clamped rather than rejected: Apple documents the supported range but no
    /// error, and a game setting `2.0` expects full volume, not silence.
    fn clamp(volume: f32) -> f32 {
        if volume.is_nan() {
            MIN_VOLUME
        } else {
            volume.clamp(MIN_VOLUME, MAX_VOLUME)
        }
    }

    /// Immediate volume change, the `volume` property setter. Cancels any fade
    /// in progress, so the next frame is already at the new gain.
    pub fn set_volume(&mut self, volume: f32) {
        let volume = Self::clamp(volume);
        self.current = volume;
        self.target = volume;
        self.ramp_frames = 0;
        self.ramp_step = 0.0;
    }

    /// `setVolume(_:fadeDuration:)`. Interpolates linearly from the current gain
    /// to `volume` across `duration_seconds * sample_rate` frames.
    ///
    /// A non-positive duration, or a duration shorter than one frame, collapses
    /// to an immediate change: that is what "over zero time" means, and it keeps
    /// the fade inexact by less than one frame rather than by a whole buffer.
    pub fn set_volume_with_fade(
        &mut self,
        volume: f32,
        duration_seconds: f64,
        sample_rate: u32,
    ) -> Result<(), VolumeFailure> {
        let volume = Self::clamp(volume);
        self.target = volume;
        if duration_seconds <= 0.0 || sample_rate == 0 {
            self.current = volume;
            self.ramp_frames = 0;
            self.ramp_step = 0.0;
            return Ok(());
        }
        let frames = (duration_seconds * f64::from(sample_rate)).round();
        if !frames.is_finite() || frames < 1.0 {
            self.current = volume;
            self.ramp_frames = 0;
            self.ramp_step = 0.0;
            return Ok(());
        }
        let frames = frames.min(f64::from(u32::MAX)) as u32;
        self.ramp_frames = frames;
        self.ramp_step = (volume - self.current) / frames as f32;
        Ok(())
    }

    pub fn set_muted(&mut self, muted: bool) {
        self.muted = muted;
    }

    /// Apply the current gain in place to interleaved Float32 PCM.
    ///
    /// Returns the gain applied to the last frame. `channels` of 0 is treated as
    /// mono so a malformed call cannot divide by zero or spin.
    pub fn apply(&mut self, samples: &mut [f32], channels: u16) -> f32 {
        let channels = usize::from(channels.max(1));
        for frame in samples.chunks_mut(channels) {
            let gain = self.gain();
            for sample in frame.iter_mut() {
                *sample *= gain;
            }
            self.advance_frame();
        }
        self.gain()
    }

    /// Move the fade on by one frame. Kept separate from `apply` so the ramp
    /// advances once per frame regardless of channel count.
    fn advance_frame(&mut self) {
        if self.ramp_frames == 0 {
            return;
        }
        self.ramp_frames -= 1;
        if self.ramp_frames == 0 {
            // Land exactly on the requested gain: accumulating float steps can
            // otherwise leave a residue like 0.99999994 forever.
            self.current = self.target;
            self.ramp_step = 0.0;
        } else {
            self.current = (self.current + self.ramp_step).clamp(MIN_VOLUME, MAX_VOLUME);
        }
    }
}

/// Peak and RMS of a block, for measuring what the gain stage actually emitted.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Level {
    pub peak: f32,
    pub rms: f32,
}

impl Level {
    pub fn measure(samples: &[f32]) -> Self {
        if samples.is_empty() {
            return Self::default();
        }
        let mut peak = 0.0f32;
        let mut sum = 0.0f64;
        for sample in samples {
            let magnitude = sample.abs();
            if magnitude > peak {
                peak = magnitude;
            }
            sum += f64::from(*sample) * f64::from(*sample);
        }
        Self {
            peak,
            rms: (sum / samples.len() as f64).sqrt() as f32,
        }
    }
}

/// The system output volume as the emulator can honestly model it: a read-only
/// reflection of what the user set with the hardware keys.
#[derive(Clone, Copy, Debug)]
pub struct SystemVolume {
    /// Never written by guest code; only by the host when the user changes it.
    user_volume: f32,
}

impl Default for SystemVolume {
    fn default() -> Self {
        Self::new()
    }
}

impl SystemVolume {
    pub fn new() -> Self {
        Self {
            user_volume: MAX_VOLUME,
        }
    }

    /// `AVAudioSession.outputVolume` getter.
    pub fn output_volume(&self) -> f32 {
        self.user_volume
    }

    /// Host-side hook for a real user volume change (hardware keys). Not
    /// reachable from guest code, which is the point.
    pub fn user_changed(&mut self, volume: f32) {
        self.user_volume = VolumeControl::clamp(volume);
    }

    /// A guest trying to set the system volume programmatically. Always gated:
    /// the property is documented read-only because "only the user can directly
    /// set the system volume".
    pub fn guest_set_volume(&self) -> Result<(), VolumeFailure> {
        Err(VolumeFailure::ReadOnlySystemVolume)
    }
}

/// Ranked accounting for gated volume requests, so the log says which one
/// matters most instead of only that something failed.
#[derive(Debug, Default)]
pub struct MissingLog {
    counts: std::collections::BTreeMap<String, u64>,
}

impl MissingLog {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn note(&mut self, symbol: &str) -> Option<String> {
        let calls = {
            let entry = self.counts.entry(symbol.to_string()).or_insert(0);
            *entry = entry.saturating_add(1);
            *entry
        };
        if calls != 1 && calls % 64 != 0 {
            return None;
        }
        let total: u64 = self.counts.values().copied().sum();
        let mut ranked: Vec<(&String, &u64)> = self.counts.iter().collect();
        ranked.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
        let rank = ranked
            .iter()
            .position(|(name, _)| name.as_str() == symbol)
            .map_or(0, |i| i + 1);
        Some(format!(
            "[audio:missing] rank={rank}/{} {symbol} calls={calls} impact={calls} total_unsupported_calls={total} default=no-op reason=read-only-system-property",
            ranked.len()
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_gain_is_full_volume_and_leaves_samples_untouched() {
        let mut control = VolumeControl::new();
        assert_eq!(control.gain(), 1.0);
        let original = [0.25f32, -0.5, 0.75];
        let mut samples = original;
        control.apply(&mut samples, 1);
        assert_eq!(samples, original);
    }

    #[test]
    fn half_gain_halves_every_sample_and_zero_gain_is_digital_silence() {
        let mut control = VolumeControl::new();
        control.set_volume(0.5);
        let mut samples = [1.0f32, -0.5, 0.25];
        control.apply(&mut samples, 1);
        assert_eq!(samples, [0.5, -0.25, 0.125]);

        control.set_volume(0.0);
        let mut samples = [0.9f32, -0.9];
        control.apply(&mut samples, 1);
        assert_eq!(samples, [0.0, 0.0]);
    }

    #[test]
    fn requested_volume_is_clamped_into_the_documented_range() {
        let mut control = VolumeControl::new();
        control.set_volume(2.5);
        assert_eq!(control.requested_gain(), 1.0);
        control.set_volume(-3.0);
        assert_eq!(control.requested_gain(), 0.0);
        control.set_volume(0.25);
        assert_eq!(control.requested_gain(), 0.25);
        // NaN cannot be compared against the range, so it takes the safe end.
        control.set_volume(f32::NAN);
        assert_eq!(control.requested_gain(), 0.0);
    }

    #[test]
    fn setting_volume_is_immediate_and_cancels_an_active_fade() {
        let mut control = VolumeControl::new();
        control
            .set_volume_with_fade(0.0, 1.0, 1000)
            .expect("fade starts");
        assert!(control.is_fading());
        control.apply(&mut [0.0f32; 10], 1);
        control.set_volume(0.5);
        assert!(!control.is_fading());
        assert_eq!(control.gain(), 0.5);
    }

    #[test]
    fn fade_reaches_the_requested_gain_exactly_after_the_duration() {
        let mut control = VolumeControl::new();
        // 0.01 s at 10 kHz is exactly 100 frames.
        control
            .set_volume_with_fade(0.0, 0.01, 10_000)
            .expect("fade starts");
        let mut samples = vec![1.0f32; 100];
        control.apply(&mut samples, 1);
        assert!(!control.is_fading(), "fade finished after 100 frames");
        assert_eq!(control.gain(), 0.0, "lands exactly on the target");
        // The last frame still gets the pre-step gain (one step above target),
        // and the frame after the fade would be exactly silent.
        assert!(
            (samples[99] - 0.01).abs() < 1e-6,
            "last frame {}",
            samples[99]
        );
        // Monotonic descent, no overshoot below the target.
        assert!(samples.windows(2).all(|w| w[0] >= w[1]));
    }

    #[test]
    fn fade_steps_are_bounded_so_no_frame_jumps() {
        let mut control = VolumeControl::new();
        control.set_volume(0.0);
        control
            .set_volume_with_fade(1.0, 0.01, 10_000)
            .expect("fade starts");
        let mut samples = vec![1.0f32; 100];
        control.apply(&mut samples, 1);
        // Linear over 100 frames means each step is 0.01 of gain.
        let max_step = samples
            .windows(2)
            .map(|w| (w[1] - w[0]).abs())
            .fold(0.0f32, f32::max);
        assert!(max_step <= 0.0101, "largest gain step was {max_step}");
    }

    #[test]
    fn stereo_channels_share_one_gain_so_the_image_cannot_shift() {
        let mut control = VolumeControl::new();
        control
            .set_volume_with_fade(0.0, 0.0004, 5_000)
            .expect("fade starts"); // 2 frames
        let mut samples = [1.0f32, 0.25, 1.0, 0.25];
        control.apply(&mut samples, 2);
        // Both channels of a frame carry the same gain, so the right/left ratio
        // is preserved exactly at every frame.
        assert_eq!(samples[1], 0.25 * samples[0], "frame one image preserved");
        assert_eq!(samples[3], 0.25 * samples[2], "frame two image preserved");
        // One ramp step per frame, not per sample: frame two is quieter than
        // frame one.
        assert!(samples[2] < samples[0]);
    }

    #[test]
    fn mute_overrides_gain_without_losing_the_requested_volume() {
        let mut control = VolumeControl::new();
        control.set_volume(0.8);
        control.set_muted(true);
        assert_eq!(control.gain(), 0.0);
        assert_eq!(control.requested_gain(), 0.8);
        let mut samples = [1.0f32];
        control.apply(&mut samples, 1);
        assert_eq!(samples, [0.0]);
        control.set_muted(false);
        assert_eq!(control.gain(), 0.8, "unmute restores the set volume");
    }

    #[test]
    fn level_measurement_reports_peak_and_rms_of_the_gained_block() {
        let mut control = VolumeControl::new();
        control.set_volume(0.5);
        let mut samples = [0.5f32, -1.0, 0.5, -1.0];
        control.apply(&mut samples, 1);
        let level = Level::measure(&samples);
        assert!((level.peak - 0.5).abs() < 1e-6, "peak {}", level.peak);
        // RMS of [0.25, -0.5, 0.25, -0.5] is sqrt((0.0625+0.25)*2/4) = 0.3953.
        assert!((level.rms - 0.395_284_8).abs() < 1e-5, "rms {}", level.rms);
    }

    #[test]
    fn system_volume_reads_what_the_user_set_and_refuses_guest_writes() {
        let mut system = SystemVolume::new();
        assert_eq!(system.output_volume(), 1.0);
        system.user_changed(0.375);
        assert_eq!(system.output_volume(), 0.375);
        system.user_changed(9.0);
        assert_eq!(system.output_volume(), 1.0, "clamped like the rest");
        assert_eq!(
            system.guest_set_volume(),
            Err(VolumeFailure::ReadOnlySystemVolume)
        );
        let mut log = MissingLog::new();
        let line = log
            .note("AVAudioSession setOutputVolume:")
            .expect("first hit logs");
        assert!(line.contains("rank=1/1"), "{line}");
        assert!(line.contains("reason=read-only-system-property"));
        assert!(log.note("AVAudioSession setOutputVolume:").is_none());
    }

    #[test]
    fn zero_length_fade_is_an_immediate_change_and_never_stalls() {
        let mut control = VolumeControl::new();
        control
            .set_volume_with_fade(0.25, 0.0, 48_000)
            .expect("zero fade");
        assert!(!control.is_fading());
        assert_eq!(control.gain(), 0.25);
        control
            .set_volume_with_fade(0.75, 1e-9, 48_000)
            .expect("sub-frame fade");
        assert!(!control.is_fading());
        assert_eq!(control.gain(), 0.75);
    }
}

// ---- Bridge-facing integration -------------------------------------------
//
// Compiled only inside the crate; a standalone `rustc --test` build with
// `--cfg wg_standalone_core` sees just the core above. The output stage is the
// state the PCM sink owns, so the render path and the session property path
// read one copy: the per-player gain the sink multiplies into every frame, the
// read-only system volume `outputVolume` reports, and the ranked log for a
// guest write to that read-only property.

#[cfg(not(wg_standalone_core))]
use crate::FrameworkState;
#[cfg(not(wg_standalone_core))]
use wineglass_runtime::stubs::StubOutcome;

/// Output-stage state shared by the sink callback and the session query.
#[cfg(not(wg_standalone_core))]
#[derive(Debug, Default)]
pub(crate) struct OutputStage {
    gain: VolumeControl,
    system: SystemVolume,
    missing: MissingLog,
}

#[cfg(not(wg_standalone_core))]
impl OutputStage {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Apply the current gain in place to one callback's interleaved PCM. The
    /// output path calls this for every buffer it hands the sink.
    pub(crate) fn apply(&mut self, samples: &mut [f32], channels: u16) -> f32 {
        self.gain.apply(samples, channels)
    }

    /// `-[AVAudioSession outputVolume]`: what the user set on the device, never
    /// a value guest code wrote.
    pub(crate) fn output_volume(&self) -> f32 {
        self.system.output_volume()
    }

    /// A guest write to the read-only system volume. Always refused, counted in
    /// the ranked log, and the refusal reason is what is reported back.
    pub(crate) fn refuse_guest_volume(&mut self) -> Result<(), VolumeFailure> {
        let refused = self.system.guest_set_volume();
        if refused.is_err() {
            if let Some(line) = self.missing.note("AVAudioSession outputVolume") {
                eprintln!("{line}");
            }
        }
        refused
    }
}

/// `-[AVAudioSession outputVolume]`, answered from the live output stage.
#[cfg(not(wg_standalone_core))]
pub(crate) fn session_output_volume(g: &mut FrameworkState) -> StubOutcome {
    let volume = g
        .audio_bridge
        .as_ref()
        .map_or(MAX_VOLUME, |bridge| bridge.output_volume());
    StubOutcome::ReturnFloat(f64::from(volume).to_bits())
}

/// A guest writing the documented read-only system volume: refused and logged,
/// reported as a plain no-op so a fire-and-forget setter does not trap.
#[cfg(not(wg_standalone_core))]
pub(crate) fn session_set_output_volume(g: &mut FrameworkState) -> StubOutcome {
    if let Some(bridge) = &g.audio_bridge {
        let _ = bridge.refuse_guest_volume();
    }
    StubOutcome::Return(0)
}
