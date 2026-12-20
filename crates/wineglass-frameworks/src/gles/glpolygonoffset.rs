//! GLES2 polygon offset: the `glPolygonOffset` state and the depth offset it
//! computes.
//!
//! The rules are the OpenGL ES 2.0 specification's and the Khronos reference
//! page's, not invented:
//!
//! * `glPolygonOffset(factor, units)` sets the scale and units used to calculate
//!   depth values; both start at `0`, and both may be positive or negative.
//! * When `GL_POLYGON_OFFSET_FILL` is enabled, "each fragment's depth value will
//!   be offset after it is interpolated from the depth values of the appropriate
//!   vertices".
//! * "The value of the offset is `factor × DZ + r × units`, where `DZ` is a
//!   measurement of the change in depth relative to the screen area of the
//!   polygon, and `r` is the smallest value that is guaranteed to produce a
//!   resolvable offset for a given implementation."
//! * The offset "is added before the depth test is performed and before the value
//!   is written into the depth buffer."
//! * For a triangle, the maximum depth slope is
//!   `m = sqrt((∂zw/∂xw)² + (∂zw/∂yw)²)`, and the offset is `o = m·factor +
//!   r·units`.
//!
//! `r` is implementation-defined, so it is a parameter here rather than a
//! constant this module invents: the caller supplies the value that matches the
//! host depth format. For a 24-bit depth buffer the natural choice is
//! `2^-24`, and the tests use small powers of two so every assertion is exact in
//! `f32`.
//!
//! This module is pure state plus arithmetic. It owns no GL context and the
//! dispatch arm that would call it does not exist yet; that wiring is a patch
//! request recorded in the task log.

/// `GL_POLYGON_OFFSET_FILL`, the enable that turns the offset on for filled
/// polygons.
pub const GL_POLYGON_OFFSET_FILL: u32 = 0x8037;

/// `GL_POLYGON_OFFSET_FACTOR`, the `glGetFloatv` query for the scale factor.
pub const GL_POLYGON_OFFSET_FACTOR: u32 = 0x8038;

/// `GL_POLYGON_OFFSET_UNITS`, the `glGetFloatv` query for the units value.
pub const GL_POLYGON_OFFSET_UNITS: u32 = 0x2A00;

/// The polygon offset state of one GL context.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PolygonOffset {
    factor: f32,
    units: f32,
    fill_enabled: bool,
}

impl Default for PolygonOffset {
    fn default() -> Self {
        Self::new()
    }
}

impl PolygonOffset {
    /// Fresh state: `factor` and `units` both `0`, `GL_POLYGON_OFFSET_FILL`
    /// disabled. With those values the offset is zero anyway, so a context that
    /// never calls `glPolygonOffset` is unaffected even if the enable is turned
    /// on by a guest.
    pub fn new() -> Self {
        Self {
            factor: 0.0,
            units: 0.0,
            fill_enabled: false,
        }
    }

    /// `glPolygonOffset(factor, units)`. Any float is accepted: the ES2 command
    /// generates no error, and a negative value is meaningful (it pulls fragments
    /// towards the viewer).
    pub fn set(&mut self, factor: f32, units: f32) {
        self.factor = factor;
        self.units = units;
    }

    /// `glEnable(GL_POLYGON_OFFSET_FILL)` / `glDisable(GL_POLYGON_OFFSET_FILL)`.
    pub fn set_fill_enabled(&mut self, enabled: bool) {
        self.fill_enabled = enabled;
    }

    pub fn factor(&self) -> f32 {
        self.factor
    }

    pub fn units(&self) -> f32 {
        self.units
    }

    pub fn fill_enabled(&self) -> bool {
        self.fill_enabled
    }

    /// `glGetFloatv(GL_POLYGON_OFFSET_FACTOR)` and
    /// `glGetFloatv(GL_POLYGON_OFFSET_UNITS)`: the stored values, initial `0`.
    pub fn query(&self, pname: u32) -> Option<f32> {
        match pname {
            GL_POLYGON_OFFSET_FACTOR => Some(self.factor),
            GL_POLYGON_OFFSET_UNITS => Some(self.units),
            _ => None,
        }
    }

    /// The maximum depth slope of a triangle, `m = sqrt((∂zw/∂xw)² +
    /// (∂zw/∂yw)²)`, given the window-coordinate depth gradients. Zero gradient
    /// (a polygon parallel to the image plane) gives zero.
    pub fn maximum_depth_slope(dzdx: f32, dzdy: f32) -> f32 {
        dzdx.hypot(dzdy)
    }

    /// The offset value `o = m·factor + r·units` for a polygon with the given
    /// depth gradients, where `r` is the implementation's minimum resolvable
    /// difference. This is the offset regardless of the enable bit; see
    /// [`PolygonOffset::offset_for`] for the value a draw actually uses.
    pub fn offset_value(&self, dzdx: f32, dzdy: f32, r: f32) -> f32 {
        Self::maximum_depth_slope(dzdx, dzdy) * self.factor + r * self.units
    }

    /// The offset applied during rasterisation: zero unless
    /// `GL_POLYGON_OFFSET_FILL` is enabled.
    pub fn offset_for(&self, dzdx: f32, dzdy: f32, r: f32) -> f32 {
        if self.fill_enabled {
            self.offset_value(dzdx, dzdy, r)
        } else {
            0.0
        }
    }

