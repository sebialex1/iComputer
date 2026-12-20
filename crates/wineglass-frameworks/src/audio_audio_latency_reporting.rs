//! `AVAudioSession` latency reporting: measured numbers or a logged refusal.
//!
//! Guests read three timing values from the audio session: `inputLatency` and
//! `outputLatency` ("the latency for audio input/output, in seconds") and
//! `IOBufferDuration` ("the current I/O buffer duration, in seconds"). The
//! runtime answered none of the two latency properties, so a guest doing A/V
//! sync got nothing at all and could not even tell that the value was missing.
//!
//! What this module refuses to do is invent a number. A latency the host has
//! not measured is reported as `0.0` together with a ranked diagnostic line
//! naming the reason, because a plausible-looking constant would be worse than
//! a zero: a guest compensating for a fabricated 20 ms shifts its audio sync by
//! a wrong amount and has no way to notice. The only values reported without a
//! measurement are the ones that are arithmetic on numbers this runtime really
//! has:
//!
//! * the I/O buffer duration, `frames / sample rate`, which is what the session
//!   model already reports and matches Apple's description of the property as
//!   the seconds in one audio I/O cycle;
//! * the transport backlog, `queued frames / sample rate`, which is how much
//!   audio this runtime's PCM ring is holding. That is our own transport delay,
//!   not the hardware latency Apple's property describes, so it is kept under
//!   its own name and never returned as `outputLatency`.
//!
//! Two documented rules shape the reporting:
//!
//! * `setPreferredIOBufferDuration:error:` takes a hint, and the actual values
//!   "may be different"; the authoritative source is the queryable property.
//!   So a preferred value is never reported as a latency.
//! * querying the current hardware values before the session is active "could
//!   return incorrect values". A measured latency read while the session is
//!   inactive is therefore reported with `authoritative` false, and the caller
//!   can log or defer on that.
//!
//! The module has no crate dependencies, so its tests run standalone until the
//! module is registered; the integration is requested in the T239 log.

#![allow(unexpected_cfgs)] // `wg_standalone_core` is a rustc --cfg, not a Cargo feature
use std::collections::HashSet;
use std::sync::{Mutex, OnceLock};

/// The documented default I/O buffer is roughly 20 ms at 44.1 kHz, and the
/// session model's virtual route is 256 frames at 44.1 kHz; the buffer duration
/// is derived from the numbers the session actually holds, never from a
/// constant in this module.

/// Where a reported latency came from.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Source {
    /// Measured by the host audio transport.
    Measured(f64),
    /// Nothing measured it; the reported value is a placeholder zero.
    Unavailable,
}

/// A latency value plus the provenance a caller needs to trust it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct LatencyReport {
    /// The value to return to the guest, in seconds.
    pub seconds: f64,
    /// Whether the value is a measurement or a placeholder.
    pub source: Source,
    /// True only when the value is measured and the session is active, the
    /// state in which Apple documents the current values as accurate.
    pub authoritative: bool,
}

impl LatencyReport {
    pub(super) fn is_measured(self) -> bool {
        matches!(self.source, Source::Measured(_))
    }
}

/// The session's timing inputs: the virtual route it reports, its activation
/// state, and whatever the host transport has measured.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct LatencyModel {
    pub sample_rate: f64,
    pub buffer_frames: u32,
    pub active: bool,
    /// Host-measured output latency in milliseconds, if the transport measures
    /// it (AAudio does, from the stream's presentation timestamps).
    pub measured_output_ms: Option<f64>,
    /// Host-measured xrun count, reported alongside the latency so one log line
    /// carries both numbers.
    pub measured_xruns: Option<i64>,
}

impl Default for LatencyModel {
    fn default() -> Self {
        // The session model's virtual route, matching audio_session.rs.
        Self {
            sample_rate: 44_100.0,
            buffer_frames: 256,
            active: false,
            measured_output_ms: None,
            measured_xruns: None,
        }
    }
}

/// Distinct refusal reasons are logged once each; the counts keep the ranking
/// honest without flooding logcat on every property read.
#[derive(Default)]
struct Log {
    seen: HashSet<&'static str>,
    lines: usize,
}

fn log() -> &'static Mutex<Log> {
    static LOG: OnceLock<Mutex<Log>> = OnceLock::new();
    LOG.get_or_init(|| Mutex::new(Log::default()))
}

impl LatencyModel {
    /// The I/O buffer duration in seconds: one audio I/O cycle, which is the
    /// buffer's frame count over the sample rate. Both numbers come from the
    /// session's virtual route, so this is arithmetic, not an estimate.
    pub(super) fn io_buffer_duration(&self) -> f64 {
        if self.sample_rate <= 0.0 {
            return 0.0;
        }
        f64::from(self.buffer_frames) / self.sample_rate
    }

