//! `UIScrollView.contentOffset`: the scroll position, its bounds invariant, and
//! the change notifications it drives.
//!
//! Documented behaviour this encodes:
//!
//! * `contentOffset` is "the point at which the origin of the content view is
//!   offset from the origin of the scroll view", and its default is
//!   `CGPointZero`. The scrolling guide states it "is always the current
//!   location of the top-left corner of the scroll bounds, whether scrolling is
//!   in progress or not", and `UIFocusItemScrollableContainer` makes that
//!   precise: if the container has `bounds`, "bounds.origin must be equal to the
//!   content offset". So [`ScrollOffset::bounds_origin`] is derived, never
//!   stored twice.
//! * `setContentOffset:animated:` with `animated` `NO` makes the transition
//!   "immediate"; with `YES` it animates "at a constant velocity to the new
//!   offset". Constant velocity is why the interpolation here is linear rather
//!   than eased.
//! * Changing `contentOffset` directly delivers "a single" delegate callback;
//!   the delegate's `scrollViewDidScroll:` reads the change back from the scroll
//!   view. So one direct set produces exactly one change event, not one per
//!   axis.
//! * `withScrollIndicatorsShownForContentOffsetChanges:` documents per-axis
//!   behaviour: the scroll view "displays the scroll indicator for an axis if
//!   the content offset changes along that axis", which requires knowing which
//!   axes moved rather than only that something moved.
//! * `contentSize` is "the size of the content view" and `contentInset` "the
//!   custom distance that the content view is inset from the safe area or scroll
//!   view edges", default `zero`; the inset extends the space around the
//!   content, which is what makes the scrollable range asymmetric.
//!
//! What this module does not do: it does not clamp a programmatic assignment.
//! Apple documents no clamping on the `contentOffset` setter, and `bounces` /
//! `alwaysBounceVertical` explicitly allow the offset to sit outside the content
//! range, so inventing a clamp would break a documented case. The range and a
//! clamp are offered as [`ScrollOffset::scrollable_range_x`],
//! [`ScrollOffset::scrollable_range_y`] and [`ScrollOffset::clamped`] for
//! callers that need them (drag handling, restoring a saved offset), and the
//! decision to use them stays with the caller.
//!
//! This is the state and geometry model. It is not a wired `UIScrollView`: the
//! runtime has no scroll-view object yet (no `UIScrollView` class is registered
//! and no dispatch arm creates one), so there is nothing for a guest message to
//! reach. The zoom surface (`uikit_uiscrollview_zoom`) states the same
//! limitation and defers the offset to this module, so one authority owns it.

/// A point in points.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Point {
    pub x: f64,
    pub y: f64,
}

impl Point {
    pub fn new(x: f64, y: f64) -> Self {
        Self { x, y }
    }
}

/// A size in points.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Size {
    pub width: f64,
    pub height: f64,
}

impl Size {
    pub fn new(width: f64, height: f64) -> Self {
        Self { width, height }
    }
}

/// `UIEdgeInsets`, defaulting to zero as `contentInset` does.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct EdgeInsets {
    pub top: f64,
    pub left: f64,
    pub bottom: f64,
    pub right: f64,
}

impl EdgeInsets {
    pub fn new(top: f64, left: f64, bottom: f64, right: f64) -> Self {
        Self {
            top,
            left,
            bottom,
            right,
        }
    }

    pub fn all(value: f64) -> Self {
        Self::new(value, value, value, value)
    }
}

/// Which axes an offset change moved, so an indicator decision can be made per
/// axis exactly as `withScrollIndicatorsShownForContentOffsetChanges:` describes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Axes {
    pub horizontal: bool,
    pub vertical: bool,
}

impl Axes {
    fn between(from: Point, to: Point) -> Self {
        Self {
            horizontal: from.x != to.x,
            vertical: from.y != to.y,
        }
    }

    pub fn any(self) -> bool {
        self.horizontal || self.vertical
    }
}

