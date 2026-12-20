//! AudioQueue buffer-refill health: measured numbers, or a logged "not observed".
//!
//! The queue itself already refills buffers correctly (`audio_queue.rs` returns
//! `Refill` when compressed buffer ownership comes back, and
//! `audio_queue_api.rs` runs the guest callback and re-enqueues). What was
//! missing is any way to tell whether that refill path keeps up: a queue that
//! runs dry between refills produces clicks, and nothing in the runtime counted
//! them.
//!
//! This module is the measurement side, deliberately separate from the queue
//! state machine so the numbers are collected without touching decode
//! correctness. Callers feed it the three events the existing code already has:
//!
//!   * a render attempt that found no samples (`Render::NeedInput`), which is
//!     exactly the moment a real device would underrun;
//!   * a buffer coming back from a guest refill callback (`Refill` completed);
//!   * a plain `AudioQueueEnqueueBuffer` from the guest.
//!
//! From those it derives the numbers the acceptance for this task asks for:
//! xrun count, starvation duration in milliseconds, refill latency, and buffer
//! depth in frames.
//!
//! Honesty rules: no clock is read here (the caller passes microseconds, so the
//! same code is testable and deterministic), no xrun is ever invented, and if
//! the audio path never ran the summary says `refill-path-not-observed` instead
//! of reporting a clean zero xrun count. Until the hooks below are wired at the
//! render/refill call sites, nothing is measured at all, and the summary is what
//! says so.
//!
//! References: Apple's `AudioQueueOutputCallback` and `AudioQueueBuffer`
//! documentation for the refill contract (a refilled buffer is re-enqueued by
//! the callback, and running out of enqueued buffers is an underrun).

#![allow(dead_code)] // Becomes live once the requested hooks are wired.

use std::collections::BTreeMap;

/// Same ceiling as the queue model's `MAX_QUEUES`, so tracing can never track a
/// queue the runtime would reject.
const MAX_QUEUES: usize = 8;

/// Aggregate refill health for one session. All times are microseconds of the
/// caller's clock; all depths are PCM frames.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct Totals {
    /// Buffers returned through a guest refill callback.
    pub refills: u64,
    /// Plain guest enqueues (not refills).
    pub enqueues: u64,
    /// Render attempts that found no samples, whether or not a starvation
    /// window was already open.
    pub dry_events: u64,
    /// Starvation windows: one xrun per window, which is what a device would
    /// report as a dropout.
    pub xruns: u64,
    /// Sum of all starvation window durations.
    pub starved_us: u64,
    /// Longest single starvation window.
    pub worst_starved_us: u64,
    /// Time from "refill callback scheduled" to "refilled buffer arrived" for
    /// the most recent refill.
    pub last_refill_latency_us: u64,
    /// Longest such latency seen.
    pub worst_refill_latency_us: u64,
    /// Frames still queued when the driest render attempt happened (0 means the
    /// queue was already empty when asked for samples). `None` until a render
    /// attempt has been observed, so "no data" is never printed as a clean zero.
    pub min_depth_frames: Option<u32>,
    /// Frames handed to the sink.
    pub rendered_frames: u64,
}

impl Totals {
    /// Mean starvation per xrun, in microseconds. Zero when there was none.
    pub(super) fn mean_starved_us(self) -> u64 {
        if self.xruns == 0 {
            0
        } else {
            self.starved_us / self.xruns
        }
    }

    /// Whether any audio path activity was observed at all.
    pub(super) fn observed(self) -> bool {
        self.refills > 0 || self.enqueues > 0 || self.dry_events > 0 || self.rendered_frames > 0
    }
}

#[derive(Debug, Default, Clone, Copy)]
struct Trace {
    depth_frames: u32,
    /// Start of the current starvation window, if the queue is dry.
    starved_since_us: Option<u64>,
    /// When the refill callback was scheduled, for latency.
    request_since_us: Option<u64>,
}

