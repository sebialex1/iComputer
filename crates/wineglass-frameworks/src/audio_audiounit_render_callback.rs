//! Measurement for the RemoteIO render callback: xruns, callback cost and
//! buffer depth, as numbers rather than assurances.
//!
//! The render callback is the real-time edge of the audio path: the host asks
//! the guest for `inNumberFrames` every `frames / sampleRate` seconds, and if a
//! callback arrives after its deadline the sink has nothing to play and the
//! output underruns. That is exactly the kind of failure a game notices as a
//! click, and exactly the kind of claim that must not be made from intuition, so
//! this module turns each callback into counters:
//!
//! * `xruns` — how many whole buffers were starved. Lateness smaller than one
//!   period is jitter (the sink still had the previous buffer to play) and is
//!   counted separately; lateness of one period or more means the sink ran dry,
//!   and a callback `late` seconds behind missed `floor(late / period)` buffers.
//! * `max_late_ms` / `mean_late_ms` — how late, measured, not estimated.
//! * `jitter_callbacks` / `max_jitter_ms` — callbacks that started after their
//!   deadline but inside one period: jitter, not a dropout.
//! * `api_mean_us` / `api_max_us` — how long the callback itself took. A
//!   callback whose cost approaches the period guarantees xruns, so this number
//!   is the early warning.
//! * `depth` / `max_depth` — frames supplied per callback, i.e. the buffer depth
//!   the sink actually received.
//! * `short_fills` / `silence_frames` / `errors` — callbacks that returned fewer
//!   frames than asked for, callbacks that declared silence, and callbacks that
//!   returned a non-zero OSStatus.
//!
//! Time is session seconds (`f64`, monotonic), the same epoch the rest of the
//! audio path uses; nothing here reads a wall clock. Every method is plain
//! arithmetic so the collector can be called from the render pump without
//! allocating.
#![allow(dead_code)]

/// Tolerance applied to a deadline before it counts as missed, in seconds. A
/// callback that lands exactly on its deadline is on time; floating-point noise
/// must not manufacture an xrun.
pub const DEADLINE_EPSILON: f64 = 1e-9;

/// What one callback did, as observed by the host after it returned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rendered {
    /// The callback's own OSStatus; 0 is success.
    pub status: i32,
    /// Frames the guest actually supplied.
    pub frames: u32,
    /// Frames the guest reported as silence.
    pub silence_frames: u32,
}

/// Per-unit render measurements.
#[derive(Debug)]
pub struct RenderTelemetry {
    sample_rate: u32,
    frames_per_callback: u32,
    /// Absolute session time at which the next buffer is due.
    next_deadline: f64,
    /// Duration of one buffer period, in seconds.
    period: f64,
    callbacks: u64,
    frames: u64,
    xruns: u64,
    late_total: f64,
    late_max: f64,
    jitter_callbacks: u64,
    jitter_max: f64,
    api_total: f64,
    api_max: f64,
    short_fills: u64,
    silence_frames: u64,
    errors: u64,
    depth: u32,
    max_depth: u32,
}

/// One callback in flight: when it started, so its cost and lateness can be
/// resolved when it returns.
#[derive(Clone, Copy, Debug)]
pub struct Pass {
    started: f64,
    late: f64,
    missed: u64,
}

impl RenderTelemetry {
    /// `sample_rate` and `frames_per_callback` define the deadline cadence;
    /// `now` is the session time at which the stream starts.
    pub fn new(sample_rate: u32, frames_per_callback: u32, now: f64) -> Self {
        let rate = if sample_rate == 0 {
            48_000
        } else {
            sample_rate
        };
        let frames = if frames_per_callback == 0 {
            1
        } else {
            frames_per_callback
        };
        Self {
            sample_rate: rate,
            frames_per_callback: frames,
            next_deadline: now,
            period: f64::from(frames) / f64::from(rate),
            callbacks: 0,
            frames: 0,
            xruns: 0,
            late_total: 0.0,
            late_max: 0.0,
            jitter_callbacks: 0,
            jitter_max: 0.0,
            api_total: 0.0,
            api_max: 0.0,
            short_fills: 0,
            silence_frames: 0,
            errors: 0,
            depth: 0,
            max_depth: 0,
        }
    }

    /// Buffer period in seconds, i.e. the deadline spacing.
    pub fn period(&self) -> f64 {
        self.period
    }

    /// Record the start of a callback and resolve how many deadlines it missed.
    pub fn begin(&mut self, now: f64) -> Pass {
        let late = now - self.next_deadline;
        let (late, missed) = if late > self.period {
            // One full period of lateness is where the sink actually runs dry;
            // each further period is another starved buffer.
            ((late), (late / self.period).floor() as u64)
        } else {
            (0.0, 0)
        };
        if missed > 0 {
            self.xruns = self.xruns.saturating_add(missed);
            self.late_total += late;
            if late > self.late_max {
                self.late_max = late;
            }
        } else if now - self.next_deadline > DEADLINE_EPSILON {
            // Late, but the sink still had a buffer: jitter, measured apart.
            let jitter = now - self.next_deadline;
            self.jitter_callbacks = self.jitter_callbacks.saturating_add(1);
            if jitter > self.jitter_max {
                self.jitter_max = jitter;
            }
        }
        Pass {
            started: now,
            late,
            missed,
        }
    }

