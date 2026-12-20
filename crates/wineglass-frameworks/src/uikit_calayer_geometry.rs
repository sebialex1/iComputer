//! CALayer geometry: bounds, position, anchorPoint and the derived frame.
//!
//! `CALayer` geometry is a small, fully documented model: `frame` is derived
//! from `bounds`, `position`, `anchorPoint` and `transform`, and setting one
//! adjusts the others. The guest runtime previously kept no layer geometry at
//! all (`view.layer` handed back an object that only carried a corner radius),
//! so a guest that laid out layers saw zeros. This module keeps the geometry
//! per layer and answers the documented derivations.
//!
//! Scope: identity `transform` only. `CATransform3D` values are not stored, so a
//! layer with a non-identity transform would be reported as an axis-aligned
//! box; nothing here observes the transform yet, and that gap is logged rather
//! than guessed. Geometry is stored and queryable but is not yet applied when
//! the scene is built, so rendering is unchanged — see Blockers in the log.

// ---- standalone-core-begin ----
// Everything between the markers depends on nothing from the crate; a harness
// compiles this region on its own to run the unit tests below.

use std::collections::HashMap;

/// The default `anchorPoint`, in unit coordinates.
pub const DEFAULT_ANCHOR: Point = Point { x: 0.5, y: 0.5 };

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Point {
    pub x: f64,
    pub y: f64,
}

impl Point {
    pub const ZERO: Point = Point { x: 0.0, y: 0.0 };

    pub fn new(x: f64, y: f64) -> Self {
        Self { x, y }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl Rect {
    pub const ZERO: Rect = Rect {
        x: 0.0,
        y: 0.0,
        width: 0.0,
        height: 0.0,
    };

    pub fn new(x: f64, y: f64, width: f64, height: f64) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }
}

/// The geometry of one layer. `bounds.origin` is the layer's own content
/// offset and, as documented, does not move the frame.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LayerGeometry {
    bounds: Rect,
    position: Point,
    anchor: Point,
}

impl Default for LayerGeometry {
    fn default() -> Self {
        Self {
            bounds: Rect::ZERO,
            position: Point::ZERO,
            anchor: DEFAULT_ANCHOR,
        }
    }
}

impl LayerGeometry {
    pub fn bounds(&self) -> Rect {
        self.bounds
    }

    /// `-setBounds:`: the given rect replaces the bounds, origin included. The
    /// frame keeps `position` where it is, so its origin moves by
    /// `anchorPoint * change in size`.
    pub fn set_bounds(&mut self, bounds: Rect) {
        self.bounds = bounds;
    }

    pub fn position(&self) -> Point {
        self.position
    }

    /// `-setPosition:`: where the anchor point sits in the superlayer. Moving it
    /// translates the frame by the same delta and leaves bounds alone.
    pub fn set_position(&mut self, position: Point) {
        self.position = position;
    }

    pub fn anchor_point(&self) -> Point {
        self.anchor
    }

    /// `-setAnchorPoint:`: a unit-space point. Changing it with `position` fixed
    /// moves the frame, which is the documented behaviour.
    pub fn set_anchor_point(&mut self, anchor: Point) {
        self.anchor = anchor;
    }

    /// `-frame`, for an identity transform: the bounds' size placed so that
    /// `anchorPoint * size` lands on `position`.
    pub fn frame(&self) -> Rect {
        Rect {
            x: self.position.x - self.anchor.x * self.bounds.width,
            y: self.position.y - self.anchor.y * self.bounds.height,
            width: self.bounds.width,
            height: self.bounds.height,
        }
    }

    /// `-setFrame:`: sets the bounds' size (the bounds origin, the layer's
    /// content offset, is untouched) and moves `position` so the anchor lands
    /// at `frame.origin + anchorPoint * size`.
    pub fn set_frame(&mut self, frame: Rect) {
        self.bounds.width = frame.width;
        self.bounds.height = frame.height;
        self.position = Point {
            x: frame.x + self.anchor.x * frame.width,
            y: frame.y + self.anchor.y * frame.height,
        };
    }
}

/// Geometry per layer object id.
#[derive(Default)]
pub struct Registry {
    layers: HashMap<u64, LayerGeometry>,
}

impl Registry {
    /// Geometry for a layer, created with the documented defaults on first
    /// access.
    pub fn layer(&mut self, id: u64) -> Option<&mut LayerGeometry> {
        if id == 0 {
            return None;
        }
        Some(self.layers.entry(id).or_default())
    }

    pub fn get(&self, id: u64) -> Option<&LayerGeometry> {
        self.layers.get(&id)
    }

    pub fn len(&self) -> usize {
        self.layers.len()
    }

