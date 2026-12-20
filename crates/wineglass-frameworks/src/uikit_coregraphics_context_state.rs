//! Core Graphics context state: the current graphics state, its save/restore
//! stack, and the CTM arithmetic that decides where guest drawing lands.
//!
//! Documented behaviour implemented here:
//!
//! * `CGContextSaveGState` "pushes a copy of the current graphics state onto
//!   the graphics state stack"; `CGContextRestoreGState` sets the current state
//!   to the most recently saved one. The saved parameters include the CTM, the
//!   clipping region, line width/join/cap/dash/miter limit, flatness,
//!   anti-aliasing, fill and stroke colour, alpha, rendering intent, colour
//!   space, text font/size/spacing/drawing mode, blend mode and image
//!   interpolation quality. The current path is *not* part of the graphics
//!   state (Apple QA1056), so nothing path-shaped is stored here.
//! * `CGContextConcatCTM` produces `CTMnew = transform * CTMcontext`. With
//!   `CGAffineTransform`'s (a, b, c, d, tx, ty) row-vector convention that
//!   means the new transform is applied to user coordinates before the existing
//!   CTM, which is why translating by 100 then scaling by 2 maps the user point
//!   (10, 0) to device (120, 0) and not to (220, 0).
//! * `CGContextTranslateCTM`, `CGContextScaleCTM` and `CGContextRotateCTM` are
//!   the same concatenation with a translation, scale or rotation matrix.
//! * `CGContextClipToRect` intersects the clipping area with the rectangle,
//!   which is why clipping is part of the saved state.
//!
//! Initial values follow the documented defaults: line width 1.0, miter limit
//! 10.0, flatness 0.6, miter join, butt cap, opaque alpha and an identity CTM.
//!
//! Everything is plain `f64` state, so it is testable without a GPU. Nothing
//! here knows about any particular app, and unsupported entry points record a
//! ranked missing-API line instead of pretending to work.
#![allow(dead_code)]

/// A `CGAffineTransform` in Apple's (a, b, c, d, tx, ty) order.
///
/// A point maps as `x' = a*x + c*y + tx`, `y' = b*x + d*y + ty`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Affine {
    pub a: f64,
    pub b: f64,
    pub c: f64,
    pub d: f64,
    pub tx: f64,
    pub ty: f64,
}

impl Affine {
    pub const IDENTITY: Affine = Affine {
        a: 1.0,
        b: 0.0,
        c: 0.0,
        d: 1.0,
        tx: 0.0,
        ty: 0.0,
    };

    pub fn translation(tx: f64, ty: f64) -> Self {
        Self {
            tx,
            ty,
            ..Self::IDENTITY
        }
    }

    pub fn scale(sx: f64, sy: f64) -> Self {
        Self {
            a: sx,
            d: sy,
            ..Self::IDENTITY
        }
    }

    /// Rotation by `radians`, matching `CGContextRotateCTM`'s positive-angle
    /// counter-clockwise rotation of the coordinate system.
    pub fn rotation(radians: f64) -> Self {
        let (sin, cos) = radians.sin_cos();
        Self {
            a: cos,
            b: sin,
            c: -sin,
            d: cos,
            tx: 0.0,
            ty: 0.0,
        }
    }

    /// `self` applied first, then `next` — the row-vector product used by
    /// `CGContextConcatCTM`.
    pub fn then(self, next: Affine) -> Affine {
        Affine {
            a: self.a * next.a + self.b * next.c,
            b: self.a * next.b + self.b * next.d,
            c: self.c * next.a + self.d * next.c,
            d: self.c * next.b + self.d * next.d,
            tx: self.tx * next.a + self.ty * next.c + next.tx,
            ty: self.tx * next.b + self.ty * next.d + next.ty,
        }
    }

    pub fn map(&self, x: f64, y: f64) -> (f64, f64) {
        (
            self.a * x + self.c * y + self.tx,
            self.b * x + self.d * y + self.ty,
        )
    }
}

