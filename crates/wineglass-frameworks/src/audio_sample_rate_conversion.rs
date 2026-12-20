//! Sample rate conversion for guest PCM.
//!
//! The guest hands AudioToolbox/AudioQueue PCM at whatever sample rate its
//! `AudioStreamBasicDescription` declares (8 kHz to 192 kHz, validated in
//! `audio_unit`). This module converts an interleaved f32 buffer between two rates
//! with linear interpolation, which is the quality/simplicity point the rest of the
//! audio path already sits at, and reports what it actually does: exact output frame
//! counts for a rational ratio, no drift over long buffers, and a measured
//! signal-to-noise ratio rather than a claim of transparency.
//!
//! Whole-buffer only: this is a pure function of one buffer, not a real-time
//! streaming resampler. Nothing in the current output path calls it, because the
//! Android sink (`wineglass-host::audio_aaudio`) opens AAudio at the guest ring's own
//! rate and lets the platform mix, so no conversion is needed there yet. Treat this
//! module as the ready implementation for the case where a sink cannot open at the
//! guest rate.

// ---- standalone-core-begin ----

pub const MIN_RATE: u32 = 8_000;
pub const MAX_RATE: u32 = 192_000;
pub const MAX_CHANNELS: u16 = 8;

/// Output frames produced for `in_frames` input frames, rounded to the nearest frame.
///
/// The result is computed in `u64` so a long buffer cannot overflow, and it is exactly
/// `in_frames * out_rate / in_rate` rounded, which is what keeps a rational ratio from
/// drifting: 441000 frames at 44.1 kHz become exactly 480000 at 48 kHz.
pub fn frames_for(in_frames: usize, in_rate: u32, out_rate: u32) -> Option<usize> {
    let rate_ok = |rate: u32| (MIN_RATE..=MAX_RATE).contains(&rate);
    if !rate_ok(in_rate) || !rate_ok(out_rate) {
        return None;
    }
    if in_frames == 0 {
        return Some(0);
    }
    let product = (in_frames as u128) * (out_rate as u128);
    let rounded = (product + (in_rate as u128) / 2) / (in_rate as u128);
    usize::try_from(rounded).ok()
}

