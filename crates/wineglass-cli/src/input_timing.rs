//! Native input timing. This module never logs coordinates or input contents.
use std::time::{Duration, Instant};
use wineglass_graphics::{SurfacePointer, SurfacePointerPhase};

pub(super) fn guest_touch_time(
    received: Option<Instant>,
    queued: Instant,
    epoch: Instant,
    display_base: f64,
) -> f64 {
    display_base
        + received
            .unwrap_or(queued)
            .saturating_duration_since(epoch)
            .as_secs_f64()
}

const REPORT_INTERVAL: Duration = Duration::from_secs(1);
const MAX_REPORTS: u16 = 180;

#[derive(Default)]
struct Times {
    count: u64,
    total: Duration,
    max: Duration,
}

impl Times {
    fn add(&mut self, time: Duration) {
        self.count += 1;
        self.total += time;
        self.max = self.max.max(time);
    }

    fn mean_max_ms(&self) -> [f64; 2] {
        let scale = |t: Duration| t.as_secs_f64() * 1000.;
        [
            scale(self.total) / self.count.max(1) as f64,
            scale(self.max),
        ]
    }
}

#[derive(Default)]
struct Window {
    /// Down, Move, Up, Cancel.
    phases: [u64; 4],
    delivered: u64,
    without_native_time: u64,
    native_to_queue: Times,
    queue_to_guest: Times,
    guest_service: Times,
}

#[derive(Default)]
pub(super) struct StageTiming {
    start: Option<Instant>,
    reports: u16,
    window: Window,
}

impl StageTiming {
    pub(super) fn from_env() -> Option<Self> {
        std::env::var_os("WINEGLASS_INPUT_STAGE_TRACE")
            .is_some_and(|s| s == "1")
            .then(Self::default)
    }

    fn observe(
        &mut self,
        pointer: SurfacePointer,
        enqueued: Instant,
        started: Instant,
        ended: Instant,
        delivered: bool,
    ) {
        self.start
            .get_or_insert(pointer.received_at.unwrap_or(enqueued));
        let phase = match pointer.phase {
            SurfacePointerPhase::Down => 0,
            SurfacePointerPhase::Move => 1,
            SurfacePointerPhase::Up => 2,
            SurfacePointerPhase::Cancel => 3,
        };
        let w = &mut self.window;
        w.phases[phase] += 1;
        w.delivered += u64::from(delivered);
        if let Some(native) = pointer.received_at {
            w.native_to_queue
                .add(enqueued.saturating_duration_since(native));
        } else {
            w.without_native_time += 1;
        }
        w.queue_to_guest
            .add(started.saturating_duration_since(enqueued));
        w.guest_service
            .add(ended.saturating_duration_since(started));
    }

    fn take_if_due(&mut self, now: Instant) -> Option<(Duration, Window)> {
        let span = now.saturating_duration_since(self.start?);
        if span < REPORT_INTERVAL || self.reports >= MAX_REPORTS {
            return None;
        }
        self.reports += 1;
        self.start = None;
        Some((span, std::mem::take(&mut self.window)))
    }

    pub(super) fn record(
        &mut self,
        pointer: SurfacePointer,
        enqueued: Instant,
        started: Instant,
        ended: Instant,
        delivered: bool,
    ) {
        if self.reports >= MAX_REPORTS {
            return;
        }
        self.observe(pointer, enqueued, started, ended, delivered);
        let Some((span, w)) = self.take_if_due(ended) else {
            return;
        };
        eprintln!(
            "[wineglass:input-stage] interval_ms={:.0} down_move_up_cancel={:?} \
             delivered={} unstamped={} native_to_queue_mean_max_ms={:.2?} \
             queue_to_guest_mean_max_ms={:.2?} guest_service_mean_max_ms={:.2?}",
            span.as_secs_f64() * 1000.,
            w.phases,
            w.delivered,
            w.without_native_time,
            w.native_to_queue.mean_max_ms(),
            w.queue_to_guest.mean_max_ms(),
            w.guest_service.mean_max_ms(),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn held_touch_uses_original_edges_even_when_guest_delivery_is_blocked() {
        let epoch = Instant::now();
        let at = |ms| epoch + Duration::from_millis(ms);
        for delivered in [[250, 251], [105, 350]] {
            let (send, receive) = mpsc::channel();
            send.send((Some(at(100)), at(104))).unwrap();
            send.send((Some(at(180)), at(184))).unwrap();
            let [began, ended] = delivered.map(|ms| {
                let (native, queued) = receive.recv().unwrap();
                assert!(at(ms) >= queued);
                guest_touch_time(native, queued, epoch, 5.)
            });
            assert!((began - 5.1).abs() < 1e-10);
            assert!((ended - began - 0.08).abs() < 1e-10);
        }
        // Unstamped synthesized event falls back to enqueue, never guest dequeue.
        assert!((guest_touch_time(None, at(155), epoch, 5.) - 5.155).abs() < 1e-10);
    }

    #[test]
    fn input_stage_windows_separate_redraw_queue_and_guest_service() {
        let epoch = Instant::now();
        let at = |ms| epoch + Duration::from_millis(ms);
        let mut t = StageTiming::default();
        let pointer = |phase, received_at| SurfacePointer {
            phase,
            received_at,
            x: 0.,
            y: 0.,
        };
        t.observe(
            pointer(SurfacePointerPhase::Down, Some(at(0))),
            at(12),
            at(47),
            at(50),
            true,
        );
        t.observe(
            pointer(SurfacePointerPhase::Up, None),
            at(82),
            at(127),
            at(130),
            false,
        );
        assert!(t.take_if_due(at(999)).is_none());
        let (_, w) = t.take_if_due(at(1000)).unwrap();
        assert_eq!(w.phases, [1, 0, 1, 0]);
        assert_eq!((w.delivered, w.without_native_time), (1, 1));
        assert_eq!(w.native_to_queue.mean_max_ms(), [12., 12.]);
        assert_eq!(w.queue_to_guest.mean_max_ms(), [40., 45.]);
        assert_eq!(w.guest_service.mean_max_ms(), [3., 3.]);
        assert!(t.take_if_due(at(1500)).is_none());
    }
}