/// The result of one offset assignment: whether anything actually moved, and
/// along which axes. `changed` is the only thing a `scrollViewDidScroll:` call
/// depends on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ScrollChange {
    pub changed: bool,
    pub axes: Axes,
}

/// A constant-velocity scroll, as `setContentOffset:animated:` describes it.
///
/// UIKit does not document the duration, so the caller supplies it: an
/// animation driver that owns a frame clock is the only place that knows what a
/// sane duration is, and inventing one here would be a fabricated constant.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScrollAnimation {
    pub from: Point,
    pub to: Point,
    pub duration: f64,
}

impl ScrollAnimation {
    /// The offset at `elapsed` seconds into the animation.
    ///
    /// Linear because the transition is documented as constant velocity. Before
    /// the start it is still `from`; at or after `duration` it is exactly `to`,
    /// so the final frame never leaves a rounding residue short of the target.
    pub fn offset_at(&self, elapsed: f64) -> Point {
        if self.duration <= 0.0 || elapsed >= self.duration {
            return self.to;
        }
        if elapsed <= 0.0 {
            return self.from;
        }
        let progress = elapsed / self.duration;
        Point {
            x: self.from.x + (self.to.x - self.from.x) * progress,
            y: self.from.y + (self.to.y - self.from.y) * progress,
        }
    }

    pub fn axes(&self) -> Axes {
        Axes::between(self.from, self.to)
    }
}

/// One scroll view's positional state.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScrollOffset {
    offset: Point,
    content_size: Size,
    bounds_size: Size,
    content_inset: EdgeInsets,
}

impl Default for ScrollOffset {
    fn default() -> Self {
        Self {
            // Documented default: CGPointZero.
            offset: Point::default(),
            content_size: Size::default(),
            bounds_size: Size::default(),
            content_inset: EdgeInsets::default(),
        }
    }
}

impl ScrollOffset {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn content_offset(&self) -> Point {
        self.offset
    }

    /// The documented invariant: `bounds.origin` equals the content offset. Kept
    /// as a derivation, not a second field, so the two can never disagree.
    pub fn bounds_origin(&self) -> Point {
        self.offset
    }

    pub fn content_size(&self) -> Size {
        self.content_size
    }

    pub fn content_inset(&self) -> EdgeInsets {
        self.content_inset
    }

    pub fn bounds_size(&self) -> Size {
        self.bounds_size
    }

    pub fn set_content_size(&mut self, size: Size) {
        self.content_size = size;
    }

    pub fn set_bounds_size(&mut self, size: Size) {
        self.bounds_size = size;
    }

    pub fn set_content_inset(&mut self, inset: EdgeInsets) {
        self.content_inset = inset;
    }

    /// Assign `contentOffset` directly. One assignment is one change event, as
    /// the scrolling guide describes for a direct property change.
    ///
    /// DECISION: an assignment that leaves the offset numerically unchanged
    /// reports `changed: false` instead of firing a callback. Apple's guide does
    /// not say whether a no-op assignment notifies, and reporting a scroll that
    /// did not happen would make a delegate redraw for nothing; a caller that
    /// needs unconditional notification can call this and ignore `changed`.
    pub fn set_content_offset(&mut self, offset: Point) -> ScrollChange {
        let axes = Axes::between(self.offset, offset);
        let changed = axes.any();
        self.offset = offset;
        ScrollChange { changed, axes }
    }

    /// Begin an animated scroll to `offset` at a caller-supplied duration. The
    /// current value is read now, so a subsequent direct assignment does not
    /// retroactively change where the animation started.
    pub fn animate_to(&self, offset: Point, duration: f64) -> ScrollAnimation {
        ScrollAnimation {
            from: self.offset,
            to: offset,
            duration,
        }
    }

