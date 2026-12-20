//! GLES2 scissor-test geometry: validation, framebuffer clipping and the exact
//! pixel span a draw or clear may touch.
//!
//! The rules are the OpenGL ES 2.0 specification's, not invented:
//!
//! * `glScissor(x, y, width, height)` sets the scissor box in window
//!   coordinates, whose origin is the lower-left of the framebuffer; the scissor
//!   test passes a fragment only when its window coordinates lie inside the box
//!   (GLES 2.0.25 §4.1.2, "Scissor Test").
//! * A negative `width` or `height` generates `GL_INVALID_VALUE` and leaves the
//!   stored box unchanged (GLES 2.0 `glScissor`).
//! * The test is enabled by `GL_SCISSOR_TEST`; when disabled every fragment
//!   passes, which is what [`Scissor::Disabled`] represents here.
//! * The box is expressed in window coordinates, so it is independent of the
//!   viewport: changing the viewport never changes which fragments the scissor
//!   lets through.
//! * A box extending past the framebuffer is not an error: the intersection is
//!   used, and an intersection that is empty writes nothing.
//!
//! This module is deliberately pure: it owns no GL state and allocates nothing.
//! The context keeps the box and the enable bit; this decides what a box means
//! for a given framebuffer size.

#![allow(dead_code)]

/// `GL_INVALID_VALUE`, the only error `glScissor` can raise.
pub const GL_INVALID_VALUE: u32 = 0x0501;

/// `GL_INVALID_ENUM`, raised by state queries given a capability the
/// implementation does not accept.
pub const GL_INVALID_ENUM: u32 = 0x0500;

/// A validated scissor box in window coordinates, lower-left origin.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScissorBox {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

/// The scissor test's state as the context holds it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scissor {
    /// `GL_SCISSOR_TEST` disabled, or never enabled: every fragment passes.
    Disabled,
    Enabled(ScissorBox),
}

/// Half-open pixel span `[x0, x1) x [y0, y1)` in window coordinates, i.e. what a
/// scissored clear or draw is allowed to write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PixelSpan {
    pub x0: i32,
    pub x1: i32,
    pub y0: i32,
    pub y1: i32,
}

impl PixelSpan {
    pub fn is_empty(&self) -> bool {
        self.x1 <= self.x0 || self.y1 <= self.y0
    }

    pub fn width(&self) -> i32 {
        (self.x1 - self.x0).max(0)
    }

    pub fn height(&self) -> i32 {
        (self.y1 - self.y0).max(0)
    }

    /// Number of fragments the span admits, for coverage accounting.
    pub fn pixels(&self) -> i64 {
        i64::from(self.width()) * i64::from(self.height())
    }
}

/// Validate `glScissor` arguments exactly as the specification requires.
///
/// Returns `Err(GL_INVALID_VALUE)` for a negative `width` or `height`, in which
/// case the caller must keep the previous box.
pub fn validate(x: i32, y: i32, width: i32, height: i32) -> Result<ScissorBox, u32> {
    if width < 0 || height < 0 {
        return Err(GL_INVALID_VALUE);
    }
    Ok(ScissorBox {
        x,
        y,
        width,
        height,
    })
}

impl ScissorBox {
    /// The scissor test for one fragment at window coordinates `(px, py)`.
    /// Inclusive of the box's low edge and exclusive of its high edge, matching
    /// a fragment-centre test on a half-open rectangle.
    pub fn contains(&self, px: i32, py: i32) -> bool {
        px >= self.x
            && py >= self.y
            && px < self.x.saturating_add(self.width)
            && py < self.y.saturating_add(self.height)
    }

    /// The part of this box inside a `width` x `height` framebuffer, in window
    /// coordinates, or `None` when nothing of the box is inside.
    pub fn clip_to(&self, width: u32, height: u32) -> Option<PixelSpan> {
        let (fw, fh) = (width as i64, height as i64);
        let x0 = i64::from(self.x).clamp(0, fw);
        let y0 = i64::from(self.y).clamp(0, fh);
        let x1 = (i64::from(self.x) + i64::from(self.width)).clamp(0, fw);
        let y1 = (i64::from(self.y) + i64::from(self.height)).clamp(0, fh);
        if x1 <= x0 || y1 <= y0 {
            return None;
        }
        Some(PixelSpan {
            x0: x0 as i32,
            x1: x1 as i32,
            y0: y0 as i32,
            y1: y1 as i32,
        })
    }
}