/// Per-session refill monitor. `Default` is the state `FrameworkState` needs.
#[derive(Debug, Default)]
pub(super) struct Monitor {
    queues: BTreeMap<u64, Trace>,
    totals: Totals,
    /// Queues refused because `MAX_QUEUES` tracing slots were already used.
    pub(super) dropped_queues: u64,
}

impl Monitor {
    pub(super) fn totals(&self) -> Totals {
        self.totals
    }

    pub(super) fn tracked_queues(&self) -> usize {
        self.queues.len()
    }

    /// Current queued depth in frames for one queue.
    pub(super) fn depth_frames(&self, queue: u64) -> u32 {
        self.queues
            .get(&queue)
            .map_or(0, |trace| trace.depth_frames)
    }

    /// True while the queue has been dry since the given moment.
    pub(super) fn starved(&self, queue: u64) -> bool {
        self.queues
            .get(&queue)
            .is_some_and(|trace| trace.starved_since_us.is_some())
    }

    /// Returns the trace slot, creating it if there is room. Over the bound the
    /// event is not tracked and the drop is counted, rather than silently
    /// reusing another queue's state. Split out from `&mut self` so the caller
    /// can keep the aggregate totals borrowed separately.
    fn slot<'a>(
        queues: &'a mut BTreeMap<u64, Trace>,
        dropped: &mut u64,
        queue: u64,
    ) -> Option<&'a mut Trace> {
        if !queues.contains_key(&queue) {
            if queues.len() >= MAX_QUEUES {
                *dropped += 1;
                return None;
            }
            queues.insert(queue, Trace::default());
        }
        queues.get_mut(&queue)
    }

    /// The guest's refill callback is about to run: start (or restart) the
    /// latency clock for this queue. Called where `audio_queue.rs` hands back a
    /// `Refill`.
    pub(super) fn note_refill_requested(&mut self, queue: u64, now_us: u64) {
        let Self {
            queues,
            dropped_queues,
            ..
        } = self;
        if let Some(trace) = Self::slot(queues, dropped_queues, queue) {
            trace.request_since_us = Some(now_us);
        }
    }

    /// A refilled buffer came back with `frames` of PCM. Closes any starvation
    /// window (that is one xrun) and records the refill latency.
    pub(super) fn note_refill(&mut self, queue: u64, frames: u32, now_us: u64) {
        let Self {
            queues,
            totals,
            dropped_queues,
        } = self;
        let Some(trace) = Self::slot(queues, dropped_queues, queue) else {
            return;
        };
        totals.refills += 1;
        if let Some(requested) = trace.request_since_us.take() {
            let latency = now_us.saturating_sub(requested);
            totals.last_refill_latency_us = latency;
            totals.worst_refill_latency_us = totals.worst_refill_latency_us.max(latency);
        }
        fill(totals, trace, frames, now_us);
    }

    /// A plain `AudioQueueEnqueueBuffer` from the guest: more data, no refill
    /// bookkeeping.
    pub(super) fn note_enqueue(&mut self, queue: u64, frames: u32, now_us: u64) {
        let Self {
            queues,
            totals,
            dropped_queues,
        } = self;
        let Some(trace) = Self::slot(queues, dropped_queues, queue) else {
            return;
        };
        totals.enqueues += 1;
        fill(totals, trace, frames, now_us);
    }

    /// A render attempt that produced `frames` of audio for the sink, or nothing
    /// when `frames == 0` (the `Render::NeedInput` case). A dry attempt opens a
    /// starvation window; repeated dry attempts inside the same window extend it
    /// but do not add xruns, because the sink is still in one dropout.
    pub(super) fn note_render(&mut self, queue: u64, frames: u32, now_us: u64) {
        let Self {
            queues,
            totals,
            dropped_queues,
        } = self;
        let Some(trace) = Self::slot(queues, dropped_queues, queue) else {
            return;
        };
        if frames == 0 {
            totals.dry_events += 1;
            note_depth(totals, trace.depth_frames);
            if trace.starved_since_us.is_none() {
                trace.starved_since_us = Some(now_us);
            }
            return;
        }
        totals.rendered_frames = totals.rendered_frames.saturating_add(u64::from(frames));
        let remaining = trace.depth_frames.saturating_sub(frames);
        note_depth(totals, remaining);
        trace.depth_frames = remaining;
    }

    /// One line for the session log. Reports `refill-path-not-observed` when no
    /// audio activity reached the monitor, so a clean-looking zero can never be
    /// mistaken for a measurement.
    pub(super) fn summary(&self) -> String {
        let totals = self.totals;
        if !totals.observed() {
            return format!(
                "refill-path-not-observed (queues={} dropped={})",
                self.queues.len(),
                self.dropped_queues
            );
        }
        format!(
            "refills={} enqueues={} xruns={} starved_ms={:.1} worst_ms={:.1} \
             mean_ms={:.1} refill_latency_ms={:.1} worst_refill_latency_ms={:.1} \
             min_depth_frames={} rendered_frames={}",
            totals.refills,
            totals.enqueues,
            totals.xruns,
            totals.starved_us as f64 / 1000.0,
            totals.worst_starved_us as f64 / 1000.0,
            totals.mean_starved_us() as f64 / 1000.0,
            totals.last_refill_latency_us as f64 / 1000.0,
            totals.worst_refill_latency_us as f64 / 1000.0,
            depth_label(totals.min_depth_frames),
            totals.rendered_frames
        )
    }

    /// The structured form of a dropout, for callers that log only on trouble.
    pub(super) fn xrun_report(&self) -> Option<String> {
        if self.totals.xruns == 0 {
            return None;
        }
        Some(format!(
            "xruns={} starved_ms={:.1} worst_ms={:.1} min_depth_frames={}",
            self.totals.xruns,
            self.totals.starved_us as f64 / 1000.0,
            self.totals.worst_starved_us as f64 / 1000.0,
            depth_label(self.totals.min_depth_frames)
        ))
    }
}

