//! `UIView` frame / bounds / center / transform geometry, with the documented
//! relationships between them.
//!
//! The rules encoded here are Apple's, not invented:
//!
//! * `bounds` "describes the view's location and size in its own coordinate
//!   system"; changing its size "grows or shrinks the view relative to its
//!   center point" and "also changes the size of the rectangle in the `frame`
//!   property to match".
//! * `frame` "describes the view's location and size in its superview's
//!   coordinate system"; setting it "changes the point specified by the
//!   `center` property and changes the size in the `bounds` rectangle
//!   accordingly".
//! * `center` is "always valid, even when scaling or rotation factors are
//!   applied to the view's transform", and setting it "updates the origin of the
//!   rectangle in the `frame` property appropriately".
//! * `transform` is "applied to the view, relative to the center of its
//!   bounds"; when it is not the identity transform, `frame` is "undefined and
//!   should be ignored".
//! * `init(frame:)` "uses the frame rectangle to set the `center` and `bounds`
//!   properties accordingly".
//!
//! The model stores `bounds`, `center` and `transform` — the three properties
//! UIKit documents as valid under a transform — and derives `frame` from them.
//! A `set_frame` under a non-identity transform is documented as undefined, so
//! it applies the request to `center` and `bounds.size`, keeps the transform,
//! and reports a notice for the caller to log instead of silently pretending
//! the frame round-trips.

#![allow(dead_code)]

use std::fmt;

/// `CGPoint` as `CGFloat` (f64 on arm64).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CgPoint {
    pub x: f64,
    pub y: f64,
}

impl CgPoint {
    pub const fn new(x: f64, y: f64) -> Self {
        Self { x, y }
    }
}

/// `CGSize`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CgSize {
    pub width: f64,
    pub height: f64,
}

impl CgSize {
    pub const fn new(width: f64, height: f64) -> Self {
        Self { width, height }
    }
}

/// `CGRect`: origin plus size, matching UIKit's field order.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CgRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl CgRect {
    pub const ZERO: CgRect = CgRect {
        x: 0.0,
        y: 0.0,
        width: 0.0,
        height: 0.0,
    };

    pub const fn new(x: f64, y: f64, width: f64, height: f64) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    pub fn size(&self) -> CgSize {
        CgSize::new(self.width, self.height)
    }

    pub fn center(&self) -> CgPoint {
        CgPoint::new(self.x + self.width / 2.0, self.y + self.height / 2.0)
    }

    /// A rect of `size` centred on `center`, which is how `frame` is laid out
    /// from the view's centre and bounds size.
    pub fn centered(center: CgPoint, size: CgSize) -> Self {
        Self::new(
            center.x - size.width / 2.0,
            center.y - size.height / 2.0,
            size.width,
            size.height,
        )
    }
}

impl fmt::Display for CgRect {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{{{}, {}}} {{{}, {}}}",
            self.x, self.y, self.width, self.height
        )
    }
}

/// `CGAffineTransform`: the six coefficients UIKit stores, in Apple's order
/// (`a b c d tx ty`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CgAffineTransform {
    pub a: f64,
    pub b: f64,
    pub c: f64,
    pub d: f64,
    pub tx: f64,
    pub ty: f64,
}

impl Default for CgAffineTransform {
    fn default() -> Self {
        Self::IDENTITY
    }
}

impl CgAffineTransform {
    pub const IDENTITY: CgAffineTransform = CgAffineTransform {
        a: 1.0,
        b: 0.0,
        c: 0.0,
        d: 1.0,
        tx: 0.0,
        ty: 0.0,
    };

    pub const fn new(a: f64, b: f64, c: f64, d: f64, tx: f64, ty: f64) -> Self {
        Self { a, b, c, d, tx, ty }
    }

    pub fn is_identity(&self) -> bool {
        *self == Self::IDENTITY
    }

    pub const fn scale(sx: f64, sy: f64) -> Self {
        Self::new(sx, 0.0, 0.0, sy, 0.0, 0.0)
    }