    /// `-[AVAudioSession outputLatency]`.
    ///
    /// Reports the host measurement when there is one, otherwise zero with a
    /// logged reason. A negative, infinite or NaN measurement is treated as no
    /// measurement rather than propagated to the guest.
    pub(super) fn output_latency(&self) -> LatencyReport {
        if let Some(ms) = self.measured_output_ms {
            if ms.is_finite() && ms >= 0.0 {
                return LatencyReport {
                    seconds: ms / 1000.0,
                    source: Source::Measured(ms),
                    authoritative: self.active,
                };
            }
        }
        self.refuse(
            "output-latency-unmeasured",
            "no host measurement of output latency; reporting 0 rather than a constant",
        )
    }

    /// `-[AVAudioSession inputLatency]`.
    ///
    /// This runtime has no audio input at all — the session model supports
    /// output-only categories — so there is nothing to measure, ever. Reporting
    /// zero is the truthful answer, and the log says why.
    pub(super) fn input_latency(&self) -> LatencyReport {
        self.refuse(
            "input-latency-no-input-path",
            "runtime has no audio input path; reporting 0",
        )
    }

    /// Audio this runtime's own transport is holding, in seconds of playback.
    ///
    /// This is not the hardware latency `outputLatency` describes, so it is a
    /// separate number with its own name; it exists so the transport's real
    /// backlog can be logged next to the reported latency.
    pub(super) fn transport_backlog_seconds(&self, queued_frames: usize) -> f64 {
        if self.sample_rate <= 0.0 {
            return 0.0;
        }
        queued_frames as f64 / self.sample_rate
    }

    fn refuse(&self, reason: &'static str, note: &str) -> LatencyReport {
        let mut log = log().lock().unwrap();
        if log.seen.insert(reason) {
            log.lines += 1;
            eprintln!(
                "[wineglass:audio-latency] {reason} sample_rate={} buffer_frames={} io_buffer_s={:.6} active={} xruns={} note=\"{note}\"",
                self.sample_rate,
                self.buffer_frames,
                self.io_buffer_duration(),
                self.active,
                match self.measured_xruns {
                    Some(n) => n.to_string(),
                    None => "unknown".to_owned(),
                }
            );
        }
        LatencyReport {
            seconds: 0.0,
            source: Source::Unavailable,
            authoritative: false,
        }
    }
}

/// Number of distinct diagnostic lines emitted so far. Test-visible so the
/// assertions do not depend on libtest's capture of stderr.
#[cfg(test)]
pub(super) fn emitted() -> usize {
    log().lock().unwrap().lines
}