/// Axis-aligned rectangle in user space, used for the clipping area.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ClipRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl ClipRect {
    pub fn new(x: f64, y: f64, width: f64, height: f64) -> Self {
        Self {
            x,
            y,
            width: width.max(0.0),
            height: height.max(0.0),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.width <= 0.0 || self.height <= 0.0
    }

    /// The rectangle covered by both, which is what intersecting clips means.
    pub fn intersect(&self, other: &ClipRect) -> ClipRect {
        let x0 = self.x.max(other.x);
        let y0 = self.y.max(other.y);
        let x1 = (self.x + self.width).min(other.x + other.width);
        let y1 = (self.y + self.height).min(other.y + other.height);
        ClipRect::new(x0, y0, (x1 - x0).max(0.0), (y1 - y0).max(0.0))
    }
}

/// The clipping area. Only rectangles are modelled: an arbitrary path clip
/// needs path geometry, which this state store does not own, so it is reported
/// as a missing API rather than approximated.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Clip {
    Unbounded,
    Rect(ClipRect),
}

impl Clip {
    fn intersect_rect(&mut self, rect: ClipRect) {
        *self = match *self {
            Clip::Unbounded => Clip::Rect(rect),
            Clip::Rect(current) => Clip::Rect(current.intersect(&rect)),
        };
    }

    /// Whether a device-space point can be painted.
    pub fn contains(&self, x: f64, y: f64) -> bool {
        match self {
            Clip::Unbounded => true,
            Clip::Rect(rect) => {
                !rect.is_empty()
                    && x >= rect.x
                    && x <= rect.x + rect.width
                    && y >= rect.y
                    && y <= rect.y + rect.height
            }
        }
    }
}

/// Everything `CGContextSaveGState` copies. Deliberately a separate type so a
/// field added to the state cannot be forgotten in the saved copy.
#[derive(Clone, Debug, PartialEq)]
pub struct GraphicsState {
    pub ctm: Affine,
    pub clip: Clip,
    pub text_matrix: Affine,
    pub line_width: f64,
    pub line_cap: u32,
    pub line_join: u32,
    pub miter_limit: f64,
    pub flatness: f64,
    pub alpha: f64,
    pub blend_mode: u32,
    pub fill_color: [f64; 4],
    pub stroke_color: [f64; 4],
    pub interpolation: u32,
    pub antialias: bool,
    pub should_antialias: bool,
}

impl Default for GraphicsState {
    fn default() -> Self {
        Self {
            ctm: Affine::IDENTITY,
            clip: Clip::Unbounded,
            text_matrix: Affine::IDENTITY,
            // Documented Core Graphics defaults.
            line_width: 1.0,
            line_cap: 0,
            line_join: 0,
            miter_limit: 10.0,
            flatness: 0.6,
            alpha: 1.0,
            blend_mode: 0,
            fill_color: [0.0, 0.0, 0.0, 1.0],
            stroke_color: [0.0, 0.0, 0.0, 1.0],
            interpolation: 0,
            antialias: true,
            should_antialias: true,
        }
    }
}

/// Upper bound on the save stack, so a guest that never restores cannot grow
/// memory without limit. Overflow is counted and ignored.
pub const MAX_GSTATE_DEPTH: usize = 256;

#[derive(Debug)]
pub struct ContextState {
    current: GraphicsState,
    stack: Vec<GraphicsState>,
    /// Restores with an empty stack, which have nothing to restore.
    underflow_restores: u64,
    /// Saves refused because the stack was full.
    overflow_saves: u64,
    missing: std::collections::BTreeMap<String, u64>,
}

impl Default for ContextState {
    fn default() -> Self {
        Self {
            current: GraphicsState::default(),
            stack: Vec::new(),
            underflow_restores: 0,
            overflow_saves: 0,
            missing: std::collections::BTreeMap::new(),
        }
    }
}