    /// Counter-clockwise rotation, as `CGAffineTransformMakeRotation` defines it
    /// in a y-up coordinate space; UIKit's y-down screen space makes it appear
    /// clockwise, which is Apple's documented behaviour.
    pub fn rotation(radians: f64) -> Self {
        let (sin, cos) = radians.sin_cos();
        Self::new(cos, sin, -sin, cos, 0.0, 0.0)
    }

    pub const fn translation(tx: f64, ty: f64) -> Self {
        Self::new(1.0, 0.0, 0.0, 1.0, tx, ty)
    }

    /// Apply to a point: `x' = a*x + c*y + tx`, `y' = b*x + d*y + ty`.
    pub fn apply(&self, p: CgPoint) -> CgPoint {
        CgPoint::new(
            self.a * p.x + self.c * p.y + self.tx,
            self.b * p.x + self.d * p.y + self.ty,
        )
    }

    /// The four corners of `rect` under this transform, as they map in the
    /// superview's coordinate system.
    pub fn corners(&self, rect: CgRect) -> [CgPoint; 4] {
        [
            self.apply(CgPoint::new(rect.x, rect.y)),
            self.apply(CgPoint::new(rect.x + rect.width, rect.y)),
            self.apply(CgPoint::new(rect.x + rect.width, rect.y + rect.height)),
            self.apply(CgPoint::new(rect.x, rect.y + rect.height)),
        ]
    }

    /// The determinant `a*d - b*c`. Zero means the transform collapses the plane
    /// onto a line or point and has no inverse.
    pub fn determinant(&self) -> f64 {
        self.a * self.d - self.b * self.c
    }

    /// `CGAffineTransformInvert`: the transform that undoes this one, or `None`
    /// when no inverse exists.
    ///
    /// Diverges from Apple in the failure case on purpose. `CGAffineTransformInvert`
    /// returns the input transform unchanged when it cannot invert it (and logs a
    /// "singular matrix" error), which silently turns "no answer" into "here is the
    /// forward transform". Reporting `None` makes the caller handle it. The
    /// invertibility test follows Foundation's documented rule for `inverted()`:
    /// a determinant too small to represent its own reciprocal is not usable, which
    /// here means zero, non-finite, or below `f64::MIN_POSITIVE` (subnormal, whose
    /// reciprocal overflows to infinity).
    pub fn inverse(&self) -> Option<Self> {
        let det = self.determinant();
        if !det.is_finite() || det == 0.0 || det.abs() < f64::MIN_POSITIVE {
            return None;
        }
        let inv = 1.0 / det;
        Some(Self::new(
            self.d * inv,
            -self.b * inv,
            -self.c * inv,
            self.a * inv,
            (self.c * self.ty - self.d * self.tx) * inv,
            (self.b * self.tx - self.a * self.ty) * inv,
        ))
    }

    /// Composition: the transform that applies `self` first and `next` second.
    ///
    /// Named for the order rather than mirroring `CGAffineTransformConcat`, whose
    /// argument order is the classic source of "my view moved the wrong way" bugs:
    /// there is no way to read this name and get the order backwards.
    pub fn then(&self, next: &Self) -> Self {
        Self::new(
            next.a * self.a + next.c * self.b,
            next.b * self.a + next.d * self.b,
            next.a * self.c + next.c * self.d,
            next.b * self.c + next.d * self.d,
            next.a * self.tx + next.c * self.ty + next.tx,
            next.b * self.tx + next.d * self.ty + next.ty,
        )
    }

    /// Axis-aligned bounding box of `rect` after this transform: what `frame`
    /// reports for a transformed view.
    pub fn bounding_box(&self, rect: CgRect) -> CgRect {
        let corners = self.corners(rect);
        let min_x = corners.iter().map(|p| p.x).fold(f64::INFINITY, f64::min);
        let max_x = corners
            .iter()
            .map(|p| p.x)
            .fold(f64::NEG_INFINITY, f64::max);
        let min_y = corners.iter().map(|p| p.y).fold(f64::INFINITY, f64::min);
        let max_y = corners
            .iter()
            .map(|p| p.y)
            .fold(f64::NEG_INFINITY, f64::max);
        CgRect::new(min_x, min_y, max_x - min_x, max_y - min_y)
    }
}

