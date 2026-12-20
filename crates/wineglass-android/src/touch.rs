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

    /// ACTION_CANCEL: drop the gesture; returns Cancel if a press is live and
    /// the host has not already cancelled it by starting a scroll.
    pub fn cancel(&mut self) -> Option<Effect> {
        let live = self.pressed && !self.scrolling;
        self.reset();
        live.then_some(Effect::Cancel)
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

// ---------------------------------------------------------------------------
// Surface pixels -> guest points
// ---------------------------------------------------------------------------

/// Clockwise rotation, in degrees, at which the guest image is drawn on the
/// surface (0 = upright in the surface's own coordinates).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rotation {
    R0,
    R90,
    R180,
    R270,
}

/// Window insets in surface pixels (display cutout / system bars).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Insets {
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
}

/// Maps Android surface pixels to guest UIKit points (top-left origin).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TouchMapper {
    /// Content rectangle on the surface in pixels: x, y, width, height.
    content: (f32, f32, f32, f32),
    /// Guest size in points in the guest's own (unrotated) orientation.
    guest: (f32, f32),
    rotation: Rotation,
}

impl TouchMapper {
    /// Fixed scale (`display_profile` pixels per point). The guest is centred
    /// in the area left after `insets`; bars around it are letterbox.
    pub fn with_scale(
        surface: (f32, f32),
        insets: Insets,
        guest: (f32, f32),
        scale: f32,
        rotation: Rotation,
    ) -> Option<Self> {
        if !(scale.is_finite() && scale > 0.0 && guest.0 > 0.0 && guest.1 > 0.0) {
            return None;
        }
        let (gw, gh) = match rotation {
            Rotation::R0 | Rotation::R180 => guest,
            Rotation::R90 | Rotation::R270 => (guest.1, guest.0),
        };
        let (cw, ch) = (gw * scale, gh * scale);
        let ax = insets.left;
        let ay = insets.top;
        let aw = surface.0 - insets.left - insets.right;
        let ah = surface.1 - insets.top - insets.bottom;
        if !(aw > 0.0 && ah > 0.0) {
            return None;
        }
        Some(Self {
            content: (ax + (aw - cw) / 2.0, ay + (ah - ch) / 2.0, cw, ch),
            guest,
            rotation,
        })
    }

    /// Largest uniform scale that fits the (rotated) guest in the safe area.
    pub fn fit(
        surface: (f32, f32),
        insets: Insets,
        guest: (f32, f32),
        rotation: Rotation,
    ) -> Option<Self> {
        let (gw, gh) = match rotation {
            Rotation::R0 | Rotation::R180 => guest,
            Rotation::R90 | Rotation::R270 => (guest.1, guest.0),
        };
        if !(gw > 0.0 && gh > 0.0) {
            return None;
        }
        let aw = surface.0 - insets.left - insets.right;
        let ah = surface.1 - insets.top - insets.bottom;
        Self::with_scale(surface, insets, guest, (aw / gw).min(ah / gh), rotation)
    }

    /// Guest point for a surface pixel, or None on a letterbox bar / cutout.
    pub fn map(&self, px: f32, py: f32) -> Option<(f32, f32)> {
        if !(px.is_finite() && py.is_finite()) {
            return None;
        }
        let (cx, cy, cw, ch) = self.content;
        let (u, v) = ((px - cx) / cw, (py - cy) / ch);
        if !(0.0..1.0).contains(&u) || !(0.0..1.0).contains(&v) {
            return None;
        }
        let (nx, ny) = match self.rotation {
            Rotation::R0 => (u, v),
            Rotation::R90 => (v, 1.0 - u),
            Rotation::R180 => (1.0 - u, 1.0 - v),
            Rotation::R270 => (1.0 - v, u),
        };
        Some((nx * self.guest.0, ny * self.guest.1))
    }
}

// ---------------------------------------------------------------------------
// Multi-touch reduction to the single guest pointer
// ---------------------------------------------------------------------------

/// MotionEvent actions, already split by the JNI layer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Down,
    PointerDown,
    Move,
    PointerUp,
    Up,
    Cancel,
}

/// One pointer in a MotionEvent, in surface pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Pointer {
    pub id: i32,
    pub x: f32,
    pub y: f32,
}

/// Guest-facing single-pointer event.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum GuestEvent {
    Began(f32, f32),
    Moved(f32, f32),
    Ended(f32, f32),
    Cancelled,
}

/// Follows the first finger down until it lifts; other fingers are ignored,
/// and a second finger never becomes primary mid-gesture.
#[derive(Debug, Default)]
pub struct PointerTracker {
    primary: Option<i32>,
}

impl PointerTracker {
    pub fn primary(&self) -> Option<i32> {
        self.primary
    }