    pub fn clear(&mut self) {
        self.layers.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    fn assert_rect(actual: Rect, expected: Rect) {
        assert!(
            close(actual.x, expected.x)
                && close(actual.y, expected.y)
                && close(actual.width, expected.width)
                && close(actual.height, expected.height),
            "{actual:?} != {expected:?}"
        );
    }

    #[test]
    fn defaults_are_zero_bounds_zero_position_and_centred_anchor() {
        let g = LayerGeometry::default();
        assert_rect(g.bounds(), Rect::ZERO);
        assert_eq!(g.position(), Point::ZERO);
        assert_eq!(g.anchor_point(), Point::new(0.5, 0.5));
        assert_rect(g.frame(), Rect::ZERO);
    }

    #[test]
    fn setting_bounds_size_keeps_position_and_shifts_the_frame_by_the_anchor() {
        let mut g = LayerGeometry::default();
        g.set_position(Point::new(100.0, 100.0));
        g.set_bounds(Rect::new(0.0, 0.0, 40.0, 20.0));
        // Centred anchor: the frame straddles the position.
        assert_rect(g.frame(), Rect::new(80.0, 90.0, 40.0, 20.0));
        assert_eq!(g.position(), Point::new(100.0, 100.0));
    }

    #[test]
    fn bounds_origin_is_a_content_offset_and_does_not_move_the_frame() {
        let mut g = LayerGeometry::default();
        g.set_position(Point::new(50.0, 60.0));
        g.set_bounds(Rect::new(0.0, 0.0, 20.0, 10.0));
        let before = g.frame();
        g.set_bounds(Rect::new(7.0, 9.0, 20.0, 10.0));
        assert_rect(g.frame(), before);
        assert_eq!(g.bounds().x, 7.0, "the offset is still stored");
    }

    #[test]
    fn setting_position_translates_the_frame_without_touching_bounds() {
        let mut g = LayerGeometry::default();
        g.set_anchor_point(Point::ZERO);
        g.set_bounds(Rect::new(0.0, 0.0, 30.0, 15.0));
        g.set_position(Point::new(10.0, 20.0));
        assert_rect(g.frame(), Rect::new(10.0, 20.0, 30.0, 15.0));
        g.set_position(Point::new(12.0, 26.0));
        assert_rect(g.frame(), Rect::new(12.0, 26.0, 30.0, 15.0));
        assert_eq!(g.bounds(), Rect::new(0.0, 0.0, 30.0, 15.0));
    }

    #[test]
    fn changing_the_anchor_with_a_fixed_position_moves_the_frame() {
        let mut g = LayerGeometry::default();
        g.set_bounds(Rect::new(0.0, 0.0, 40.0, 40.0));
        g.set_position(Point::new(100.0, 100.0));
        assert_rect(g.frame(), Rect::new(80.0, 80.0, 40.0, 40.0));
        g.set_anchor_point(Point::ZERO);
        assert_rect(g.frame(), Rect::new(100.0, 100.0, 40.0, 40.0));
        assert_eq!(g.position(), Point::new(100.0, 100.0), "position is fixed");
    }

    #[test]
    fn setting_the_frame_sets_size_and_derives_position_from_the_anchor() {
        let mut g = LayerGeometry::default();
        g.set_frame(Rect::new(10.0, 20.0, 60.0, 40.0));
        assert_eq!(g.position(), Point::new(40.0, 40.0), "origin + anchor*size");
        assert_eq!(g.bounds().width, 60.0);
        assert_eq!(g.bounds().height, 40.0);
        assert_rect(g.frame(), Rect::new(10.0, 20.0, 60.0, 40.0));
        // A corner anchor puts the position at the frame origin.
        g.set_anchor_point(Point::ZERO);
        g.set_frame(Rect::new(5.0, 6.0, 7.0, 8.0));
        assert_eq!(g.position(), Point::new(5.0, 6.0));
        assert_rect(g.frame(), Rect::new(5.0, 6.0, 7.0, 8.0));
    }

    #[test]
    fn set_frame_keeps_the_bounds_origin_content_offset() {
        let mut g = LayerGeometry::default();
        g.set_bounds(Rect::new(3.0, 4.0, 10.0, 10.0));
        g.set_frame(Rect::new(0.0, 0.0, 20.0, 30.0));
        assert_eq!(g.bounds().x, 3.0);
        assert_eq!(g.bounds().y, 4.0);
        assert_eq!(g.bounds().width, 20.0);
        assert_eq!(g.bounds().height, 30.0);
    }

    #[test]
    fn frame_round_trips_through_the_anchor_point() {
        for anchor in [
            Point::ZERO,
            Point::new(0.5, 0.5),
            Point::new(1.0, 1.0),
            Point::new(0.25, 0.75),
        ] {
            let mut g = LayerGeometry::default();
            g.set_anchor_point(anchor);
            let wanted = Rect::new(12.5, -3.25, 44.0, 18.0);
            g.set_frame(wanted);
            assert_rect(g.frame(), wanted);
        }
    }

    #[test]
    fn registry_creates_defaults_per_layer_and_ignores_nil() {
        let mut reg = Registry::default();
        assert!(reg.layer(0).is_none());
        assert!(reg.get(5).is_none());
        let g = reg.layer(5).expect("layer geometry");
        assert_eq!(*g, LayerGeometry::default());
        g.set_frame(Rect::new(1.0, 2.0, 3.0, 4.0));
        assert_eq!(reg.get(5).expect("stored").frame().width, 3.0);
        let _ = reg.layer(6);
        assert_eq!(reg.len(), 2, "one record per layer");
        reg.clear();
        assert!(reg.get(5).is_none());
    }
}
// ---- standalone-core-end ----

use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};