/// Why a `set_frame` could not be honoured exactly.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameNotice {
    /// `frame` is undefined while `transform` is not the identity, so only
    /// `center` and `bounds.size` were updated; the transform was kept.
    UndefinedUnderTransform,
    /// A non-finite or negative-size rectangle was refused outright.
    Rejected,
}

impl FrameNotice {
    /// Log line for the caller, following the `[<Framework>:<topic>]` convention.
    pub fn log_line(self, frame: CgRect) -> &'static str {
        match self {
            FrameNotice::UndefinedUnderTransform => {
                let _ = frame;
                "[UIView:frame] setFrame with non-identity transform is undefined; applied to center and bounds.size, transform kept"
            }
            FrameNotice::Rejected => {
                "[UIView:frame] setFrame rejected: rectangle is not finite or has a negative size"
            }
        }
    }
}

/// A view's geometry: the three transform-safe properties plus the derived
/// `frame` rectangle.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ViewGeometry {
    bounds: CgRect,
    center: CgPoint,
    transform: CgAffineTransform,
}

impl Default for ViewGeometry {
    fn default() -> Self {
        Self::new(CgRect::ZERO)
    }
}

impl ViewGeometry {
    /// `-[UIView initWithFrame:]`: "uses the frame rectangle to set the `center`
    /// and `bounds` properties accordingly", so bounds origin is zero.
    pub fn new(frame: CgRect) -> Self {
        Self {
            bounds: CgRect::new(0.0, 0.0, frame.width, frame.height),
            center: frame.center(),
            transform: CgAffineTransform::IDENTITY,
        }
    }

    /// The `frame` rectangle in the superview's coordinate system. For a
    /// transformed view this is the axis-aligned bounding box of the transformed
    /// bounds, which Apple documents as undefined and callers should ignore.
    pub fn frame(&self) -> CgRect {
        if self.transform.is_identity() {
            return CgRect::centered(self.center, self.bounds.size());
        }
        // The transform is relative to the centre of the bounds, so map the
        // bounds rect about its own centre and re-centre the bounding box on
        // `center`.
        let local = self.bounds;
        let local_center = local.center();
        let relative = CgRect::new(
            local.x - local_center.x,
            local.y - local_center.y,
            local.width,
            local.height,
        );
        let boxed = self.transform.bounding_box(relative);
        CgRect::new(
            self.center.x + boxed.x,
            self.center.y + boxed.y,
            boxed.width,
            boxed.height,
        )
    }

    pub fn bounds(&self) -> CgRect {
        self.bounds
    }

    pub fn center(&self) -> CgPoint {
        self.center
    }

    pub fn transform(&self) -> CgAffineTransform {
        self.transform
    }

    /// Setting `frame` changes `center` and `bounds.size`; `bounds.origin` is
    /// the view's own scroll offset and is preserved.
    pub fn set_frame(&mut self, frame: CgRect) -> Option<FrameNotice> {
        if !valid_rect(frame) {
            return Some(FrameNotice::Rejected);
        }
        self.bounds.width = frame.width;
        self.bounds.height = frame.height;
        self.center = frame.center();
        if self.transform.is_identity() {
            None
        } else {
            Some(FrameNotice::UndefinedUnderTransform)
        }
    }

    /// Setting `bounds` changes the view's own coordinate system. A size change
    /// resizes the view about its centre, so `frame` size follows while `center`
    /// stays put; an origin change moves content without moving the view.
    pub fn set_bounds(&mut self, bounds: CgRect) -> Option<FrameNotice> {
        if !valid_rect(bounds) {
            return Some(FrameNotice::Rejected);
        }
        self.bounds = bounds;
        if self.transform.is_identity() {
            None
        } else {
            Some(FrameNotice::UndefinedUnderTransform)
        }
    }