    /// The inclusive range of `contentOffset.x` that shows the content with its
    /// insets respected.
    ///
    /// The lower bound is `-contentInset.left`: with a left inset the content is
    /// pushed in from the edge, so the resting offset is negative. The upper
    /// bound is `contentSize.width - bounds.width + contentInset.right`. When the
    /// content is smaller than the bounds the computed maximum falls below the
    /// minimum, which is why the maximum is floored at the minimum: there is no
    /// positive range to scroll through, and the resting position is the minimum.
    pub fn scrollable_range_x(&self) -> (f64, f64) {
        let min = -self.content_inset.left;
        let max = self.content_size.width - self.bounds_size.width + self.content_inset.right;
        (min, max.max(min))
    }

    pub fn scrollable_range_y(&self) -> (f64, f64) {
        let min = -self.content_inset.top;
        let max = self.content_size.height - self.bounds_size.height + self.content_inset.bottom;
        (min, max.max(min))
    }

    /// The offset restricted to the scrollable range on each axis, for callers
    /// that want the resting position (a drag settling, or a restored offset)
    /// rather than the raw stored value.
    pub fn clamped(&self) -> Point {
        let (min_x, max_x) = self.scrollable_range_x();
        let (min_y, max_y) = self.scrollable_range_y();
        Point {
            x: self.offset.x.clamp(min_x, max_x),
            y: self.offset.y.clamp(min_y, max_y),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scrolled(content: Size, bounds: Size, inset: EdgeInsets) -> ScrollOffset {
        let mut view = ScrollOffset::new();
        view.set_content_size(content);
        view.set_bounds_size(bounds);
        view.set_content_inset(inset);
        view
    }

    #[test]
    fn defaults_are_zero_like_the_documented_default() {
        let view = ScrollOffset::new();
        assert_eq!(view.content_offset(), Point::new(0.0, 0.0));
        assert_eq!(view.content_inset(), EdgeInsets::default());
        assert_eq!(view.content_size(), Size::default());
    }

    #[test]
    fn assignment_round_trips_and_keeps_bounds_origin_equal() {
        let mut view = ScrollOffset::new();
        let change = view.set_content_offset(Point::new(-12.5, 480.0));
        assert!(change.changed);
        assert_eq!(view.content_offset(), Point::new(-12.5, 480.0));
        // Documented invariant: bounds.origin == contentOffset.
        assert_eq!(view.bounds_origin(), view.content_offset());
    }

    #[test]
    fn one_assignment_reports_once_even_when_both_axes_move() {
        let mut view = ScrollOffset::new();
        let change = view.set_content_offset(Point::new(30.0, 40.0));
        // A single direct change is a single notification, with both axes
        // flagged so an indicator decision can be made per axis.
        assert!(change.changed);
        assert!(change.axes.horizontal && change.axes.vertical);
    }

    #[test]
    fn per_axis_change_is_reported_from_an_existing_offset() {
        let mut view = ScrollOffset::new();
        view.set_content_offset(Point::new(10.0, 10.0));
        let horizontal = view.set_content_offset(Point::new(20.0, 10.0));
        assert!(horizontal.axes.horizontal);
        assert!(!horizontal.axes.vertical);
        let vertical = view.set_content_offset(Point::new(20.0, 40.0));
        assert!(!vertical.axes.horizontal);
        assert!(vertical.axes.vertical);
        let none = view.set_content_offset(Point::new(20.0, 40.0));
        assert!(!none.changed && !none.axes.any());
    }

    #[test]
    fn range_without_insets_is_the_overflow() {
        let view = scrolled(
            Size::new(1000.0, 2000.0),
            Size::new(400.0, 800.0),
            EdgeInsets::default(),
        );
        assert_eq!(view.scrollable_range_x(), (0.0, 600.0));
        assert_eq!(view.scrollable_range_y(), (0.0, 1200.0));
    }

    #[test]
    fn range_moves_with_the_content_inset() {
        // A 44pt top inset and 64pt bottom inset, the classic bar-padding case:
        // the resting offset is -44 and the reachable maximum grows by 64.
        let view = scrolled(
            Size::new(1000.0, 2000.0),
            Size::new(400.0, 800.0),
            EdgeInsets::new(44.0, 0.0, 64.0, 0.0),
        );
        assert_eq!(view.scrollable_range_y(), (-44.0, 1264.0));
        assert_eq!(view.scrollable_range_x(), (0.0, 600.0));
    }

    #[test]
    fn content_smaller_than_the_bounds_has_no_positive_range() {
        // 200pt of content in 800pt of bounds: the raw maximum is -600, so the
        // range collapses to the resting position instead of inverting.
        let view = scrolled(
            Size::new(200.0, 300.0),
            Size::new(400.0, 800.0),
            EdgeInsets::default(),
        );
        assert_eq!(view.scrollable_range_x(), (0.0, 0.0));
        assert_eq!(view.scrollable_range_y(), (0.0, 0.0));
        let mut view = view;
        view.set_content_offset(Point::new(-50.0, 999.0));
        assert_eq!(view.clamped(), Point::new(0.0, 0.0));
    }

    #[test]
    fn a_programmatic_offset_outside_the_range_is_preserved() {
        // Apple documents no clamping on the setter and bounces explicitly allow
        // an out-of-range offset, so the stored value must survive; the range is
        // available separately for callers that want the resting position.
        let mut view = scrolled(
            Size::new(1000.0, 1000.0),
            Size::new(400.0, 400.0),
            EdgeInsets::default(),
        );
        view.set_content_offset(Point::new(5000.0, -300.0));
        assert_eq!(view.content_offset(), Point::new(5000.0, -300.0));
        assert_eq!(view.clamped(), Point::new(600.0, 0.0));
    }

    #[test]
    fn animated_scroll_is_linear_and_lands_exactly_on_the_target() {
        let mut view = ScrollOffset::new();
        view.set_content_offset(Point::new(0.0, 0.0));
        let animation = view.animate_to(Point::new(100.0, 400.0), 0.25);
        // Constant velocity: equal time steps move equal distances.
        assert_eq!(animation.offset_at(0.0), Point::new(0.0, 0.0));
        assert_eq!(animation.offset_at(0.125), Point::new(50.0, 200.0));
        assert_eq!(animation.offset_at(0.25), Point::new(100.0, 400.0));
        // Beyond the end it holds the target rather than overshooting.
        assert_eq!(animation.offset_at(9.0), Point::new(100.0, 400.0));
        // Before the start it holds the origin.
        assert_eq!(animation.offset_at(-1.0), Point::new(0.0, 0.0));
    }

    #[test]
    fn a_zero_duration_animation_is_immediate() {
        let mut view = ScrollOffset::new();
        view.set_content_offset(Point::new(5.0, 5.0));
        let animation = view.animate_to(Point::new(60.0, 70.0), 0.0);
        assert_eq!(animation.offset_at(0.0), Point::new(60.0, 70.0));
        assert_eq!(animation.axes(), Axes { horizontal: true, vertical: true });
    }

    #[test]
    fn animation_origin_is_captured_when_it_starts() {
        let mut view = ScrollOffset::new();
        view.set_content_offset(Point::new(10.0, 20.0));
        let animation = view.animate_to(Point::new(10.0, 220.0), 0.1);
        // A later direct assignment must not move the animation's start point.
        view.set_content_offset(Point::new(99.0, 99.0));
        assert_eq!(animation.offset_at(0.0), Point::new(10.0, 20.0));
        assert_eq!(animation.axes(), Axes { horizontal: false, vertical: true });
    }

    #[test]
    fn vertical_only_animation_reports_no_horizontal_axis() {
        let animation = ScrollAnimation {
            from: Point::new(0.0, 0.0),
            to: Point::new(0.0, 300.0),
            duration: 0.3,
        };
        assert_eq!(animation.axes(), Axes { horizontal: false, vertical: true });
        assert_eq!(animation.offset_at(0.15), Point::new(0.0, 150.0));
    }
}
