//! Opt-in, bounded timing aggregates for the guest producer and host submitter.
//! Neither stream counts display refreshes or compositor scanout.

use std::{
    ffi::OsStr,
    time::{Duration, Instant},
};

const SAMPLE_CAP: usize = 256;
const REPORT_EVERY: Duration = Duration::from_secs(1);

fn enabled() -> bool {
    std::env::var_os("WINEGLASS_FRAME_STUTTER_TRACE").as_deref() == Some(OsStr::new("1"))
}

#[derive(Default)]
struct Samples {
    durations: Vec<Duration>,
    count: u32,
    worst: Duration,
}

impl Samples {
    fn record(&mut self, value: Duration) {
        self.count += 1;
        self.worst = self.worst.max(value);
        if self.durations.len() < SAMPLE_CAP {
            self.durations.push(value);
        }
    }

    fn summarize(&mut self) -> String {
        if self.count == 0 {
            return "n=0".into();
        }
        self.durations.sort_unstable();
        let rank = (self.durations.len() * 95).div_ceil(100) - 1;
        let summary = format!(
            "n={} sampled={} p95_ms={:.2} worst_ms={:.2}",
            self.count,
            self.durations.len(),
            ms(self.durations[rank]),
            ms(self.worst),
        );
        self.durations.clear();
        self.count = 0;
        self.worst = Duration::ZERO;
        summary
    }
}

fn ms(value: Duration) -> f64 {
    value.as_secs_f64() * 1_000.0
}

pub struct GuestProfiler {
    start: Instant,
    last_publication: Option<Instant>,
    publications: u32,
    callbacks: u32,
    skipped_deadlines: u64,
    gap: Samples,
    callback_batch: Samples,
}

impl GuestProfiler {
    pub fn from_env(now: Instant) -> Option<Self> {
        enabled().then(|| Self::new(now))
    }

    fn new(now: Instant) -> Self {
        Self {
            start: now,
            last_publication: None,
            publications: 0,
            callbacks: 0,
            skipped_deadlines: 0,
            gap: Samples::default(),
            callback_batch: Samples::default(),
        }
    }

    /// The timestamp must be the same one actually placed in the mailbox.
    pub fn published(&mut self, at: Instant) {
        if let Some(last) = self.last_publication.replace(at) {
            self.gap.record(at.saturating_duration_since(last));
        }
        self.publications += 1;
    }

    /// One worker iteration may execute more than one display callback.
    pub fn callbacks(&mut self, wall_time: Duration, attempted: u32, skipped_deadlines: u64) {
        self.callbacks += attempted;
        self.skipped_deadlines = self.skipped_deadlines.saturating_add(skipped_deadlines);
        self.callback_batch.record(wall_time);
    }

    fn report(&mut self, now: Instant, final_sample: bool) -> Option<String> {
        let span = now.saturating_duration_since(self.start);
        if !final_sample && span < REPORT_EVERY {
            return None;
        }
        self.start = now;
        if self.publications == 0 && self.callbacks == 0 {
            return None;
        }
        let line = format!(
            "[wineglass:frame-stutter] guest publication interval_ms={:.0} frames={} callbacks={} skipped_display_deadlines={} gap=[{}] callback_batch=[{}]",
            ms(span), self.publications, self.callbacks, self.skipped_deadlines,
            self.gap.summarize(), self.callback_batch.summarize(),
        );
        self.publications = 0;
        self.callbacks = 0;
        self.skipped_deadlines = 0;
        Some(line)
    }

    pub fn report_if_due(&mut self, now: Instant, final_sample: bool) {
        if let Some(line) = self.report(now, final_sample) {
            eprintln!("{line}");
        }
    }
}

pub(super) struct HostProfiler {
    start: Instant,
    last_submission: Option<(u64, Instant)>,
    submissions: u32,
    skipped_sequences: u64,
    gap: Samples,
    publication_age: Samples,
    acquire: Samples,
    present_call: Samples,
}

impl HostProfiler {
    pub(super) fn from_env(now: Instant) -> Option<Self> {
        enabled().then(|| Self::new(now))
    }

    fn new(now: Instant) -> Self {
        Self {
            start: now,
            last_submission: None,
            submissions: 0,
            skipped_sequences: 0,
            gap: Samples::default(),
            publication_age: Samples::default(),
            acquire: Samples::default(),
            present_call: Samples::default(),
        }
    }

    /// CPU time blocked in surface acquire (FIFO back-pressure shows here).
    pub(super) fn acquired(&mut self, blocked: Duration) {
        self.acquire.record(blocked);
    }