    /// Setting `center` moves the view and is valid under any transform.
    pub fn set_center(&mut self, center: CgPoint) -> Option<FrameNotice> {
        if !center.x.is_finite() || !center.y.is_finite() {
            return Some(FrameNotice::Rejected);
        }
        self.center = center;
        None
    }

    /// Setting `transform` keeps `center`; `frame` becomes undefined unless the
    /// new transform is the identity.
    pub fn set_transform(&mut self, transform: CgAffineTransform) -> Option<FrameNotice> {
        let finite = [
            transform.a,
            transform.b,
            transform.c,
            transform.d,
            transform.tx,
            transform.ty,
        ]
        .iter()
        .all(|v| v.is_finite());
        if !finite {
            return Some(FrameNotice::Rejected);
        }
        self.transform = transform;
        if transform.is_identity() {
            None
        } else {
            Some(FrameNotice::UndefinedUnderTransform)
        }
    }

    /// The point in the superview's coordinate system for a point in this view's
    /// bounds coordinate system, including the transform about the bounds centre.
    pub fn convert_point_to_superview(&self, point: CgPoint) -> CgPoint {
        let bounds_center = self.bounds.center();
        let relative = CgPoint::new(point.x - bounds_center.x, point.y - bounds_center.y);
        let mapped = self.transform.apply(relative);
        CgPoint::new(self.center.x + mapped.x, self.center.y + mapped.y)
    }

    /// The inverse of [`convert_point_to_superview`]: a point in the superview's
    /// coordinate system mapped into this view's bounds coordinate system.
    ///
    /// `None` when the transform has no inverse, which is the only case where the
    /// mapping is not a bijection and a point has no preimage to report.
    pub fn convert_point_from_superview(&self, point: CgPoint) -> Option<CgPoint> {
        let inverse = self.transform.inverse()?;
        let bounds_center = self.bounds.center();
        let relative = CgPoint::new(point.x - self.center.x, point.y - self.center.y);
        let mapped = inverse.apply(relative);
        Some(CgPoint::new(
            bounds_center.x + mapped.x,
            bounds_center.y + mapped.y,
        ))
    }
}

fn valid_rect(rect: CgRect) -> bool {
    [rect.x, rect.y, rect.width, rect.height]
        .iter()
        .all(|v| v.is_finite())
        && rect.width >= 0.0
        && rect.height >= 0.0
}

#[cfg(test)]
mod tests {
    use super::*;

    const EPS: f64 = 1e-9;

    fn close(a: CgRect, b: CgRect) -> bool {
        (a.x - b.x).abs() < EPS
            && (a.y - b.y).abs() < EPS
            && (a.width - b.width).abs() < EPS
            && (a.height - b.height).abs() < EPS
    }

    #[test]
    fn init_with_frame_sets_center_and_zero_origin_bounds() {
        let g = ViewGeometry::new(CgRect::new(10.0, 20.0, 100.0, 50.0));
        assert_eq!(g.bounds(), CgRect::new(0.0, 0.0, 100.0, 50.0));
        assert_eq!(g.center(), CgPoint::new(60.0, 45.0));
        assert!(close(g.frame(), CgRect::new(10.0, 20.0, 100.0, 50.0)));
    }

    #[test]
    fn setting_frame_updates_center_and_bounds_size_but_keeps_bounds_origin() {
        let mut g = ViewGeometry::new(CgRect::new(0.0, 0.0, 100.0, 100.0));
        // A scroll offset lives in bounds.origin and must survive frame changes.
        g.set_bounds(CgRect::new(20.0, 30.0, 100.0, 100.0));
        assert_eq!(g.set_frame(CgRect::new(5.0, 6.0, 40.0, 20.0)), None);
        assert_eq!(g.bounds(), CgRect::new(20.0, 30.0, 40.0, 20.0));
        assert_eq!(g.center(), CgPoint::new(25.0, 16.0));
        assert!(close(g.frame(), CgRect::new(5.0, 6.0, 40.0, 20.0)));
    }