/// Depth for log lines: the number, or `none` when no render was observed.
fn depth_label(depth: Option<u32>) -> String {
    depth.map_or_else(|| "none".to_string(), |value| value.to_string())
}

/// Records the lowest queued depth seen at a render attempt.
fn note_depth(totals: &mut Totals, depth: u32) {
    totals.min_depth_frames = Some(totals.min_depth_frames.map_or(depth, |min| min.min(depth)));
}

/// Shared tail of both fill paths: the queue has data again, so any open
/// starvation window ends here (and counts as one xrun).
fn fill(totals: &mut Totals, trace: &mut Trace, frames: u32, now_us: u64) {
    trace.depth_frames = trace.depth_frames.saturating_add(frames);
    if let Some(since) = trace.starved_since_us.take() {
        let starved = now_us.saturating_sub(since);
        totals.xruns += 1;
        totals.starved_us = totals.starved_us.saturating_add(starved);
        totals.worst_starved_us = totals.worst_starved_us.max(starved);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_playback_reports_depth_and_no_xruns() {
        let mut monitor = Monitor::default();
        // Four 1024-frame buffers, each rendered out before the next refill, and
        // never asked for samples while empty. Times are microseconds.
        let mut now = 0u64;
        for _ in 0..4 {
            monitor.note_refill_requested(1, now);
            now += 250;
            monitor.note_refill(1, 1024, now);
            assert_eq!(monitor.depth_frames(1), 1024);
            now += 23_219; // 1024 frames at 44.1 kHz
            monitor.note_render(1, 1024, now);
        }
        let totals = monitor.totals();
        assert_eq!(totals.refills, 4);
        assert_eq!(totals.xruns, 0);
        assert_eq!(totals.dry_events, 0);
        assert_eq!(totals.last_refill_latency_us, 250, "request to arrival");
        assert_eq!(totals.rendered_frames, 4096);
        assert_eq!(
            totals.min_depth_frames,
            Some(0),
            "the last buffer drains fully before the next refill"
        );
        assert!(!monitor.starved(1));
        assert!(monitor.xrun_report().is_none());
        let summary = monitor.summary();
        assert!(
            summary.contains("refills=4") && summary.contains("xruns=0"),
            "summary was {summary}"
        );
    }

    #[test]
    fn a_late_refill_is_one_xrun_with_measured_starvation() {
        let mut monitor = Monitor::default();
        // The sink asks for samples at t=5_000 us with nothing queued, and the
        // refill only arrives 12.5 ms later.
        monitor.note_render(2, 0, 5_000);
        assert!(monitor.starved(2));
        monitor.note_render(2, 0, 8_000); // still the same dropout
        monitor.note_refill_requested(2, 10_000);
        monitor.note_refill(2, 512, 17_500);
        let totals = monitor.totals();
        assert_eq!(totals.xruns, 1, "one window is one dropout");
        assert_eq!(totals.dry_events, 2, "two dry attempts inside it");
        assert_eq!(totals.starved_us, 12_500);
        assert_eq!(totals.worst_starved_us, 12_500);
        assert_eq!(totals.last_refill_latency_us, 7_500);
        assert_eq!(monitor.depth_frames(2), 512);
        assert!(!monitor.starved(2), "the window is closed by the refill");
        assert_eq!(
            monitor.xrun_report().unwrap(),
            "xruns=1 starved_ms=12.5 worst_ms=12.5 min_depth_frames=0"
        );
    }

    #[test]
    fn repeated_render_never_goes_negative_and_depth_is_tracked() {
        let mut monitor = Monitor::default();
        monitor.note_enqueue(3, 300, 0);
        assert_eq!(monitor.depth_frames(3), 300);
        monitor.note_render(3, 100, 1_000);
        assert_eq!(monitor.depth_frames(3), 200);
        monitor.note_render(3, 100, 2_000);
        assert_eq!(monitor.depth_frames(3), 100);
        monitor.note_render(3, 100, 3_000);
        assert_eq!(monitor.depth_frames(3), 0, "saturating, never negative");
        assert_eq!(monitor.totals().min_depth_frames, Some(0));
        assert_eq!(monitor.totals().rendered_frames, 300);
        // A guest enqueue also ends a dry window (the data is there again).
        monitor.note_render(3, 0, 4_000);
        assert!(monitor.starved(3));
        monitor.note_enqueue(3, 64, 6_000);
        assert!(!monitor.starved(3));
        assert_eq!(monitor.totals().xruns, 1);
        assert_eq!(monitor.totals().starved_us, 2_000);
    }

    #[test]
    fn nothing_observed_is_reported_as_such() {
        let monitor = Monitor::default();
        assert_eq!(
            monitor.summary(),
            "refill-path-not-observed (queues=0 dropped=0)"
        );
        assert!(!monitor.totals().observed());
        assert!(monitor.xrun_report().is_none());
    }

    #[test]
    fn mean_starvation_divides_by_xruns_only() {
        let mut monitor = Monitor::default();
        // Two separate dropouts of 2 ms and 4 ms.
        monitor.note_render(4, 0, 0);
        monitor.note_refill(4, 16, 2_000);
        monitor.note_render(4, 16, 3_000);
        monitor.note_render(4, 0, 4_000);
        monitor.note_refill(4, 16, 8_000);
        let totals = monitor.totals();
        assert_eq!(totals.xruns, 2);
        assert_eq!(totals.mean_starved_us(), 3_000);
        assert_eq!(totals.worst_starved_us, 4_000);
    }

    #[test]
    fn queue_tracing_is_bounded_and_drops_are_counted() {
        let mut monitor = Monitor::default();
        for queue in 0..MAX_QUEUES as u64 {
            monitor.note_enqueue(queue, 8, 0);
        }
        assert_eq!(monitor.tracked_queues(), MAX_QUEUES);
        monitor.note_enqueue(999, 8, 0);
        assert_eq!(monitor.tracked_queues(), MAX_QUEUES);
        assert_eq!(monitor.dropped_queues, 1);
        assert_eq!(monitor.depth_frames(999), 0, "untracked queue is not faked");
    }
}