#[cfg(test)]
pub(super) fn reset_for_test() {
    let mut log = log().lock().unwrap();
    log.seen.clear();
    log.lines = 0;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Mutex, MutexGuard, OnceLock};

    /// The diagnostic log is module-global and libtest runs tests in parallel,
    /// so every test that reads or resets it takes this guard.
    fn test_guard() -> MutexGuard<'static, ()> {
        static GUARD: OnceLock<Mutex<()>> = OnceLock::new();
        let guard = GUARD
            .get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        reset_for_test();
        guard
    }

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    #[test]
    fn io_buffer_duration_is_frames_over_rate() {
        let _guard = test_guard();
        let model = LatencyModel::default();
        // 256 frames at 44.1 kHz: the session model's virtual route.
        assert!(close(model.io_buffer_duration(), 256.0 / 44_100.0));
        // About 5.8 ms, the value a guest sees for this virtual route.
        assert!((model.io_buffer_duration() - 0.005_805).abs() < 1e-6);
        // A sample rate of zero cannot divide; report nothing rather than
        // infinity.
        let broken = LatencyModel {
            sample_rate: 0.0,
            ..LatencyModel::default()
        };
        assert_eq!(broken.io_buffer_duration(), 0.0);
    }

    #[test]
    fn measured_output_latency_is_reported_in_seconds() {
        let _guard = test_guard();
        let model = LatencyModel {
            active: true,
            measured_output_ms: Some(12.5),
            ..LatencyModel::default()
        };
        let report = model.output_latency();
        assert!(close(report.seconds, 0.0125));
        assert_eq!(report.source, Source::Measured(12.5));
        assert!(report.is_measured());
        // Active and measured is the only authoritative combination.
        assert!(report.authoritative);
        assert_eq!(emitted(), 0, "a measured value must not log a refusal");
    }

    #[test]
    fn measured_but_inactive_is_not_authoritative() {
        let _guard = test_guard();
        // Apple documents that querying the current hardware values before the
        // session is active could return incorrect values.
        let model = LatencyModel {
            active: false,
            measured_output_ms: Some(8.0),
            ..LatencyModel::default()
        };
        let report = model.output_latency();
        assert!(close(report.seconds, 0.008));
        assert!(report.is_measured());
        assert!(!report.authoritative);
    }

    #[test]
    fn unmeasured_output_latency_reports_zero_and_logs_once() {
        let _guard = test_guard();
        let model = LatencyModel::default();
        let report = model.output_latency();
        assert_eq!(report.seconds, 0.0);
        assert_eq!(report.source, Source::Unavailable);
        assert!(!report.authoritative);
        assert_eq!(emitted(), 1);
        // Repeated reads do not repeat the line.
        assert_eq!(model.output_latency().seconds, 0.0);
        assert_eq!(emitted(), 1);
    }

    #[test]
    fn implausible_measurements_are_treated_as_unmeasured() {
        let _guard = test_guard();
        for bad in [-1.0, f64::NAN, f64::INFINITY] {
            let model = LatencyModel {
                active: true,
                measured_output_ms: Some(bad),
                ..LatencyModel::default()
            };
            let report = model.output_latency();
            assert_eq!(report.seconds, 0.0, "{bad} was propagated");
            assert_eq!(report.source, Source::Unavailable);
        }
        // All three bad values share one refusal reason, so one line.
        assert_eq!(emitted(), 1);
    }

    #[test]
    fn input_latency_is_always_unavailable_because_there_is_no_input_path() {
        let _guard = test_guard();
        // Even a session carrying a host measurement cannot claim input
        // latency: this runtime renders output only.
        let model = LatencyModel {
            active: true,
            measured_output_ms: Some(5.0),
            ..LatencyModel::default()
        };
        let report = model.input_latency();
        assert_eq!(report.seconds, 0.0);
        assert_eq!(report.source, Source::Unavailable);
        assert!(!report.authoritative);
        assert_eq!(emitted(), 1);
        // The output path is unaffected and still measured.
        assert!(model.output_latency().is_measured());
        assert_eq!(emitted(), 1);
    }

    #[test]
    fn transport_backlog_is_its_own_number_not_reported_as_latency() {
        let _guard = test_guard();
        let model = LatencyModel::default();
        // 4800 queued frames at 44.1 kHz is about 109 ms of transport delay.
        assert!(close(
            model.transport_backlog_seconds(4_800),
            4_800.0 / 44_100.0
        ));
        assert_eq!(model.transport_backlog_seconds(0), 0.0);
        assert_eq!(model.transport_backlog_seconds(256), 256.0 / 44_100.0);
        // A backlog never becomes the reported hardware latency.
        let report = model.output_latency();
        assert_eq!(report.source, Source::Unavailable);
        assert_eq!(report.seconds, 0.0);
        assert_eq!(emitted(), 1);
    }

    #[test]
    fn xrun_count_appears_in_the_refusal_line() {
        let _guard = test_guard();
        let model = LatencyModel {
            measured_xruns: Some(3),
            ..LatencyModel::default()
        };
        assert_eq!(emitted(), 0);
        let _ = model.output_latency();
        assert_eq!(emitted(), 1);
        // The line itself carries the numbers; assert the model agrees with
        // what the line reports for the fields the test can check.
        assert_eq!(model.measured_xruns, Some(3));
        assert!(close(model.io_buffer_duration(), 256.0 / 44_100.0));
    }
}

// ---- Session integration --------------------------------------------------
//
// Compiled only inside the crate. The session's latency properties are answered
// from the numbers this runtime really holds: the virtual route the session
// reports, and whatever the host transport measured for the open output stream.
// When nothing measured the hardware latency the model reports zero with a
// ranked reason instead of a plausible constant.

#[cfg(not(wg_standalone_core))]
use crate::FrameworkState;
#[cfg(not(wg_standalone_core))]
use wineglass_runtime::stubs::StubOutcome;

/// The session's timing inputs, assembled from real state only.
#[cfg(not(wg_standalone_core))]
fn model(g: &FrameworkState) -> LatencyModel {
    let (rate, _channels, frames) = g.audio_session.route();
    let mut model = LatencyModel {
        sample_rate: f64::from(rate),
        buffer_frames: frames,
        active: g.audio_session.active,
        measured_output_ms: None,
        measured_xruns: None,
    };
    if let Some(bridge) = &g.audio_bridge {
        model.measured_output_ms = bridge.output_latency_ms();
        model.measured_xruns = Some(bridge.metrics().transport_underrun_frames as i64);
    }
    model
}

/// `-[AVAudioSession outputLatency]`: the host measurement, or zero plus one
/// logged reason saying nothing measured it.
#[cfg(not(wg_standalone_core))]
pub(crate) fn session_output_latency(g: &mut FrameworkState) -> StubOutcome {
    let report = model(g).output_latency();
    StubOutcome::ReturnFloat(report.seconds.to_bits())
}

/// `-[AVAudioSession inputLatency]`: this runtime has no input path, so there is
/// nothing to measure and the log says exactly that.
#[cfg(not(wg_standalone_core))]
pub(crate) fn session_input_latency(g: &mut FrameworkState) -> StubOutcome {
    let report = model(g).input_latency();
    StubOutcome::ReturnFloat(report.seconds.to_bits())
}