    #[test]
    fn setting_bounds_size_resizes_about_the_center_and_moves_the_frame_origin() {
        let mut g = ViewGeometry::new(CgRect::new(100.0, 100.0, 100.0, 100.0));
        let center = g.center();
        g.set_bounds(CgRect::new(0.0, 0.0, 40.0, 60.0));
        assert_eq!(
            g.center(),
            center,
            "a bounds size change must keep the centre"
        );
        // Half of the shrink happens on each side.
        assert!(close(g.frame(), CgRect::new(130.0, 120.0, 40.0, 60.0)));
    }

    #[test]
    fn setting_bounds_origin_scrolls_content_without_moving_the_frame() {
        let mut g = ViewGeometry::new(CgRect::new(10.0, 20.0, 100.0, 50.0));
        let before = g.frame();
        g.set_bounds(CgRect::new(-30.0, 12.0, 100.0, 50.0));
        assert!(close(g.frame(), before));
        assert_eq!(g.bounds().x, -30.0);
        assert_eq!(g.bounds().y, 12.0);
    }

    #[test]
    fn setting_center_moves_only_the_frame_origin() {
        let mut g = ViewGeometry::new(CgRect::new(10.0, 20.0, 100.0, 50.0));
        let bounds = g.bounds();
        g.set_center(CgPoint::new(0.0, 0.0));
        assert!(close(g.frame(), CgRect::new(-50.0, -25.0, 100.0, 50.0)));
        assert_eq!(g.bounds(), bounds);
    }

    #[test]
    fn rotation_reports_the_transformed_bounding_box_and_keeps_center() {
        let mut g = ViewGeometry::new(CgRect::new(0.0, 0.0, 100.0, 50.0));
        let center = g.center();
        assert_eq!(
            g.set_transform(CgAffineTransform::rotation(std::f64::consts::FRAC_PI_2)),
            Some(FrameNotice::UndefinedUnderTransform)
        );
        assert_eq!(g.center(), center);
        let f = g.frame();
        // A quarter turn swaps the axes; the bounding box is 50 x 100.
        assert!((f.width - 50.0).abs() < EPS, "width {}", f.width);
        assert!((f.height - 100.0).abs() < EPS, "height {}", f.height);
        assert!((f.center().x - center.x).abs() < EPS);
        assert!((f.center().y - center.y).abs() < EPS);
    }

    #[test]
    fn non_identity_set_frame_reports_undefined_and_still_positions_the_view() {
        let mut g = ViewGeometry::new(CgRect::new(0.0, 0.0, 10.0, 10.0));
        let t = CgAffineTransform::scale(2.0, 2.0);
        g.set_transform(t);
        let notice = g
            .set_frame(CgRect::new(40.0, 60.0, 20.0, 20.0))
            .expect("undefined under transform");
        assert_eq!(notice, FrameNotice::UndefinedUnderTransform);
        assert!(notice
            .log_line(CgRect::ZERO)
            .contains("non-identity transform"));
        // Center and bounds.size follow the request; the transform survives.
        assert_eq!(g.center(), CgPoint::new(50.0, 70.0));
        assert_eq!(g.bounds().size(), CgSize::new(20.0, 20.0));
        assert_eq!(g.transform(), t);
        // The derived frame is the scaled bounding box, not the requested rect.
        let f = g.frame();
        assert!((f.width - 40.0).abs() < EPS && (f.height - 40.0).abs() < EPS);
    }

    #[test]
    fn invalid_rectangles_and_points_are_rejected_without_mutating_state() {
        let mut g = ViewGeometry::new(CgRect::new(0.0, 0.0, 10.0, 10.0));
        let before = g;
        assert_eq!(
            g.set_frame(CgRect::new(0.0, 0.0, -5.0, 10.0)),
            Some(FrameNotice::Rejected)
        );
        assert_eq!(
            g.set_bounds(CgRect::new(f64::NAN, 0.0, 1.0, 1.0)),
            Some(FrameNotice::Rejected)
        );
        assert_eq!(
            g.set_center(CgPoint::new(f64::INFINITY, 0.0)),
            Some(FrameNotice::Rejected)
        );
        assert_eq!(g, before);
    }