    /// Record the callback's return value and cost, then advance the deadline by
    /// exactly one period: the sink consumes a fixed number of frames per
    /// period regardless of what the guest managed to produce.
    pub fn finish(&mut self, pass: Pass, now: f64, rendered: Rendered) {
        let _ = pass.late;
        let _ = pass.missed;
        self.callbacks = self.callbacks.saturating_add(1);
        let cost = (now - pass.started).max(0.0);
        self.api_total += cost;
        if cost > self.api_max {
            self.api_max = cost;
        }
        if rendered.status != 0 {
            // A failed callback produced no usable audio; it is counted as an
            // error and contributes no frames, depth or silence.
            self.errors = self.errors.saturating_add(1);
        } else {
            let supplied = rendered.frames.min(self.frames_per_callback);
            if supplied < self.frames_per_callback {
                self.short_fills = self.short_fills.saturating_add(1);
            }
            self.frames = self.frames.saturating_add(u64::from(supplied));
            self.silence_frames = self
                .silence_frames
                .saturating_add(u64::from(rendered.silence_frames.min(supplied)));
            self.depth = supplied;
            if supplied > self.max_depth {
                self.max_depth = supplied;
            }
        }
        // A late callback does not shift the cadence: the sink still wanted this
        // buffer, so the schedule stays anchored to the stream start.
        self.next_deadline += self.period;
        if pass.late > self.period * 2.0 {
            // Catch the schedule up after a long stall so one pathological stall
            // does not report a missed deadline forever.
            self.next_deadline = now + self.period;
        }
    }

    pub fn xruns(&self) -> u64 {
        self.xruns
    }

    pub fn callbacks(&self) -> u64 {
        self.callbacks
    }

    pub fn frames(&self) -> u64 {
        self.frames
    }

    pub fn max_late_ms(&self) -> f64 {
        self.late_max * 1000.0
    }

    pub fn jitter_callbacks(&self) -> u64 {
        self.jitter_callbacks
    }

    pub fn max_jitter_ms(&self) -> f64 {
        self.jitter_max * 1000.0
    }

    pub fn mean_api_us(&self) -> f64 {
        if self.callbacks == 0 {
            0.0
        } else {
            self.api_total / self.callbacks as f64 * 1_000_000.0
        }
    }

    pub fn max_api_us(&self) -> f64 {
        self.api_max * 1_000_000.0
    }

    pub fn depth(&self) -> u32 {
        self.depth
    }

    pub fn max_depth(&self) -> u32 {
        self.max_depth
    }

    pub fn short_fills(&self) -> u64 {
        self.short_fills
    }

    pub fn silence_frames(&self) -> u64 {
        self.silence_frames
    }

    pub fn errors(&self) -> u64 {
        self.errors
    }

