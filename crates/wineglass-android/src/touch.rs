//! Touch gesture arbitration for the launcher.
//!
//! A phone finger is one pointer that both taps and scrolls, and egui's own
//! `drag_to_scroll` cannot claim a drag once an interactive widget (a full-width
//! settings row, an app tile) is under the finger: that widget owns the press.
//! So the decision is made here, before any event reaches egui:
//!
//! * a press that stays still and lifts is a tap (or, held longer, a long press),
//! * a press that travels past the slop threshold becomes a scroll: the press is
//!   cancelled so no widget sees a click, and the movement is replayed as wheel
//!   deltas, which is what egui scroll areas actually react to.
//!
//! The logic is pure arithmetic on finger positions in logical points so it can
//! be exercised by the desktop harness without a device.

/// One raw finger sample, in logical points.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Sample {
    Down(f32, f32),
    Move(f32, f32),
    Up(f32, f32),
}

/// What the host should translate into egui input for a sample.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Effect {
    /// Begin a primary-button press at the sample position.
    Press,
    /// End the press at the sample position, allowing a click or long press.
    Release,
    /// Abandon the press without a click; the gesture became a scroll.
    Cancel,
    /// Scroll by this many points; positive moves the content up (finger down).
    Scroll { dy: f32 },
}

/// Default slop before a press is reinterpreted as a scroll, in logical points.
pub const SLOP: f32 = 8.0;

/// The largest wheel delta egui will take without smoothing it over several
/// frames. Anything at or above this is split so a drag tracks the finger
/// immediately instead of jumping once the leftover is flushed.
pub const SCROLL_CHUNK: f32 = 6.0;

/// Splits a scroll distance into deltas egui applies in the frame they arrive.
pub fn chunks(dy: f32) -> Vec<f32> {
    let mut left = dy;
    let mut out = Vec::new();
    while left.abs() >= SCROLL_CHUNK {
        let step = SCROLL_CHUNK * left.signum();
        out.push(step);
        left -= step;
    }
    if left != 0.0 {
        out.push(left);
    }
    out
}

#[derive(Debug)]
pub struct Gesture {
    start: (f32, f32),
    last: (f32, f32),
    pressed: bool,
    scrolling: bool,
    slop: f32,
}

impl Default for Gesture {
    fn default() -> Self {
        Self::new(SLOP)
    }
}

impl Gesture {
    pub fn new(slop: f32) -> Self {
        Self {
            start: (0.0, 0.0),
            last: (0.0, 0.0),
            pressed: false,
            scrolling: false,
            slop,
        }
    }

    /// True between a down and its up, whatever the gesture turned into.
    pub fn active(&self) -> bool {
        self.pressed
    }

    /// True once the gesture has been claimed for scrolling.
    pub fn scrolling(&self) -> bool {
        self.scrolling
    }

    /// Forget any in-flight gesture, e.g. after the surface is recreated.
    pub fn reset(&mut self) {
        self.pressed = false;
        self.scrolling = false;
    }

    pub fn feed(&mut self, sample: Sample) -> [Option<Effect>; 3] {
        let mut out = [None, None, None];
        let mut push = |effect: Effect| {
            if let Some(slot) = out.iter_mut().find(|slot| slot.is_none()) {
                *slot = Some(effect);
            }
        };
        match sample {
            Sample::Down(x, y) => {
                // A new finger always wins over a stale gesture.
                self.pressed = true;
                self.scrolling = false;
                self.start = (x, y);
                self.last = (x, y);
                push(Effect::Press);
            }
            Sample::Move(x, y) => {
                if !self.pressed {
                    return out;
                }
                if !self.scrolling {
                    let dx = x - self.start.0;
                    let dy = y - self.start.1;
                    if dx * dx + dy * dy >= self.slop * self.slop {
                        self.scrolling = true;
                        push(Effect::Cancel);
                    }
                }
                if self.scrolling {
                    // Finger up means the content follows it up.
                    push(Effect::Scroll {
                        dy: y - self.last.1,
                    });
                }
                self.last = (x, y);
            }
            Sample::Up(x, y) => {
                if !self.pressed {
                    return out;
                }
                self.pressed = false;
                if self.scrolling {
                    // Already cancelled at the slop crossing; no click follows.
                    self.scrolling = false;
                } else {
                    self.last = (x, y);
                    push(Effect::Release);
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn effects(gesture: &mut Gesture, samples: &[Sample]) -> Vec<Effect> {
        let mut all = Vec::new();
        for sample in samples {
            for effect in gesture.feed(*sample).into_iter().flatten() {
                all.push(effect);
            }
        }
        all
    }

    #[test]
    fn still_press_is_a_tap() {
        let mut gesture = Gesture::default();
        let out = effects(
            &mut gesture,
            &[Sample::Down(10.0, 10.0), Sample::Up(10.0, 10.0)],
        );
        assert_eq!(out, vec![Effect::Press, Effect::Release]);
    }

    #[test]
    fn small_jitter_still_taps() {
        let mut gesture = Gesture::default();
        let out = effects(
            &mut gesture,
            &[
                Sample::Down(10.0, 10.0),
                Sample::Move(12.0, 11.0),
                Sample::Up(12.0, 11.0),
            ],
        );
        assert_eq!(out, vec![Effect::Press, Effect::Release]);
    }

    #[test]
    fn upward_drag_scrolls_and_never_clicks() {
        let mut gesture = Gesture::default();
        let out = effects(
            &mut gesture,
            &[
                Sample::Down(8.0, 700.0),
                Sample::Move(8.0, 690.0),
                Sample::Move(8.0, 650.0),
                Sample::Move(8.0, 600.0),
                Sample::Up(8.0, 600.0),
            ],
        );
        assert_eq!(out[0], Effect::Press);
        assert_eq!(out[1], Effect::Cancel);
        assert!(
            !out.contains(&Effect::Release),
            "drag must not click: {out:?}"
        );
        let total: f32 = out
            .iter()
            .filter_map(|effect| match effect {
                Effect::Scroll { dy } => Some(*dy),
                _ => None,
            })
            .sum();
        assert!((total + 100.0).abs() < 0.01, "scroll total was {total}");
    }

    #[test]
    fn scrolling_persists_across_jitter() {
        let mut gesture = Gesture::default();
        effects(
            &mut gesture,
            &[Sample::Down(8.0, 400.0), Sample::Move(8.0, 380.0)],
        );
        assert!(gesture.scrolling());
        let out = effects(
            &mut gesture,
            &[Sample::Move(8.0, 379.0), Sample::Move(8.0, 378.0)],
        );
        assert_eq!(
            out.iter()
                .filter(|e| matches!(e, Effect::Scroll { .. }))
                .count(),
            2
        );
    }
}