    /// `pointers` is every pointer in the event; `acting` is the id of the
    /// pointer that changed for Down/PointerDown/PointerUp (ignored otherwise).
    pub fn feed(
        &mut self,
        action: Action,
        acting: i32,
        pointers: &[Pointer],
        map: &TouchMapper,
    ) -> Option<GuestEvent> {
        let find = |id: i32| pointers.iter().find(|p| p.id == id).copied();
        match action {
            Action::Cancel => self.primary.take().map(|_| GuestEvent::Cancelled),
            Action::Down | Action::PointerDown => {
                if self.primary.is_some() {
                    return None;
                }
                let p = find(acting)?;
                let (x, y) = map.map(p.x, p.y)?;
                self.primary = Some(p.id);
                Some(GuestEvent::Began(x, y))
            }
            Action::Move => {
                let p = find(self.primary?)?;
                // Dragged onto a letterbox bar: keep the last position.
                let (x, y) = map.map(p.x, p.y)?;
                Some(GuestEvent::Moved(x, y))
            }
            Action::PointerUp | Action::Up => {
                if self.primary != Some(acting) {
                    return None;
                }
                self.primary = None;
                // Lift position may be outside the content; clamp into it.
                let p = find(acting)?;
                let (cx, cy, cw, ch) = map.content;
                let e = 1e-3;
                let q = map.map(p.x.clamp(cx, cx + cw - e), p.y.clamp(cy, cy + ch - e))?;
                Some(GuestEvent::Ended(q.0, q.1))
            }
        }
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

    fn portrait() -> TouchMapper {
        // 1080x2340 surface, 100px top cutout, 390x844 guest at 2.5 px/pt.
        TouchMapper::with_scale(
            (1080.0, 2340.0),
            Insets {
                top: 100.0,
                ..Default::default()
            },
            (390.0, 844.0),
            2.5,
            Rotation::R0,
        )
        .unwrap()
    }

    #[test]
    fn portrait_cutout_offset_and_scale() {
        let m = portrait();
        // content 975x2110 centred in 1080x2240 area: x0=52.5, y0=100+65=165
        assert_eq!(m.map(52.5, 165.0), Some((0.0, 0.0)));
        let p = m.map(52.5 + 250.0, 165.0 + 500.0).unwrap();
        assert!(
            (p.0 - 100.0).abs() < 1e-3 && (p.1 - 200.0).abs() < 1e-3,
            "{p:?}"
        );
        assert_eq!(m.map(10.0, 1000.0), None); // pillar bar
        assert_eq!(m.map(500.0, 120.0), None); // cutout / letterbox
    }

    #[test]
    fn landscape_rotations_exact() {
        let insets = Insets::default();
        // 2000x1000 surface, guest 400x800 pt rotated: content 800x400 pt-ish, fit scale 1.25
        let m90 =
            TouchMapper::fit((2000.0, 1000.0), insets, (400.0, 800.0), Rotation::R90).unwrap();
        // fit scale = min(2000/800, 1000/400)=2.5 -> content 2000x1000 at origin
        // surface bottom-left is guest bottom-right for a clockwise quarter turn
        let bl = m90.map(0.0, 999.99).unwrap();
        assert_eq!((bl.0.round(), bl.1.round()), (400.0, 800.0));
        assert_eq!(m90.map(1000.0, 500.0), Some((200.0, 400.0)));
        // surface top-left maps to guest bottom-left corner for R90
        let tl = m90.map(0.0, 0.0).unwrap();
        assert_eq!((tl.0, tl.1), (0.0, 800.0 - 0.0));
        let m270 =
            TouchMapper::fit((2000.0, 1000.0), insets, (400.0, 800.0), Rotation::R270).unwrap();
        assert_eq!(m270.map(0.0, 0.0), Some((400.0, 0.0)));
        let m180 =
            TouchMapper::fit((1000.0, 2000.0), insets, (400.0, 800.0), Rotation::R180).unwrap();
        assert_eq!(m180.map(250.0, 500.0), Some((300.0, 600.0)));
    }

    #[test]
    fn multitouch_primary_only_and_cancel() {
        let m = portrait();
        let mut t = PointerTracker::default();
        let a = Pointer {
            id: 7,
            x: 52.5,
            y: 165.0,
        };
        let b = Pointer {
            id: 9,
            x: 302.5,
            y: 665.0,
        };
        assert_eq!(
            t.feed(Action::Down, 7, &[a], &m),
            Some(GuestEvent::Began(0.0, 0.0))
        );
        assert_eq!(t.feed(Action::PointerDown, 9, &[a, b], &m), None);
        assert_eq!(
            t.feed(Action::Move, 0, &[a, b], &m),
            Some(GuestEvent::Moved(0.0, 0.0))
        );
        // secondary lifting does not end the gesture
        assert_eq!(t.feed(Action::PointerUp, 9, &[a, b], &m), None);
        assert_eq!(t.primary(), Some(7));
        // primary lifts while another is down: end, no promotion
        assert_eq!(
            t.feed(Action::PointerUp, 7, &[a, b], &m),
            Some(GuestEvent::Ended(0.0, 0.0))
        );
        assert_eq!(t.feed(Action::Move, 0, &[b], &m), None);
        // cancel
        t.feed(Action::Down, 9, &[b], &m);
        assert_eq!(
            t.feed(Action::Cancel, 0, &[b], &m),
            Some(GuestEvent::Cancelled)
        );
        assert_eq!(t.feed(Action::Cancel, 0, &[b], &m), None);
        assert_eq!(t.feed(Action::Up, 9, &[b], &m), None);
    }

    #[test]
    fn up_in_letterbox_is_clamped_not_dropped() {
        let m = portrait();
        let mut t = PointerTracker::default();
        let a = Pointer {
            id: 1,
            x: 302.5,
            y: 665.0,
        };
        t.feed(Action::Down, 1, &[a], &m);
        let off = Pointer {
            id: 1,
            x: 5.0,
            y: 665.0,
        };
        assert_eq!(t.feed(Action::Move, 0, &[off], &m), None);
        match t.feed(Action::Up, 1, &[off], &m) {
            Some(GuestEvent::Ended(x, y)) => assert!(x.abs() < 0.01 && (y - 200.0).abs() < 0.01),
            o => panic!("{o:?}"),
        }
    }

    #[test]
    fn gesture_cancel_only_when_press_live() {
        let mut g = Gesture::default();
        g.feed(Sample::Down(1.0, 1.0));
        assert_eq!(g.cancel(), Some(Effect::Cancel));
        assert_eq!(g.cancel(), None);
        g.feed(Sample::Down(1.0, 1.0));
        g.feed(Sample::Move(1.0, 40.0));
        assert_eq!(g.cancel(), None);
        assert!(!g.active());
    }
}