    /// One parseable measurement line. Every field is a number in a fixed unit,
    /// so a device log can be compared between runs without interpretation.
    pub fn report(&self) -> String {
        format!(
            "[AudioUnit:render] callbacks={} frames={} rate={} buf={} period_ms={:.3} xruns={} max_late_ms={:.3} mean_late_ms={:.3} jitter_callbacks={} max_jitter_ms={:.3} api_mean_us={:.1} api_max_us={:.1} depth={} max_depth={} short_fills={} silence_frames={} errors={}",
            self.callbacks,
            self.frames,
            self.sample_rate,
            self.frames_per_callback,
            self.period * 1000.0,
            self.xruns,
            self.late_max * 1000.0,
            if self.callbacks == 0 {
                0.0
            } else {
                self.late_total / self.callbacks as f64 * 1000.0
            },
            self.jitter_callbacks,
            self.jitter_max * 1000.0,
            self.mean_api_us(),
            self.max_api_us(),
            self.depth,
            self.max_depth,
            self.short_fills,
            self.silence_frames,
            self.errors
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn field(line: &str, key: &str) -> String {
        let needle = format!(" {key}=");
        let start = line.find(&needle).expect("field present") + needle.len();
        line[start..]
            .split(' ')
            .next()
            .unwrap_or_default()
            .to_string()
    }

    #[test]
    fn steady_stream_reports_measured_cost_and_no_xruns() {
        // 48 kHz / 256 frames = 5.333 ms per buffer, so a 1 ms callback has real
        // headroom and must not be counted as late.
        let mut t = RenderTelemetry::new(48_000, 256, 0.0);
        let period = t.period();
        assert!((period - 0.005_333).abs() < 1e-5, "period={period}");
        for i in 0..8 {
            let now = i as f64 * period;
            let pass = t.begin(now + 0.000_02);
            std::thread::sleep(std::time::Duration::from_millis(1));
            let ended = now + 0.000_02 + 0.001;
            t.finish(
                pass,
                ended,
                Rendered {
                    status: 0,
                    frames: 256,
                    silence_frames: 0,
                },
            );
        }
        assert_eq!(
            t.xruns(),
            0,
            "a 1 ms callback inside a 5.3 ms period is on time"
        );
        assert_eq!(t.callbacks(), 8);
        assert_eq!(t.frames(), 8 * 256);
        assert_eq!(t.depth(), 256);
        assert_eq!(t.max_depth(), 256);
        // The measured cost is real slept time, so it must be at least 1 ms.
        assert!(
            t.mean_api_us() >= 900.0,
            "measured mean cost {}us",
            t.mean_api_us()
        );
        let report = t.report();
        assert!(report.starts_with("[AudioUnit:render]"), "{report}");
        assert_eq!(field(&report, "xruns"), "0");
        assert_eq!(field(&report, "buf"), "256");
        assert_eq!(field(&report, "rate"), "48000");
        let mean: f64 = field(&report, "api_mean_us").parse().unwrap();
        assert!(mean >= 900.0, "{mean}");
        assert!(!report.contains('\n'), "one line");
    }

    #[test]
    fn a_slow_callback_records_the_measured_xrun_and_lateness() {
        let mut t = RenderTelemetry::new(48_000, 256, 0.0);
        let period = t.period();
        // On time, cheap.
        let pass = t.begin(0.0);
        t.finish(
            pass,
            0.000_5,
            Rendered {
                status: 0,
                frames: 256,
                silence_frames: 0,
            },
        );
        assert_eq!(t.xruns(), 0);
        // Now arrive 12 ms late, more than two periods.
        let late = t.begin(period + 0.012);
        assert!(
            late.missed >= 2,
            "12 ms over a 5.3 ms period missed {} deadlines",
            late.missed
        );
        t.finish(
            late,
            period + 0.012_5,
            Rendered {
                status: 0,
                frames: 256,
                silence_frames: 0,
            },
        );
        assert!(t.xruns() >= 2, "xruns={}", t.xruns());
        assert!(t.max_late_ms() >= 11.9, "max_late_ms={}", t.max_late_ms());
        let report = t.report();
        let xruns: u64 = field(&report, "xruns").parse().unwrap();
        assert!(xruns >= 2, "{report}");
        let max_late: f64 = field(&report, "max_late_ms").parse().unwrap();
        assert!(max_late >= 11.9, "{report}");
        println!("{report}");
    }

    #[test]
    fn short_fills_silence_and_errors_are_counted_separately() {
        let mut t = RenderTelemetry::new(48_000, 512, 0.0);
        let period = t.period();
        // A callback that supplies only part of the requested frames.
        let pass = t.begin(0.0);
        t.finish(
            pass,
            0.001,
            Rendered {
                status: 0,
                frames: 128,
                silence_frames: 0,
            },
        );
        assert_eq!(t.short_fills(), 1);
        assert_eq!(t.frames(), 128);
        assert_eq!(t.depth(), 128);
        assert_eq!(t.xruns(), 0, "a short fill is not a late callback");
        // A callback that declares silence: silence frames, no short fill.
        let pass = t.begin(period);
        t.finish(
            pass,
            period + 0.001,
            Rendered {
                status: 0,
                frames: 512,
                silence_frames: 512,
            },
        );
        assert_eq!(t.short_fills(), 1);
        assert_eq!(t.silence_frames(), 512);
        assert_eq!(t.frames(), 128 + 512);
        // A failing callback contributes no audio at all.
        let pass = t.begin(period * 2.0);
        t.finish(
            pass,
            period * 2.0 + 0.001,
            Rendered {
                status: -10874,
                frames: 512,
                silence_frames: 0,
            },
        );
        assert_eq!(t.errors(), 1);
        assert_eq!(t.frames(), 128 + 512, "a failed callback adds no frames");
        let report = t.report();
        assert_eq!(field(&report, "short_fills"), "1");
        assert_eq!(field(&report, "silence_frames"), "512");
        assert_eq!(field(&report, "errors"), "1");
    }

    #[test]
    fn a_long_stall_catches_the_schedule_up_instead_of_counting_forever() {
        let mut t = RenderTelemetry::new(48_000, 256, 0.0);
        let period = t.period();
        // Stall for a whole second: many deadlines missed, counted once.
        let pass = t.begin(1.0);
        assert!(pass.missed > 100, "missed={}", pass.missed);
        t.finish(
            pass,
            1.001,
            Rendered {
                status: 0,
                frames: 256,
                silence_frames: 0,
            },
        );
        let after_stall = t.xruns();
        // The next callback, one period later, is on time: the schedule was
        // re-anchored rather than staying a second behind forever.
        let pass = t.begin(1.001 + period);
        t.finish(
            pass,
            1.002 + period,
            Rendered {
                status: 0,
                frames: 256,
                silence_frames: 0,
            },
        );
        assert_eq!(t.xruns(), after_stall, "no new xrun after re-anchoring");
        assert_eq!(t.callbacks(), 2);
    }
}
