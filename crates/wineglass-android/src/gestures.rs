//! Host-side gesture concerns only.
//!
//! Pinch, swipe and long press are recognised by UIKit gesture recognizers
//! running inside the guest. The host's job is to deliver faithful per-finger
//! touches (id, phase, position, event time) and to keep the Android system
//! back-gesture from stealing edge touches. No recognizer is synthesised here.
//! Pure logic (no Android types) so it is unit-testable on the desktop.

/// Android caps system-gesture exclusion at 200dp of height per edge.
pub const MAX_EXCLUSION_DP: f32 = 200.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Began,
    Moved,
    Ended,
    Cancelled,
}

/// Raw action as reported by the platform for one motion event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Down,
    PointerDown,
    Move,
    PointerUp,
    Up,
    Cancel,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Finger {
    pub id: i32,
    pub x: f32,
    pub y: f32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Touch {
    pub id: i32,
    pub phase: Phase,
    pub x: f32,
    pub y: f32,
    /// Platform event time (monotonic, nanoseconds), not host receive time.
    pub time_ns: i64,
}

/// Turns whole motion events into one `Touch` per affected finger.
#[derive(Default, Debug)]
pub struct Tracker {
    last: Vec<Finger>,
}

impl Tracker {
    pub fn active(&self) -> usize {
        self.last.len()
    }

    /// `action_index` is the index into `fingers` for PointerDown/PointerUp.
    pub fn feed(
        &mut self,
        action: Action,
        action_index: usize,
        fingers: &[Finger],
        time_ns: i64,
    ) -> Vec<Touch> {
        let mk = |f: &Finger, phase| Touch { id: f.id, phase, x: f.x, y: f.y, time_ns };
        let mut out = Vec::new();
        match action {
            Action::Down | Action::PointerDown => {
                if let Some(f) = fingers.get(action_index) {
                    out.push(mk(f, Phase::Began));
                    self.last.retain(|l| l.id != f.id);
                    self.last.push(*f);
                }
            }
            Action::Move => {
                // Every finger that moved, not just the first.
                for f in fingers {
                    if self.last.iter().find(|l| l.id == f.id).map_or(false, |l| l.x != f.x || l.y != f.y) {
                        out.push(mk(f, Phase::Moved));
                    }
                }
                self.last = fingers.to_vec();
            }
            Action::PointerUp | Action::Up => {
                if let Some(f) = fingers.get(action_index) {
                    out.push(mk(f, Phase::Ended));
                    self.last.retain(|l| l.id != f.id);
                }
            }
            Action::Cancel => {
                // Cancel applies to all fingers in the gesture.
                for f in self.last.drain(..) {
                    out.push(mk(&f, Phase::Cancelled));
                }
            }
        }
        out
    }
}

/// Edge exclusion rects `(left, top, right, bottom)` in pixels so the system
/// back gesture does not consume guest swipes starting at a screen edge.
/// A band of `band_dp` height is centred vertically on each side, clamped to
/// the platform limit. Returns empty for degenerate sizes.
pub fn edge_exclusions(width: i32, height: i32, density: f32, edge_dp: f32, band_dp: f32) -> Vec<(i32, i32, i32, i32)> {
    if width <= 0 || height <= 0 || density <= 0.0 || edge_dp <= 0.0 || band_dp <= 0.0 {
        return Vec::new();
    }
    let band = (band_dp.min(MAX_EXCLUSION_DP) * density).round() as i32;
    let band = band.min(height);
    let edge = ((edge_dp * density).round() as i32).clamp(1, width / 2);
    let top = (height - band) / 2;
    vec![(0, top, edge, top + band), (width - edge, top, width, top + band)]
}

/// Long-press fidelity: duration between two platform event times, in seconds.
pub fn held_seconds(down_ns: i64, now_ns: i64) -> f64 {
    (now_ns - down_ns).max(0) as f64 / 1e9
}

#[cfg(test)]
mod tests {
    use super::*;
    fn f(id: i32, x: f32, y: f32) -> Finger { Finger { id, x, y } }

    #[test]
    fn two_finger_pinch_delivers_both_fingers() {
        let mut t = Tracker::default();
        let a = t.feed(Action::Down, 0, &[f(0, 100.0, 100.0)], 1);
        let b = t.feed(Action::PointerDown, 1, &[f(0, 100.0, 100.0), f(1, 200.0, 100.0)], 2);
        assert_eq!((a[0].phase, b[0].id, b[0].phase), (Phase::Began, 1, Phase::Began));
        let m = t.feed(Action::Move, 0, &[f(0, 90.0, 100.0), f(1, 210.0, 100.0)], 3);
        assert_eq!(m.len(), 2);
        assert!(m.iter().all(|x| x.phase == Phase::Moved && x.time_ns == 3));
        let u = t.feed(Action::PointerUp, 0, &[f(0, 90.0, 100.0), f(1, 210.0, 100.0)], 4);
        assert_eq!((u[0].id, u[0].phase), (0, Phase::Ended));
        assert_eq!(t.active(), 1);
    }

    #[test]
    fn only_moved_fingers_reported() {
        let mut t = Tracker::default();
        t.feed(Action::Down, 0, &[f(0, 1.0, 1.0)], 1);
        t.feed(Action::PointerDown, 1, &[f(0, 1.0, 1.0), f(1, 5.0, 5.0)], 2);
        let m = t.feed(Action::Move, 0, &[f(0, 1.0, 1.0), f(1, 6.0, 5.0)], 3);
        assert_eq!(m.len(), 1);
        assert_eq!(m[0].id, 1);
    }

    #[test]
    fn cancel_ends_every_finger() {
        let mut t = Tracker::default();
        t.feed(Action::Down, 0, &[f(0, 1.0, 1.0)], 1);
        t.feed(Action::PointerDown, 1, &[f(0, 1.0, 1.0), f(1, 5.0, 5.0)], 2);
        let c = t.feed(Action::Cancel, 0, &[], 3);
        assert_eq!(c.len(), 2);
        assert!(c.iter().all(|x| x.phase == Phase::Cancelled));
        assert_eq!(t.active(), 0);
    }

    #[test]
    fn exclusions_clamped_and_symmetric() {
        let r = edge_exclusions(1080, 2340, 3.0, 24.0, 500.0);
        assert_eq!(r.len(), 2);
        assert_eq!(r[0].3 - r[0].1, 600); // 200dp * 3
        assert_eq!(r[0].2, 72);
        assert_eq!(r[1].0, 1080 - 72);
        assert!(edge_exclusions(0, 100, 1.0, 10.0, 10.0).is_empty());
    }

    #[test]
    fn long_press_uses_event_times() {
        assert!((held_seconds(1_000_000_000, 1_500_000_000) - 0.5).abs() < 1e-9);
        assert_eq!(held_seconds(5, 1), 0.0);
    }
}