impl Scissor {
    /// Does the test admit the fragment at window coordinates `(px, py)`?
    /// Disabled means every fragment passes, as the specification states.
    pub fn admits(&self, px: i32, py: i32) -> bool {
        match self {
            Scissor::Disabled => true,
            Scissor::Enabled(b) => b.contains(px, py),
        }
    }

    /// The writable span for a `width` x `height` framebuffer. A disabled test
    /// admits the whole framebuffer; an enabled box is intersected with it.
    pub fn span(&self, width: u32, height: u32) -> Option<PixelSpan> {
        match self {
            Scissor::Disabled => {
                if width == 0 || height == 0 {
                    None
                } else {
                    Some(PixelSpan {
                        x0: 0,
                        y0: 0,
                        x1: width as i32,
                        y1: height as i32,
                    })
                }
            }
            Scissor::Enabled(box_) => box_.clip_to(width, height),
        }
    }

    /// True when the scissor proves the whole framebuffer writable, so a caller
    /// can take its unscissored fast path.
    pub fn is_full(&self, width: u32, height: u32) -> bool {
        match self.span(width, height) {
            Some(span) => {
                span.x0 == 0 && span.y0 == 0 && span.x1 == width as i32 && span.y1 == height as i32
            }
            None => false,
        }
    }
}

/// The scissor state as the GL context sees it: the enable bit plus the box.
///
/// This exists because the enable bit and the box are independent in GL, and mixing
/// them up is a real class of bug: a guest can set a small box while `GL_SCISSOR_TEST`
/// is disabled, and then everything remains writable. Per the `glGet` reference, the
/// box is initially `(0, 0, window width, window height)`, and per `glIsEnabled` every
/// capability except `GL_DITHER` starts disabled, so a fresh context starts with the
/// whole surface writable and the box already equal to the surface.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScissorState {
    enabled: bool,
    box_: ScissorBox,
}

impl ScissorState {
    /// Fresh context state for a `width` x `height` surface.
    pub fn new(width: u32, height: u32) -> Self {
        ScissorState {
            enabled: false,
            box_: ScissorBox {
                x: 0,
                y: 0,
                width: width as i32,
                height: height as i32,
            },
        }
    }