const LOG_LIMIT: usize = 512;
static LOGS: AtomicUsize = AtomicUsize::new(0);

/// Always-on diagnostic for paths that silently lose the guest's request.
fn log(message: &str) {
    if LOGS.fetch_add(1, Ordering::Relaxed) < LOG_LIMIT {
        eprintln!("[wineglass:uikit-calayer-geometry] {message}");
    }
}

fn state() -> &'static Mutex<Registry> {
    static STATE: OnceLock<Mutex<Registry>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(Registry::default()))
}

/// Drops every layer's geometry, so a recycled object id cannot inherit the
/// previous session's frame.
pub(super) fn reset() {
    let mut guard = state().lock().unwrap_or_else(|p| p.into_inner());
    guard.clear();
}

fn rect_from_fp(a: &StubArgs, first: usize) -> Rect {
    Rect {
        x: f64::from_bits(a.fp[first]),
        y: f64::from_bits(a.fp[first + 1]),
        width: f64::from_bits(a.fp[first + 2]),
        height: f64::from_bits(a.fp[first + 3]),
    }
}

fn rect_outcome(rect: Rect) -> StubOutcome {
    StubOutcome::ReturnRect([
        rect.x.to_bits(),
        rect.y.to_bits(),
        rect.width.to_bits(),
        rect.height.to_bits(),
    ])
}

fn point_outcome(point: Point) -> StubOutcome {
    // CGPoint comes back in d0/d1; the remaining registers are ignored.
    StubOutcome::ReturnRect([point.x.to_bits(), point.y.to_bits(), 0, 0])
}

/// Selectors that belong to the generic NSObject surface and must keep falling
/// through to the shared dispatch.
fn is_object_surface(selector: &str) -> bool {
    matches!(
        selector,
        "retain"
            | "release"
            | "autorelease"
            | "retainCount"
            | "dealloc"
            | "class"
            | "self"
            | "zone"
            | "description"
            | "debugDescription"
            | "hash"
            | "copy"
            | "isEqual:"
            | "isKindOfClass:"
            | "isMemberOfClass:"
            | "respondsToSelector:"
            | "conformsToProtocol:"
    )
}

pub(super) fn instance_message(
    g: &mut FrameworkState,
    receiver: u64,
    selector: &str,
    a: &StubArgs,
) -> Option<StubOutcome> {
    if g.objc.object_class(receiver) != Some("CALayer") {
        return None;
    }
    let mut reg = state().lock().unwrap_or_else(|p| p.into_inner());
    let Some(layer) = reg.layer(receiver) else {
        return Some(StubOutcome::Return(0));
    };
    match selector {
        "bounds" => Some(rect_outcome(layer.bounds())),
        "setBounds:" => {
            layer.set_bounds(rect_from_fp(a, 0));
            Some(StubOutcome::Return(0))
        }
        "frame" => Some(rect_outcome(layer.frame())),
        "setFrame:" => {
            layer.set_frame(rect_from_fp(a, 0));
            Some(StubOutcome::Return(0))
        }
        "position" => Some(point_outcome(layer.position())),
        "setPosition:" => {
            layer.set_position(Point::new(f64::from_bits(a.fp[0]), f64::from_bits(a.fp[1])));
            Some(StubOutcome::Return(0))
        }
        "anchorPoint" => Some(point_outcome(layer.anchor_point())),
        "setAnchorPoint:" => {
            layer.set_anchor_point(Point::new(f64::from_bits(a.fp[0]), f64::from_bits(a.fp[1])));
            Some(StubOutcome::Return(0))
        }
        other if is_object_surface(other) => None,
        other => {
            log(&format!(
                "missing API [sel] CALayer selector {other} has no implementation, answered with the safe default"
            ));
            Some(StubOutcome::Return(0))
        }
    }
}