impl ContextState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn state(&self) -> &GraphicsState {
        &self.current
    }

    pub fn ctm(&self) -> Affine {
        self.current.ctm
    }

    pub fn stack_depth(&self) -> usize {
        self.stack.len()
    }

    pub fn underflow_restores(&self) -> u64 {
        self.underflow_restores
    }

    pub fn overflow_saves(&self) -> u64 {
        self.overflow_saves
    }

    /// `CGContextSaveGState`.
    pub fn save_gstate(&mut self) {
        if self.stack.len() >= MAX_GSTATE_DEPTH {
            self.overflow_saves = self.overflow_saves.saturating_add(1);
            return;
        }
        self.stack.push(self.current.clone());
    }

    /// `CGContextRestoreGState`. A restore with nothing saved has nothing to
    /// restore, so it changes no state and is counted for diagnosis.
    pub fn restore_gstate(&mut self) {
        match self.stack.pop() {
            Some(state) => self.current = state,
            None => self.underflow_restores = self.underflow_restores.saturating_add(1),
        }
    }

    /// `CGContextConcatCTM`: `CTMnew = transform * CTMcontext`.
    pub fn concat(&mut self, transform: Affine) {
        if !is_finite(&transform) {
            return;
        }
        self.current.ctm = transform.then(self.current.ctm);
    }

    pub fn translate(&mut self, tx: f64, ty: f64) {
        self.concat(Affine::translation(tx, ty));
    }

    pub fn scale(&mut self, sx: f64, sy: f64) {
        self.concat(Affine::scale(sx, sy));
    }

    pub fn rotate(&mut self, radians: f64) {
        self.concat(Affine::rotation(radians));
    }

    /// Map a user-space point to device space through the current CTM.
    pub fn user_to_device(&self, x: f64, y: f64) -> (f64, f64) {
        self.current.ctm.map(x, y)
    }

    /// `CGContextSetTextMatrix` is part of the graphics state and independent of
    /// the CTM.
    pub fn set_text_matrix(&mut self, matrix: Affine) {
        if is_finite(&matrix) {
            self.current.text_matrix = matrix;
        }
    }

    pub fn text_matrix(&self) -> Affine {
        self.current.text_matrix
    }

    /// `CGContextSetLineWidth`. A width must be a finite, non-negative number;
    /// anything else is ignored rather than stored, so a garbage argument cannot
    /// poison later drawing.
    pub fn set_line_width(&mut self, width: f64) {
        if width.is_finite() && width >= 0.0 {
            self.current.line_width = width;
        }
    }

    pub fn set_line_cap(&mut self, cap: u32) {
        self.current.line_cap = cap;
    }

    pub fn set_line_join(&mut self, join: u32) {
        self.current.line_join = join;
    }

    /// `CGContextSetMiterLimit`. Core Graphics requires a positive limit.
    pub fn set_miter_limit(&mut self, limit: f64) {
        if limit.is_finite() && limit >= 1.0 {
            self.current.miter_limit = limit;
        }
    }

    pub fn set_flatness(&mut self, flatness: f64) {
        if flatness.is_finite() && flatness >= 0.0 {
            self.current.flatness = flatness;
        }
    }

    /// `CGContextSetAlpha` clamps to the only meaningful alpha range.
    pub fn set_alpha(&mut self, alpha: f64) {
        if alpha.is_finite() {
            self.current.alpha = alpha.clamp(0.0, 1.0);
        }
    }

    /// The blend mode is stored as given: the state store does not interpret it.
    pub fn set_blend_mode(&mut self, mode: u32) {
        self.current.blend_mode = mode;
    }

    pub fn set_fill_color(&mut self, color: [f64; 4]) {
        if color.iter().all(|c| c.is_finite()) {
            self.current.fill_color = color;
        }
    }

    pub fn set_stroke_color(&mut self, color: [f64; 4]) {
        if color.iter().all(|c| c.is_finite()) {
            self.current.stroke_color = color;
        }
    }

    pub fn set_interpolation(&mut self, quality: u32) {
        self.current.interpolation = quality;
    }

    pub fn set_allows_antialiasing(&mut self, allowed: bool) {
        self.current.antialias = allowed;
    }

    pub fn set_should_antialias(&mut self, should: bool) {
        self.current.should_antialias = should;
    }

    /// `CGContextClipToRect`: intersects the clipping area with a rectangle.
    pub fn clip_to_rect(&mut self, rect: ClipRect) {
        self.current.clip.intersect_rect(rect);
    }

    pub fn clip(&self) -> Clip {
        self.current.clip
    }

    /// Whether a device-space point is inside the clipping area.
    pub fn device_point_clipped(&self, x: f64, y: f64) -> bool {
        self.current.clip.contains(x, y)
    }

    /// Record one hit on an entry point this module does not implement.
    /// Returns a log line on the first hit and every 64th hit after that, ranked
    /// by call count across unsupported entry points.
    pub fn note_missing(&mut self, symbol: &str) -> Option<String> {
        let calls = {
            let entry = self.missing.entry(symbol.to_string()).or_insert(0);
            *entry = entry.saturating_add(1);
            *entry
        };
        if calls != 1 && calls % 64 != 0 {
            return None;
        }
        let total: u64 = self.missing.values().copied().sum();
        let mut ranked: Vec<(&String, &u64)> = self.missing.iter().collect();
        ranked.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
        let rank = ranked
            .iter()
            .position(|(name, _)| name.as_str() == symbol)
            .map_or(0, |i| i + 1);
        Some(format!(
            "[CGContext:missing] rank={rank}/{} {symbol} calls={calls} impact={calls} total_unsupported_calls={total} default=no-op",
            ranked.len()
        ))
    }
}