    /// The fragment depth after the offset: `o` added to the interpolated depth
    /// "before the depth test is performed and before the value is written into
    /// the depth buffer". With the enable off, or with zero factor and units, the
    /// depth is unchanged.
    pub fn depth_with_offset(&self, depth: f32, dzdx: f32, dzdy: f32, r: f32) -> f32 {
        depth + self.offset_for(dzdx, dzdy, r)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A plausible `r` for a 24-bit depth buffer; exact in `f32`.
    const R24: f32 = 1.0 / 16_777_216.0;

    #[test]
    fn initial_state_is_zero_and_disabled() {
        let state = PolygonOffset::new();
        assert_eq!(state.factor(), 0.0);
        assert_eq!(state.units(), 0.0);
        assert!(!state.fill_enabled());
        // Zero factor and units means no offset even if the enable is on.
        let mut state = state;
        state.set_fill_enabled(true);
        assert_eq!(state.depth_with_offset(0.5, 0.6, 0.8, R24), 0.5);
    }

    #[test]
    fn glget_returns_the_stored_values() {
        let mut state = PolygonOffset::new();
        state.set(-1.5, 2.25);
        assert_eq!(state.query(GL_POLYGON_OFFSET_FACTOR), Some(-1.5));
        assert_eq!(state.query(GL_POLYGON_OFFSET_UNITS), Some(2.25));
        assert_eq!(state.query(0x0B71), None);
        assert_eq!(state.factor(), -1.5);
        assert_eq!(state.units(), 2.25);
    }

    #[test]
    fn maximum_depth_slope_is_the_hypotenuse_of_the_gradients() {
        // 3-4-5: exact in f32.
        assert_eq!(PolygonOffset::maximum_depth_slope(3.0, 4.0), 5.0);
        // A polygon parallel to the image plane has no slope.
        assert_eq!(PolygonOffset::maximum_depth_slope(0.0, 0.0), 0.0);
        // Either gradient alone contributes in full.
        assert_eq!(PolygonOffset::maximum_depth_slope(0.25, 0.0), 0.25);
        assert_eq!(PolygonOffset::maximum_depth_slope(0.0, 0.25), 0.25);
    }

    #[test]
    fn the_offset_is_slope_times_factor_plus_r_times_units() {
        let mut state = PolygonOffset::new();
        state.set(2.0, 4.0);
        state.set_fill_enabled(true);
        // m = 1 (0.6-0.8-1 triangle), so o = 1*2 + r*4.
        let expected = 2.0 + R24 * 4.0;
        assert_eq!(state.offset_value(0.6, 0.8, R24), expected);
        assert_eq!(state.offset_for(0.6, 0.8, R24), expected);
        // The offset lands on the depth before the depth test.
        assert_eq!(state.depth_with_offset(0.5, 0.6, 0.8, R24), 0.5 + expected);
    }

    #[test]
    fn a_flat_polygon_gets_only_the_constant_offset() {
        let mut state = PolygonOffset::new();
        state.set(8.0, 4.0);
        state.set_fill_enabled(true);
        // Zero slope: only the r*units term survives, so factor has no effect.
        assert_eq!(state.offset_for(0.0, 0.0, R24), R24 * 4.0);
    }

    #[test]
    fn negative_values_pull_fragments_towards_the_viewer() {
        let mut state = PolygonOffset::new();
        state.set(-1.0, -1.0);
        state.set_fill_enabled(true);
        let offset = state.offset_for(1.0, 0.0, R24);
        assert!(offset < 0.0);
        assert_eq!(offset, -1.0 - R24);
        // And a negative offset really does reduce depth, which is what makes a
        // coplanar decal win the depth test.
        assert!(state.depth_with_offset(0.25, 1.0, 0.0, R24) < 0.25);
    }

    #[test]
    fn with_the_enable_off_the_offset_is_zero_but_the_state_is_kept() {
        let mut state = PolygonOffset::new();
        state.set(2.0, 4.0);
        assert!(!state.fill_enabled());
        assert_eq!(state.offset_for(0.6, 0.8, R24), 0.0);
        assert_eq!(state.depth_with_offset(0.5, 0.6, 0.8, R24), 0.5);
        // Enabling it later uses the values that were already set.
        state.set_fill_enabled(true);
        assert_eq!(state.offset_for(0.6, 0.8, R24), 2.0 + R24 * 4.0);
        // Disabling again drops the offset without clearing the values.
        state.set_fill_enabled(false);
        assert_eq!(state.offset_for(0.6, 0.8, R24), 0.0);
        assert_eq!(state.query(GL_POLYGON_OFFSET_FACTOR), Some(2.0));
    }

    #[test]
    fn enabling_the_fill_offset_does_not_touch_the_other_offsets() {
        // ES2 has only POLYGON_OFFSET_FILL; the GL_LINE/GL_POINT enables are not
        // part of the ES2 API, so a guest cannot turn them on.
        let mut state = PolygonOffset::new();
        state.set(1.0, 1.0);
        state.set_fill_enabled(true);
        assert_eq!(state.offset_for(1.0, 0.0, R24), 1.0 + R24);
    }
}