/// Convert an interleaved f32 buffer from `in_rate` to `out_rate`.
///
/// Each output frame at position `j` reads the input stream at
/// `j * in_rate / out_rate` frames and interpolates linearly between the two nearest
/// input frames, holding the final frame at the end of the buffer. Returns `None` for
/// an unsupported rate, zero or excessive channel count, or an input length that is not
/// a whole number of frames; it never guesses at a truncated frame.
pub fn convert(input: &[f32], channels: u16, in_rate: u32, out_rate: u32) -> Option<Vec<f32>> {
    if !(1..=MAX_CHANNELS).contains(&channels) {
        return None;
    }
    let channels = usize::from(channels);
    if input.len() % channels != 0 {
        return None;
    }
    let in_frames = input.len() / channels;
    let out_frames = frames_for(in_frames, in_rate, out_rate)?;
    if out_frames == 0 {
        return Some(Vec::new());
    }
    if in_rate == out_rate {
        return Some(input.to_vec());
    }
    let mut output = Vec::new();
    output.try_reserve_exact(out_frames * channels).ok()?;
    let step = f64::from(in_rate) / f64::from(out_rate);
    for out in 0..out_frames {
        let position = out as f64 * step;
        let index = position.floor();
        let lower = (index as usize).min(in_frames - 1);
        let upper = (lower + 1).min(in_frames - 1);
        let fraction = (position - index) as f32;
        for channel in 0..channels {
            let a = input[lower * channels + channel];
            let b = input[upper * channels + channel];
            output.push(a + (b - a) * fraction);
        }
    }
    Some(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(rate: u32, hz: f64, frames: usize, channels: u16) -> Vec<f32> {
        let mut samples = Vec::with_capacity(frames * usize::from(channels));
        for frame in 0..frames {
            let value = (std::f64::consts::TAU * hz * frame as f64 / f64::from(rate)).sin() as f32;
            for _ in 0..channels {
                samples.push(value);
            }
        }
        samples
    }

    fn snr_db(reference: &[f32], actual: &[f32], channels: usize, skip: usize) -> f64 {
        let frames = reference.len() / channels;
        let mut signal = 0.0f64;
        let mut noise = 0.0f64;
        for frame in skip..frames - skip {
            for channel in 0..channels {
                let index = frame * channels + channel;
                let r = f64::from(reference[index]);
                let d = f64::from(actual[index]) - r;
                signal += r * r;
                noise += d * d;
            }
        }
        assert!(noise > 0.0, "resampler is bit-identical to the reference");
        10.0 * (signal / noise).log10()
    }

    #[test]
    fn frame_counts_follow_the_exact_ratio() {
        assert_eq!(frames_for(441_000, 44_100, 48_000), Some(480_000));
        assert_eq!(frames_for(480_000, 48_000, 44_100), Some(441_000));
        assert_eq!(frames_for(1_024, 44_100, 48_000), Some(1_115));
        assert_eq!(frames_for(1_024, 48_000, 44_100), Some(941));
        assert_eq!(frames_for(0, 44_100, 48_000), Some(0));
        assert_eq!(frames_for(1, 44_100, 44_100), Some(1));
        assert_eq!(frames_for(100, 7_999, 48_000), None);
        assert_eq!(frames_for(100, 44_100, 192_001), None);
    }

    #[test]
    fn identical_rates_return_the_input_unchanged() {
        let input = sine(44_100, 440.0, 512, 2);
        let output = convert(&input, 2, 44_100, 44_100).unwrap();
        assert_eq!(output, input);
    }

    #[test]
    fn integer_downsample_takes_every_second_frame() {
        let input = [0.0, 10.0, 1.0, 11.0, 2.0, 12.0, 3.0, 13.0, 4.0, 14.0];
        let output = convert(&input, 2, 48_000, 24_000).unwrap();
        assert_eq!(output, vec![0.0, 10.0, 2.0, 12.0, 4.0, 14.0]);
    }

    #[test]
    fn integer_upsample_inserts_interpolated_frames() {
        let input = [0.0, 0.0, 2.0, 2.0, 4.0, 4.0];
        let output = convert(&input, 2, 24_000, 48_000).unwrap();
        assert_eq!(output.len(), 12);
        assert_eq!(output[0..2], [0.0, 0.0]);
        assert_eq!(output[2..4], [1.0, 1.0]);
        assert_eq!(output[4..6], [2.0, 2.0]);
        assert_eq!(output[10..12], [4.0, 4.0]);
    }

    #[test]
    fn channels_are_converted_independently() {
        // Left is a constant 0.25, right is a constant -0.5.
        let mut input = Vec::new();
        for _ in 0..64 {
            input.push(0.25);
            input.push(-0.5);
        }
        let output = convert(&input, 2, 44_100, 48_000).unwrap();
        assert_eq!(output.len() % 2, 0);
        for frame in output.chunks_exact(2) {
            assert!((frame[0] - 0.25).abs() < 1e-6, "{}", frame[0]);
            assert!((frame[1] + 0.5).abs() < 1e-6, "{}", frame[1]);
        }
    }

    #[test]
    fn a_dc_signal_survives_every_ratio() {
        for (in_rate, out_rate) in [
            (44_100u32, 48_000u32),
            (48_000, 44_100),
            (8_000, 192_000),
            (192_000, 8_000),
            (11_025, 44_100),
        ] {
            let input = vec![0.5f32; 4_800];
            let output = convert(&input, 1, in_rate, out_rate).unwrap();
            assert!(!output.is_empty());
            for sample in &output {
                assert!(
                    (sample - 0.5).abs() < 1e-6,
                    "{in_rate}->{out_rate}: {sample}"
                );
            }
        }
    }

    #[test]
    fn one_kilohertz_tone_keeps_a_measured_signal_to_noise_ratio() {
        // 48 kHz guest audio into a 44.1 kHz sink, one second of a 1 kHz tone.
        let input = sine(48_000, 1_000.0, 48_000, 1);
        let output = convert(&input, 1, 48_000, 44_100).unwrap();
        assert_eq!(output.len(), 44_100);
        let reference = sine(44_100, 1_000.0, 44_100, 1);
        let snr = snr_db(&reference, &output, 1, 64);
        assert!(snr > 40.0, "1 kHz 48k->44.1k SNR {snr:.1} dB");
    }

    #[test]
    fn conversion_does_not_drift_over_ten_seconds() {
        for (in_rate, out_rate) in [(44_100u32, 48_000u32), (48_000, 44_100)] {
            let frames = in_rate as usize * 10;
            let input = sine(in_rate, 220.0, frames, 1);
            let output = convert(&input, 1, in_rate, out_rate).unwrap();
            assert_eq!(output.len(), out_rate as usize * 10);
        }
    }

    #[test]
    fn invalid_inputs_are_rejected_rather_than_guessed() {
        let input = vec![0.0f32; 8];
        assert_eq!(convert(&input, 0, 44_100, 48_000), None);
        assert_eq!(convert(&input, 1, 0, 48_000), None);
        assert_eq!(convert(&input, 1, 44_100, 0), None);
        assert_eq!(convert(&input, 1, 44_100, 4_000), None);
        assert_eq!(convert(&input, 3, 44_100, 48_000), None); // 8 is not whole frames
        assert_eq!(convert(&[], 2, 44_100, 48_000), Some(Vec::new()));
    }

    #[test]
    fn output_is_the_requested_frame_count_for_unity_ratios() {
        let input = sine(22_050, 500.0, 1_000, 2);
        let output = convert(&input, 2, 22_050, 44_100).unwrap();
        assert_eq!(output.len(), 2_000 * 2);
        let down = convert(&input, 2, 22_050, 11_025).unwrap();
        assert_eq!(down.len(), 500 * 2);
    }
}

// ---- standalone-core-end ----