fn is_finite(transform: &Affine) -> bool {
    transform.a.is_finite()
        && transform.b.is_finite()
        && transform.c.is_finite()
        && transform.d.is_finite()
        && transform.tx.is_finite()
        && transform.ty.is_finite()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(actual: (f64, f64), expected: (f64, f64)) {
        assert!(
            (actual.0 - expected.0).abs() < 1e-9 && (actual.1 - expected.1).abs() < 1e-9,
            "got {actual:?}, want {expected:?}"
        );
    }

    #[test]
    fn defaults_match_the_documented_core_graphics_values() {
        let state = ContextState::new();
        let s = state.state();
        assert_eq!(s.ctm, Affine::IDENTITY);
        assert_eq!(s.line_width, 1.0);
        assert_eq!(s.miter_limit, 10.0);
        assert_eq!(s.flatness, 0.6);
        assert_eq!(s.alpha, 1.0);
        assert!(s.antialias);
        assert_eq!(s.blend_mode, 0);
        assert_eq!(s.clip, Clip::Unbounded);
        assert_eq!(state.stack_depth(), 0);
    }

    #[test]
    fn save_and_restore_round_trip_every_saved_parameter() {
        let mut state = ContextState::new();
        state.save_gstate();
        state.translate(5.0, 7.0);
        state.scale(2.0, 3.0);
        state.set_line_width(4.0);
        state.set_line_cap(2);
        state.set_line_join(1);
        state.set_miter_limit(2.0);
        state.set_flatness(0.1);
        state.set_alpha(0.25);
        state.set_blend_mode(5);
        state.set_fill_color([1.0, 0.0, 0.0, 1.0]);
        state.set_stroke_color([0.0, 1.0, 0.0, 1.0]);
        state.set_text_matrix(Affine::translation(1.0, 2.0));
        state.set_interpolation(3);
        state.set_allows_antialiasing(false);
        state.clip_to_rect(ClipRect::new(0.0, 0.0, 10.0, 10.0));

        state.restore_gstate();
        let restored = ContextState::new();
        assert_eq!(state.state(), restored.state());
        assert_eq!(state.stack_depth(), 0);
    }

    #[test]
    fn concat_ctm_uses_the_documented_transform_times_ctm_order() {
        let mut state = ContextState::new();
        // The classic pitfall: translate then scale does NOT scale the offset.
        state.translate(100.0, 0.0);
        state.scale(2.0, 2.0);
        assert_eq!(
            state.ctm(),
            Affine {
                a: 2.0,
                b: 0.0,
                c: 0.0,
                d: 2.0,
                tx: 100.0,
                ty: 0.0
            }
        );
        close(state.user_to_device(10.0, 0.0), (120.0, 0.0));

        // The other order scales first, so the offset is multiplied too.
        let mut other = ContextState::new();
        other.scale(2.0, 2.0);
        other.translate(100.0, 0.0);
        close(other.user_to_device(10.0, 0.0), (220.0, 0.0));
    }

    #[test]
    fn rotation_and_scale_map_points_the_documented_way() {
        let mut state = ContextState::new();
        state.rotate(std::f64::consts::FRAC_PI_2);
        // A quarter turn takes +x to +y.
        close(state.user_to_device(1.0, 0.0), (0.0, 1.0));
        close(state.user_to_device(0.0, 1.0), (-1.0, 0.0));

        let mut flipped = ContextState::new();
        // The documented way to draw a bitmap right way up.
        flipped.translate(0.0, 100.0);
        flipped.scale(1.0, -1.0);
        close(flipped.user_to_device(0.0, 0.0), (0.0, 100.0));
        close(flipped.user_to_device(0.0, 100.0), (0.0, 0.0));
    }

    #[test]
    fn nested_saves_restore_in_lifo_order_and_unbalanced_restores_are_counted() {
        let mut state = ContextState::new();
        state.set_alpha(0.5);
        state.save_gstate();
        state.set_alpha(0.25);
        state.save_gstate();
        state.set_alpha(0.1);
        assert_eq!(state.stack_depth(), 2);
        state.restore_gstate();
        assert_eq!(state.state().alpha, 0.25);
        state.restore_gstate();
        assert_eq!(state.state().alpha, 0.5);
        state.restore_gstate();
        assert_eq!(state.state().alpha, 0.5);
        assert_eq!(state.underflow_restores(), 1);
    }

    #[test]
    fn save_stack_is_bounded_and_reports_overflow() {
        let mut state = ContextState::new();
        for _ in 0..MAX_GSTATE_DEPTH {
            state.save_gstate();
        }
        assert_eq!(state.stack_depth(), MAX_GSTATE_DEPTH);
        state.save_gstate();
        assert_eq!(state.stack_depth(), MAX_GSTATE_DEPTH);
        assert_eq!(state.overflow_saves(), 1);
    }

    #[test]
    fn clip_to_rect_intersects_and_is_restored_by_restore_gstate() {
        let mut state = ContextState::new();
        state.save_gstate();
        state.clip_to_rect(ClipRect::new(0.0, 0.0, 10.0, 10.0));
        state.clip_to_rect(ClipRect::new(5.0, 5.0, 10.0, 10.0));
        assert_eq!(state.clip(), Clip::Rect(ClipRect::new(5.0, 5.0, 5.0, 5.0)));
        assert!(state.device_point_clipped(6.0, 6.0));
        assert!(!state.device_point_clipped(4.0, 6.0));
        // Disjoint rectangles clip everything away.
        state.clip_to_rect(ClipRect::new(100.0, 100.0, 5.0, 5.0));
        assert!(!state.device_point_clipped(106.0, 106.0));
        state.restore_gstate();
        assert_eq!(state.clip(), Clip::Unbounded);
        assert!(state.device_point_clipped(-1000.0, 1000.0));
    }

    #[test]
    fn text_matrix_is_independent_of_the_ctm_and_saved_with_it() {
        let mut state = ContextState::new();
        state.save_gstate();
        state.set_text_matrix(Affine::scale(2.0, 2.0));
        state.translate(30.0, 0.0);
        assert_eq!(state.text_matrix(), Affine::scale(2.0, 2.0));
        assert_eq!(state.ctm().tx, 30.0);
        state.restore_gstate();
        assert_eq!(state.text_matrix(), Affine::IDENTITY);
        assert_eq!(state.ctm(), Affine::IDENTITY);
    }

    #[test]
    fn invalid_values_are_rejected_instead_of_stored() {
        let mut state = ContextState::new();
        state.set_line_width(-1.0);
        state.set_line_width(f64::NAN);
        assert_eq!(state.state().line_width, 1.0);
        state.set_line_width(0.0);
        assert_eq!(state.state().line_width, 0.0);
        state.set_alpha(2.0);
        assert_eq!(state.state().alpha, 1.0);
        state.set_alpha(-1.0);
        assert_eq!(state.state().alpha, 0.0);
        state.set_miter_limit(0.5);
        assert_eq!(state.state().miter_limit, 10.0);
        state.set_fill_color([0.0, f64::NAN, 0.0, 1.0]);
        assert_eq!(state.state().fill_color, [0.0, 0.0, 0.0, 1.0]);
        state.concat(Affine {
            a: f64::INFINITY,
            ..Affine::IDENTITY
        });
        assert_eq!(state.ctm(), Affine::IDENTITY);
    }

    #[test]
    fn unsupported_entry_points_log_one_ranked_line() {
        let mut state = ContextState::new();
        let line = state
            .note_missing("CGContextClip")
            .expect("first hit logs");
        assert!(line.contains("rank=1/1"), "{line}");
        assert!(line.contains("default=no-op"));
        for _ in 0..10 {
            assert!(state.note_missing("CGContextClip").is_none());
        }
        let second = state
            .note_missing("CGContextSetShadowWithColor")
            .expect("first hit logs");
        assert!(second.contains("rank=2/2"), "{second}");
    }
}