    /// CPU time spent inside queue submit + present.
    pub(super) fn present_call(&mut self, took: Duration) {
        self.present_call.record(took);
    }

    /// Record after a successful host app surface submit/present call, not
    /// after redraw requests, duplicate frames, or display/compositor output.
    pub(super) fn submitted(&mut self, at: Instant, sequence: u64, produced_at: Instant) {
        if let Some((last_seq, last_at)) = self.last_submission {
            if sequence <= last_seq {
                return;
            }
            self.gap.record(at.saturating_duration_since(last_at));
            self.skipped_sequences = self
                .skipped_sequences
                .saturating_add(sequence - last_seq - 1);
        }
        self.last_submission = Some((sequence, at));
        self.submissions += 1;
        self.publication_age
            .record(at.saturating_duration_since(produced_at));
    }

    fn report(&mut self, now: Instant) -> Option<String> {
        let span = now.saturating_duration_since(self.start);
        if span < REPORT_EVERY {
            return None;
        }
        self.start = now;
        if self.submissions == 0 {
            self.acquire.summarize();
            self.present_call.summarize();
            return None;
        }
        let line = format!(
            "[wineglass:frame-stutter] host app submission interval_ms={:.0} new_guest_frames={} skipped_guest_sequences={} gap=[{}] publication_age=[{}] acquire=[{}] present_call=[{}]",
            ms(span), self.submissions, self.skipped_sequences,
            self.gap.summarize(), self.publication_age.summarize(),
            self.acquire.summarize(), self.present_call.summarize(),
        );
        self.submissions = 0;
        self.skipped_sequences = 0;
        Some(line)
    }

    pub(super) fn report_if_due(&mut self, now: Instant) {
        if let Some(line) = self.report(now) {
            eprintln!("{line}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guest_counts_real_publication_gaps_and_keeps_history_across_windows() {
        let t = Instant::now();
        let mut p = GuestProfiler::new(t);
        p.published(t + Duration::from_millis(10));
        p.published(t + Duration::from_millis(30));
        p.callbacks(Duration::from_millis(17), 2, 1);
        assert!(p.report(t + Duration::from_millis(500), false).is_none());
        let report = p.report(t + REPORT_EVERY, false).unwrap();
        assert!(report.contains("frames=2 callbacks=2 skipped_display_deadlines=1"));
        assert!(report.contains("gap=[n=1 sampled=1 p95_ms=20.00 worst_ms=20.00]"));
        assert!(report.contains("callback_batch=[n=1 sampled=1 p95_ms=17.00"));
        p.published(t + Duration::from_millis(1_100));
        assert!(p
            .report(t + Duration::from_millis(1_200), true)
            .unwrap()
            .contains("worst_ms=1070.00"));
    }

    #[test]
    fn host_counts_only_new_submissions_and_mailbox_sequence_gaps() {
        let base = Instant::now();
        let mut p = HostProfiler::new(base);
        let at = base + Duration::from_millis(12);
        p.submitted(at, 2, base);
        p.acquired(Duration::from_millis(9));
        p.present_call(Duration::from_millis(2));
        p.submitted(at + Duration::from_millis(50), 2, base);
        p.submitted(
            at + Duration::from_millis(30),
            5,
            at + Duration::from_millis(26),
        );
        let report = p.report(base + REPORT_EVERY).unwrap();
        assert!(report.contains("host app submission"));
        assert!(report.contains("new_guest_frames=2 skipped_guest_sequences=2"));
        assert!(report.contains("gap=[n=1 sampled=1 p95_ms=30.00 worst_ms=30.00]"));
        assert!(report.contains("publication_age=[n=2 sampled=2 p95_ms=12.00 worst_ms=12.00]"));
        assert!(report.contains("acquire=[n=1 sampled=1 p95_ms=9.00"));
        assert!(report.contains("present_call=[n=1 sampled=1 p95_ms=2.00"));
        assert!(p.report(base + REPORT_EVERY + REPORT_EVERY).is_none());
    }

    #[test]
    fn samples_are_bounded_and_still_track_worst_outside_sample_cap() {
        let mut stats = Samples::default();
        for _ in 0..SAMPLE_CAP {
            stats.record(Duration::from_millis(16));
        }
        stats.record(Duration::from_millis(100));
        assert_eq!(
            stats.summarize(),
            "n=257 sampled=256 p95_ms=16.00 worst_ms=100.00"
        );
        assert_eq!(stats.summarize(), "n=0");
    }
}