    #[test]
    fn point_conversion_follows_center_and_transform() {
        let mut g = ViewGeometry::new(CgRect::new(10.0, 20.0, 100.0, 50.0));
        // The bounds centre maps to the view's own centre.
        assert_eq!(
            g.convert_point_to_superview(CgPoint::new(50.0, 25.0)),
            CgPoint::new(60.0, 45.0)
        );
        g.set_transform(CgAffineTransform::rotation(std::f64::consts::PI));
        // A half turn maps the bounds centre onto itself.
        let p = g.convert_point_to_superview(CgPoint::new(50.0, 25.0));
        assert!((p.x - 60.0).abs() < EPS && (p.y - 45.0).abs() < EPS);
    }
    fn close_scalar(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    fn assert_point_close(got: CgPoint, want: CgPoint) {
        assert!(
            close_scalar(got.x, want.x) && close_scalar(got.y, want.y),
            "got ({}, {}), want ({}, {})",
            got.x,
            got.y,
            want.x,
            want.y
        );
    }

    #[test]
    fn inverse_undoes_each_transform() {
        let transforms = [
            CgAffineTransform::IDENTITY,
            CgAffineTransform::translation(30.0, -12.0),
            CgAffineTransform::scale(2.0, 0.5),
            CgAffineTransform::rotation(0.7),
            CgAffineTransform::rotation(1.1)
                .then(&CgAffineTransform::scale(3.0, 3.0))
                .then(&CgAffineTransform::translation(-4.0, 9.0)),
        ];
        let points = [
            CgPoint::new(0.0, 0.0),
            CgPoint::new(1.0, -1.0),
            CgPoint::new(-17.5, 42.25),
        ];
        for t in transforms.iter() {
            let inv = t.inverse().expect("these transforms are invertible");
            for p in points.iter() {
                // Forward then back returns the original point.
                assert_point_close(inv.apply(t.apply(*p)), *p);
                assert_point_close(t.apply(inv.apply(*p)), *p);
            }
            // The composition in either order is the identity. Compared coefficient by
            // coefficient rather than with is_identity, which is an exact comparison and
            // cannot hold after a floating-point inversion.
            for composed in [t.then(&inv), inv.then(t)] {
                assert!(close_scalar(composed.a, 1.0) && close_scalar(composed.d, 1.0));
                assert!(close_scalar(composed.b, 0.0) && close_scalar(composed.c, 0.0));
                assert!(close_scalar(composed.tx, 0.0) && close_scalar(composed.ty, 0.0));
            }
        }
    }

    #[test]
    fn a_transform_that_collapses_the_plane_has_no_inverse() {
        // Zero determinant: every point lands on a line.
        assert!(CgAffineTransform::scale(0.0, 1.0).inverse().is_none());
        assert_eq!(CgAffineTransform::scale(0.0, 1.0).determinant(), 0.0);
        // A small but representable determinant still inverts: refusing it would
        // reject ordinary sub-unit scales that a guest can legitimately set.
        let small = CgAffineTransform::scale(1e-20, 1.0);
        let small_inv = small
            .inverse()
            .expect("1e-20 has a representable reciprocal");
        assert!(close_scalar(
            small_inv.apply(small.apply(CgPoint::new(3.0, 4.0))).x,
            3.0
        ));
        // A determinant that underflows to zero has no inverse at all.
        let underflow = CgAffineTransform::scale(1e-200, 1e-200);
        assert_eq!(underflow.determinant(), 0.0);
        assert!(underflow.inverse().is_none());
        // Non-finite coefficients have no usable inverse either.
        assert!(CgAffineTransform::new(f64::NAN, 0.0, 0.0, 1.0, 0.0, 0.0)
            .inverse()
            .is_none());
    }

    #[test]
    fn then_applies_self_before_next() {
        let scale = CgAffineTransform::scale(2.0, 3.0);
        let translate = CgAffineTransform::translation(10.0, -5.0);
        let rotate = CgAffineTransform::rotation(0.4);
        let points = [
            CgPoint::new(0.0, 0.0),
            CgPoint::new(1.0, 2.0),
            CgPoint::new(-3.5, 0.25),
        ];
        for p in points.iter() {
            // Scaling first then translating is not the same as the reverse, and the
            // composed transform must match the sequential application exactly.
            assert_point_close(
                scale.then(&translate).apply(*p),
                translate.apply(scale.apply(*p)),
            );
            assert_point_close(rotate.then(&scale).apply(*p), scale.apply(rotate.apply(*p)));
        }
        // Associativity: (a then b) then c == a then (b then c).
        let abc = scale.then(&translate).then(&rotate);
        let a_bc = scale.then(&translate.then(&rotate));
        for p in points.iter() {
            assert_point_close(abc.apply(*p), a_bc.apply(*p));
        }
        // The identity is neutral on both sides.
        assert!(CgAffineTransform::IDENTITY.then(&scale).is_identity() == scale.is_identity());
        assert_point_close(
            CgAffineTransform::IDENTITY.then(&scale).apply(points[1]),
            scale.apply(points[1]),
        );
        assert_point_close(
            scale.then(&CgAffineTransform::IDENTITY).apply(points[1]),
            scale.apply(points[1]),
        );
    }

    #[test]
    fn superview_conversion_round_trips_and_matches_the_frame_formula() {
        // With an identity transform the mapping must equal the first-principles
        // formula: superview = frame origin + (point - bounds origin).
        let mut view = ViewGeometry::new(CgRect::new(10.0, 20.0, 100.0, 50.0));
        // No notice on success: the Option is None, not Some(notice).
        assert!(view
            .set_bounds(CgRect::new(5.0, 7.0, 100.0, 50.0))
            .is_none());
        let frame = view.frame();
        for &(x, y) in &[(0.0, 0.0), (5.0, 7.0), (33.0, -2.0)] {
            let p = CgPoint::new(x, y);
            let got = view.convert_point_to_superview(p);
            let want = CgPoint::new(frame.x + x - 5.0, frame.y + y - 7.0);
            assert_point_close(got, want);
            // And back again.
            let back = view
                .convert_point_from_superview(got)
                .expect("identity transform is invertible");
            assert_point_close(back, p);
        }
    }

    #[test]
    fn superview_conversion_round_trips_under_a_rotated_transform() {
        let mut view = ViewGeometry::new(CgRect::new(0.0, 0.0, 40.0, 20.0));
        view.set_transform(CgAffineTransform::rotation(0.9))
            .expect("finite transform");
        for &(x, y) in &[(0.0, 0.0), (40.0, 0.0), (20.0, 10.0), (-3.0, 8.5)] {
            let p = CgPoint::new(x, y);
            let there = view.convert_point_to_superview(p);
            let back = view
                .convert_point_from_superview(there)
                .expect("rotation is invertible");
            assert_point_close(back, p);
        }
        // The inverse conversion is not the same function as the forward one: under a
        // rotation the two differ, so a copy-paste of the forward path cannot pass.
        let p = CgPoint::new(40.0, 0.0);
        let there = view.convert_point_to_superview(p);
        assert!(!close_scalar(there.x, p.x) || !close_scalar(there.y, p.y));
    }

    #[test]
    fn a_singular_transform_cannot_map_a_point_back() {
        let mut view = ViewGeometry::new(CgRect::new(0.0, 0.0, 40.0, 20.0));
        view.set_transform(CgAffineTransform::scale(0.0, 1.0))
            .expect("finite transform");
        // Forward is defined (everything lands on a line) but there is no unique
        // preimage, so the reverse conversion reports None instead of guessing.
        assert!(view
            .convert_point_from_superview(CgPoint::new(0.0, 5.0))
            .is_none());
    }
}