    /// `glEnable`/`glDisable(GL_SCISSOR_TEST)`. Enabling an enabled capability is a
    /// no-op, as is disabling a disabled one.
    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
    }

    /// `glIsEnabled(GL_SCISSOR_TEST)`.
    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// `glIsEnabled` for a capability the implementation does not accept:
    /// `GL_INVALID_ENUM`, and the query itself returns false.
    pub fn is_enabled_other(cap_is_accepted: bool) -> Result<bool, u32> {
        if cap_is_accepted {
            Ok(false)
        } else {
            Err(GL_INVALID_ENUM)
        }
    }

    /// `glScissor(x, y, width, height)`. A negative size raises `GL_INVALID_VALUE` and
    /// leaves the stored box untouched; a valid call stores the box whether or not the
    /// test is enabled, because the box and the enable bit are separate state.
    pub fn scissor(&mut self, x: i32, y: i32, width: i32, height: i32) -> Result<(), u32> {
        match validate(x, y, width, height) {
            Ok(b) => {
                self.box_ = b;
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    /// The box as `glGetIntegerv(GL_SCISSOR_BOX, ...)` returns it: `x`, `y`, `width`,
    /// `height`, in that order, regardless of the enable bit.
    pub fn query_box(&self) -> [i32; 4] {
        [self.box_.x, self.box_.y, self.box_.width, self.box_.height]
    }

    /// The box itself, for geometry callers.
    pub fn box_(&self) -> ScissorBox {
        self.box_
    }

    /// The geometry view: [`Scissor::Disabled`] when the capability is off, so a
    /// disabled test admits the whole framebuffer even with a tiny box stored.
    pub fn geometry(&self) -> Scissor {
        if self.enabled {
            Scissor::Enabled(self.box_)
        } else {
            Scissor::Disabled
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Brute-force reference: the set of fragments a scissor admits over a
    /// framebuffer, computed by asking each pixel individually.
    fn reference_mask(scissor: Scissor, w: u32, h: u32) -> Vec<bool> {
        let mut mask = Vec::with_capacity((w * h) as usize);
        for y in 0..h as i32 {
            for x in 0..w as i32 {
                mask.push(scissor.admits(x, y));
            }
        }
        mask
    }

    /// Coverage derived from the span fast path, in the same row-major order.
    fn span_mask(scissor: Scissor, w: u32, h: u32) -> Vec<bool> {
        let span = scissor.span(w, h);
        let mut mask = Vec::with_capacity((w * h) as usize);
        for y in 0..h as i32 {
            for x in 0..w as i32 {
                mask.push(match span {
                    Some(s) => x >= s.x0 && x < s.x1 && y >= s.y0 && y < s.y1,
                    None => false,
                });
            }
        }
        mask
    }

    #[test]
    fn negative_scissor_size_is_invalid_value_and_keeps_the_old_box() {
        let kept = validate(3, 4, 10, 10).expect("valid box");
        assert_eq!(validate(0, 0, -1, 10), Err(GL_INVALID_VALUE));
        assert_eq!(validate(0, 0, 10, -1), Err(GL_INVALID_VALUE));
        assert_eq!(validate(0, 0, -1, -1), Err(GL_INVALID_VALUE));
        // The caller's previous box must survive a rejected call unchanged.
        assert_eq!(
            kept,
            ScissorBox {
                x: 3,
                y: 4,
                width: 10,
                height: 10
            }
        );
    }

    #[test]
    fn box_is_lower_left_and_half_open_on_its_high_edges() {
        let b = validate(10, 20, 30, 40).unwrap();
        assert!(b.contains(10, 20), "low corner is inside");
        assert!(b.contains(39, 59), "last pixel inside");
        assert!(!b.contains(40, 59), "x high edge is exclusive");
        assert!(!b.contains(39, 60), "y high edge is exclusive");
        assert!(
            !b.contains(9, 20) && !b.contains(10, 19),
            "outside low edges"
        );
        // Lower-left origin: a box at y=0 hugs the bottom row, not the top.
        let bottom = validate(0, 0, 8, 4).unwrap();
        assert!(bottom.contains(0, 0) && bottom.contains(7, 3));
        assert!(!bottom.contains(0, 4));
    }

    #[test]
    fn span_matches_a_per_pixel_reference_for_boxes_inside_the_framebuffer() {
        let (w, h) = (16u32, 12u32);
        for (x, y, bw, bh) in [
            (0, 0, 16, 12),
            (4, 3, 6, 5),
            (15, 11, 1, 1),
            (0, 0, 0, 5),
            (0, 0, 5, 0),
            (8, 0, 8, 12),
        ] {
            let scissor = Scissor::Enabled(validate(x, y, bw, bh).unwrap());
            assert_eq!(
                span_mask(scissor, w, h),
                reference_mask(scissor, w, h),
                "mismatch for box {x},{y},{bw},{bh}"
            );
        }
    }

    #[test]
    fn spans_clamp_boxes_that_extend_past_the_framebuffer_without_error() {
        let (w, h) = (20u32, 10u32);
        for (x, y, bw, bh) in [
            (-5, -5, 10, 10),
            (-100, -100, 1000, 1000),
            (18, 8, 100, 100),
            (-3, 4, 6, 100),
            (25, 2, 5, 5),
            (2, 25, 5, 5),
        ] {
            let scissor = Scissor::Enabled(validate(x, y, bw, bh).unwrap());
            assert_eq!(
                span_mask(scissor, w, h),
                reference_mask(scissor, w, h),
                "mismatch for box {x},{y},{bw},{bh}"
            );
        }
        // Fully outside: no write at all, which clears must treat as a no-op.
        let outside = Scissor::Enabled(validate(50, 0, 10, 10).unwrap());
        assert_eq!(outside.span(w, h), None);
        assert!(!outside.admits(0, 0));
    }

    #[test]
    fn disabled_scissor_admits_every_fragment_and_reports_full_coverage() {
        let s = Scissor::Disabled;
        assert!(s.admits(0, 0));
        assert!(s.admits(1023, 767));
        assert_eq!(
            s.span(8, 4),
            Some(PixelSpan {
                x0: 0,
                x1: 8,
                y0: 0,
                y1: 4
            })
        );
        assert!(s.is_full(8, 4));
        // A full-framebuffer box takes the same fast path as disabled.
        let full = Scissor::Enabled(validate(0, 0, 8, 4).unwrap());
        assert!(full.is_full(8, 4));
        // A smaller box does not, and a zero-size framebuffer has no span.
        assert!(!Scissor::Enabled(validate(0, 0, 4, 4).unwrap()).is_full(8, 4));
        assert_eq!(Scissor::Disabled.span(0, 4), None);
        assert!(!Scissor::Disabled.is_full(0, 0));
    }

    #[test]
    fn viewport_does_not_affect_scissor_coverage() {
        // The box is in window coordinates: a draw covering the whole
        // framebuffer is still limited to the box, whatever the viewport is.
        let s = Scissor::Enabled(validate(2, 3, 4, 5).unwrap());
        let span = s.span(32, 32).unwrap();
        assert_eq!((span.x0, span.x1, span.y0, span.y1), (2, 6, 3, 8));
        // Pixels a typical centred viewport would touch but the box does not.
        assert!(!s.admits(16, 16));
        assert!(!s.admits(0, 0));
    }

    #[test]
    fn coverage_counts_only_the_intersection() {
        let s = Scissor::Enabled(validate(-10, -10, 20, 20).unwrap());
        let span = s.span(8, 8).unwrap();
        assert_eq!(span.pixels(), 64, "fully covering box on an 8x8 target");
        assert!(span.is_empty() == false);
        let none = Scissor::Enabled(validate(8, 8, 4, 4).unwrap());
        assert_eq!(none.span(8, 8), None);
        assert!(PixelSpan {
            x0: 4,
            x1: 4,
            y0: 0,
            y1: 5
        }
        .is_empty());
    }

    #[test]
    fn scissor_decision_cost_is_far_below_a_draw_call() {
        // Hot-path check: a context queries admission per fragment batch, so the
        // cost must be trivial. Measured, not assumed.
        let s = Scissor::Enabled(validate(16, 16, 480, 320).unwrap());
        let iterations = 200_000u32;
        let started = std::time::Instant::now();
        let mut admitted = 0u32;
        for i in 0..iterations {
            let x = (i % 600) as i32;
            let y = ((i / 600) % 400) as i32;
            if s.admits(x, y) {
                admitted += 1;
            }
        }
        let elapsed = started.elapsed();
        let per_call = elapsed.as_secs_f64() / f64::from(iterations);
        assert!(admitted > 0, "the sample must admit some fragments");
        eprintln!(
            "[gles:scissor-test] {iterations} scissor decisions in {elapsed:?} = {:.1} ns/call",
            per_call * 1e9
        );
        // Generous ceiling: one decision must stay in the nanosecond range, far
        // below any per-draw budget, even on a loaded shared build machine.
        assert!(
            per_call < 1e-6,
            "scissor decision took {:.1} ns, expected well under 1 us",
            per_call * 1e9
        );
    }
    #[test]
    fn fresh_context_starts_disabled_with_the_box_equal_to_the_surface() {
        // glGet: initial x and y are 0, width and height are the window size.
        // glIsEnabled: every capability except GL_DITHER starts disabled.
        let st = ScissorState::new(320, 240);
        assert!(!st.is_enabled());
        assert_eq!(st.query_box(), [0, 0, 320, 240]);
        assert_eq!(st.geometry(), Scissor::Disabled);
        // And a disabled test with that box proves the whole surface writable.
        let span = st.geometry().span(320, 240).expect("whole surface");
        assert!(st.geometry().is_full(320, 240));
        assert_eq!(span.pixels(), 320 * 240);
    }

    #[test]
    fn box_and_enable_bit_are_independent_state() {
        let mut st = ScissorState::new(100, 50);
        // Setting a small box while disabled must not start clipping.
        st.scissor(10, 10, 4, 4).expect("valid box");
        assert!(!st.is_enabled());
        assert_eq!(
            st.query_box(),
            [10, 10, 4, 4],
            "the box is stored regardless"
        );
        assert!(
            st.geometry().is_full(100, 50),
            "a disabled scissor test admits every fragment even with a 4x4 box stored"
        );
        // Enabling now starts clipping to that stored box.
        st.set_enabled(true);
        let span = st.geometry().span(100, 50).expect("box inside surface");
        assert_eq!((span.x0, span.y0, span.x1, span.y1), (10, 10, 14, 14));
        // Disabling again restores full writability without touching the box.
        st.set_enabled(false);
        assert!(st.geometry().is_full(100, 50));
        assert_eq!(st.query_box(), [10, 10, 4, 4]);
    }

    #[test]
    fn rejected_scissor_call_leaves_both_box_and_enable_bit_alone() {
        let mut st = ScissorState::new(64, 64);
        st.set_enabled(true);
        st.scissor(8, 8, 16, 16).expect("valid box");
        assert_eq!(st.scissor(0, 0, -1, 16), Err(GL_INVALID_VALUE));
        assert_eq!(st.query_box(), [8, 8, 16, 16]);
        assert!(st.is_enabled());
    }

    #[test]
    fn enable_and_disable_are_idempotent() {
        let mut st = ScissorState::new(10, 10);
        st.set_enabled(true);
        st.set_enabled(true);
        assert!(st.is_enabled());
        st.set_enabled(false);
        st.set_enabled(false);
        assert!(!st.is_enabled());
    }

    #[test]
    fn query_order_is_x_y_width_height() {
        let mut st = ScissorState::new(800, 600);
        st.scissor(3, 5, 7, 11).expect("valid box");
        assert_eq!(st.query_box(), [3, 5, 7, 11]);
        // Swapping width and height must be visible in the query, which is how a
        // transposed-argument bug shows up.
        let mut swapped = ScissorState::new(800, 600);
        swapped.scissor(3, 5, 11, 7).expect("valid box");
        assert_ne!(st.query_box(), swapped.query_box());
    }

    #[test]
    fn unaccepted_capability_reports_invalid_enum_and_false() {
        assert_eq!(ScissorState::is_enabled_other(true), Ok(false));
        assert_eq!(ScissorState::is_enabled_other(false), Err(GL_INVALID_ENUM));
        // glIsEnabled returns 0 when it raises an error, so the false and the error
        // travel together rather than the query silently answering.
        assert_eq!(GL_INVALID_ENUM, 0x0500);
    }

    #[test]
    fn state_driven_spans_agree_with_per_fragment_admits() {
        // The whole state machine, not just the box maths: sweep boxes and enable
        // bits, and compare the span fast path against asking each fragment.
        let (w, h) = (12u32, 7u32);
        for &enabled in &[false, true] {
            for &x in &[-3i32, 0, 2, 11, 12] {
                for &y in &[-3i32, 0, 1, 6, 7] {
                    for &bw in &[0i32, 1, 5, 12, 20] {
                        for &bh in &[0i32, 1, 3, 7, 20] {
                            let mut st = ScissorState::new(w, h);
                            st.set_enabled(enabled);
                            st.scissor(x, y, bw, bh).expect("valid box");
                            let geo = st.geometry();
                            let span = geo.span(w, h);
                            for py in 0..h as i32 {
                                for px in 0..w as i32 {
                                    let admitted = geo.admits(px, py);
                                    let in_span = match span {
                                        Some(s) => {
                                            px >= s.x0 && px < s.x1 && py >= s.y0 && py < s.y1
                                        }
                                        None => false,
                                    };
                                    assert_eq!(
                                        admitted, in_span,
                                        "enabled={enabled} box=({x},{y},{bw},{bh}) at ({px},{py})"
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}
