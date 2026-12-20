//! `UIScrollView` zoom: scale limits, zoom-to-rect geometry, and the delegate
//! event order.
//!
//! Documented behaviour this encodes:
//! - `zoomScale` defaults to `1.0`, as do `minimumZoomScale` and
//!   `maximumZoomScale`; a scroll view whose limits are equal cannot zoom, and
//!   UIKit requires the maximum and minimum to differ for zooming to work.
//! - Setting `zoomScale` (or `setZoomScale:animated:`) is clamped to the
//!   min/max range; the new value "should be between" them.
//! - `zoomToRect:animated:` zooms "so that the content view becomes the area
//!   defined by `rect`, adjusting the `zoomScale` as necessary", with `rect` in
//!   the coordinate space of the zoom view.
//! - The zoom delegate sees will-begin, then did-zoom on each change, then
//!   did-end with the final scale.
//!
//! What this module is and is not: it is the geometry and state machine, with
//! numbers a test can assert. It is not a wired `UIScrollView` — the guest-visible
//! surface needs the scroll view itself (contentOffset, contentSize, the view
//! hierarchy and the dispatch arms), which does not exist in this runtime yet.
//! `contentOffset` is owned by the scroll-view offset surface; this module
//! reports the offset that a zoom must produce and leaves applying it to the
//! caller, so there is one authority for that value.

/// A size in points.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Size {
    pub width: f64,
    pub height: f64,
}

impl Size {
    pub fn new(width: f64, height: f64) -> Self {
        Self { width, height }
    }
}

/// A rect in points, in the zoom view's coordinate space.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl Rect {
    pub fn new(x: f64, y: f64, width: f64, height: f64) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    fn center(&self) -> (f64, f64) {
        (self.x + self.width / 2.0, self.y + self.height / 2.0)
    }
}

/// What happened, in the order it happened. These are the points where an
/// integration calls the guest's `UIScrollViewDelegate`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Event {
    /// `-scrollViewWillBeginZooming:withView:`, once per gesture.
    WillBeginZooming,
    /// `-scrollViewDidZoom:` after the scale or offset changed.
    DidZoom,
    /// `-scrollViewDidEndZooming:withView:atScale:` with the final scale.
    DidEndZooming(f64),
}

/// The zoom state of one scroll view.
#[derive(Debug, Clone)]
pub struct Zoom {
    bounds: Size,
    content: Size,
    scale: f64,
    min: f64,
    max: f64,
    offset: (f64, f64),
    zooming: bool,
    events: Vec<Event>,
}

/// Default zoom limits, as UIKit documents them: everything is `1.0`, so a
/// freshly created scroll view cannot zoom.
const DEFAULT_SCALE: f64 = 1.0;

impl Zoom {
    /// A scroll view of `bounds` showing `content`, with UIKit's defaults.
    pub fn new(bounds: Size, content: Size) -> Self {
        Self {
            bounds,
            content,
            scale: DEFAULT_SCALE,
            min: DEFAULT_SCALE,
            max: DEFAULT_SCALE,
            offset: (0.0, 0.0),
            zooming: false,
            events: Vec::new(),
        }
    }

    pub fn zoom_scale(&self) -> f64 {
        self.scale
    }

    pub fn minimum_zoom_scale(&self) -> f64 {
        self.min
    }

    pub fn maximum_zoom_scale(&self) -> f64 {
        self.max
    }

    pub fn content_offset(&self) -> (f64, f64) {
        self.offset
    }

    /// True while a zoom gesture is in progress (`-isZooming`).
    pub fn is_zooming(&self) -> bool {
        self.zooming
    }

    /// `-viewForZoomingInScrollView:` must return a view and the limits must
    /// differ for zooming to be possible at all; with UIKit's defaults both
    /// limits are 1.0 and no zoom can happen.
    pub fn zooming_enabled(&self) -> bool {
        self.min < self.max && self.min.is_finite() && self.max.is_finite()
    }

    /// `-setMinimumZoomScale:`. A current scale below the new minimum is
    /// clamped up, because `zoomScale` is always inside the range.
    pub fn set_minimum_zoom_scale(&mut self, value: f64) {
        if !value.is_finite() || value < 0.0 {
            return;
        }
        self.min = value;
        self.clamp_scale();
    }

    /// `-setMaximumZoomScale:`. A current scale above the new maximum is
    /// clamped down.
    pub fn set_maximum_zoom_scale(&mut self, value: f64) {
        if !value.is_finite() || value < 0.0 {
            return;
        }
        self.max = value;
        self.clamp_scale();
    }

    fn clamp_scale(&mut self) {
        let low = self.min.min(self.max);
        let high = self.min.max(self.max);
        let clamped = self.scale.clamp(low, high);
        if clamped != self.scale {
            self.scale = clamped;
            self.did_change();
        }
    }

    fn did_change(&mut self) {
        if self.zooming {
            self.events.push(Event::DidZoom);
        }
    }

    /// `-setZoomScale:` / `-setZoomScale:animated:NO`.
    ///
    /// The scale is clamped to the limits, and a non-finite or non-positive
    /// value is ignored rather than corrupting the geometry. Returns the scale
    /// the scroll view ends at.
    ///
    /// `animated:` is not modelled: the runtime has no animation clock, so an
    /// animated call lands on the final scale immediately. That is stated rather
    /// than pretended; the endpoint is the same, only the intermediate frames
    /// are missing.
    pub fn set_zoom_scale(&mut self, scale: f64) -> f64 {
        if !scale.is_finite() || scale <= 0.0 {
            return self.scale;
        }
        let clamped = scale.clamp(self.min.min(self.max), self.min.max(self.max));
        if clamped != self.scale {
            self.scale = clamped;
            self.did_change();
        }
        self.scale
    }

    /// Begins a zoom gesture: `-scrollViewWillBeginZooming:withView:` fires once,
    /// then `-scrollViewDidZoom:` for each change.
    pub fn begin_zooming(&mut self) {
        if self.zooming {
            return;
        }
        self.zooming = true;
        self.events.push(Event::WillBeginZooming);
    }

    /// Ends the gesture: `-scrollViewDidEndZooming:withView:atScale:` with the
    /// final scale. Ending without a gesture in progress does nothing.
    pub fn end_zooming(&mut self) {
        if !self.zooming {
            return;
        }
        self.zooming = false;
        self.events.push(Event::DidEndZooming(self.scale));
    }

    /// Drains the recorded delegate events in order.
    pub fn take_events(&mut self) -> Vec<Event> {
        std::mem::take(&mut self.events)
    }

    /// `-zoomToRect:animated:NO`: zoom so `rect` (in the zoom view's coordinate
    /// space) fills the scroll view's bounds as closely as the limits allow, then
    /// centre it.
    ///
    /// Returns the resulting scale. The offset that must follow is available from
    /// [`Zoom::content_offset`]; applying it belongs to the offset surface.
    pub fn zoom_to_rect(&mut self, rect: Rect) -> f64 {
        if !self.zooming_enabled() {
            // With equal limits UIKit cannot zoom: the request leaves the scale
            // alone. Report it so it is not silently swallowed.
            return self.scale;
        }
        if rect.width <= 0.0
            || rect.height <= 0.0
            || !rect.width.is_finite()
            || !rect.height.is_finite()
        {
            return self.scale;
        }
        // The scale at which the rect exactly fills the bounds, on the axis that
        // constrains first.
        let fit = (self.bounds.width / rect.width).min(self.bounds.height / rect.height);
        let target = fit.clamp(self.min.min(self.max), self.min.max(self.max));
        if target != self.scale {
            self.scale = target;
            self.did_change();
        }
        // Centre the rect in the bounds, in content coordinates. The offset is
        // what the scroll view must show at its top-left.
        let (cx, cy) = rect.center();
        let x = cx * self.scale - self.bounds.width / 2.0;
        let y = cy * self.scale - self.bounds.height / 2.0;
        let offset = (x.max(0.0), y.max(0.0));
        if offset != self.offset {
            self.offset = offset;
            self.did_change();
        }
        self.scale
    }

    /// The content size at the current zoom, which is what a scroll view reports
    /// while zoomed: the zoom view's size grows by `zoomScale`.
    pub fn content_size(&self) -> Size {
        Size::new(
            self.content.width * self.scale,
            self.content.height * self.scale,
        )
    }

    /// The largest scale at which the whole content fits the bounds, and the
    /// smallest scale below which it would be shown smaller than the bounds.
    /// Games compute their limits this way instead of hard-coding them.
    pub fn fit_scale(&self) -> f64 {
        if self.content.width <= 0.0 || self.content.height <= 0.0 {
            return 1.0;
        }
        (self.bounds.width / self.content.width).min(self.bounds.height / self.content.height)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scroll_view() -> Zoom {
        // 320x480 bounds showing 1000x1000 content.
        Zoom::new(Size::new(320.0, 480.0), Size::new(1000.0, 1000.0))
    }

    #[test]
    fn defaults_are_unity_and_zooming_is_disabled_until_the_limits_differ() {
        let mut view = scroll_view();
        assert_eq!(view.zoom_scale(), 1.0);
        assert_eq!(view.minimum_zoom_scale(), 1.0);
        assert_eq!(view.maximum_zoom_scale(), 1.0);
        assert_eq!(view.content_offset(), (0.0, 0.0));
        assert!(!view.zooming_enabled());
        // A zoom request cannot move a view whose limits are equal.
        let scale = view.zoom_to_rect(Rect::new(0.0, 0.0, 100.0, 100.0));
        assert_eq!(scale, 1.0);
        assert_eq!(view.zoom_scale(), 1.0);
        assert!(view.take_events().is_empty());
    }

    #[test]
    fn setting_the_scale_clamps_to_the_limits() {
        let mut view = scroll_view();
        view.set_minimum_zoom_scale(0.5);
        view.set_maximum_zoom_scale(2.0);
        assert!(view.zooming_enabled());

        assert_eq!(view.set_zoom_scale(1.5), 1.5);
        // Above the maximum: clamped down.
        assert_eq!(view.set_zoom_scale(9.0), 2.0);
        // Below the minimum: clamped up.
        assert_eq!(view.set_zoom_scale(0.1), 0.5);
        // Nonsense values are ignored, leaving the last good scale.
        assert_eq!(view.set_zoom_scale(f64::NAN), 0.5);
        assert_eq!(view.set_zoom_scale(0.0), 0.5);
        assert_eq!(view.zoom_scale(), 0.5);
    }

    #[test]
    fn changing_a_limit_clamps_the_current_scale_into_the_new_range() {
        let mut view = scroll_view();
        view.set_minimum_zoom_scale(0.5);
        view.set_maximum_zoom_scale(4.0);
        view.set_zoom_scale(3.0);
        assert_eq!(view.zoom_scale(), 3.0);
        // Lowering the maximum pulls the current scale down with it.
        view.set_maximum_zoom_scale(2.0);
        assert_eq!(view.zoom_scale(), 2.0);
        // Raising the minimum pushes it up (limits are kept consistent here;
        // a minimum above the maximum is outside the documented contract).
        view.set_zoom_scale(1.0);
        view.set_minimum_zoom_scale(2.0);
        assert_eq!(view.zoom_scale(), 2.0);
    }

    #[test]
    fn zoom_to_rect_fits_the_rect_and_centres_it() {
        let mut view = scroll_view();
        view.set_minimum_zoom_scale(0.5);
        view.set_maximum_zoom_scale(4.0);
        // A 100x100 rect in a 320x480 bounds: the width limits first, so the
        // scale is 320/100 = 3.2 (height would allow 4.8).
        let scale = view.zoom_to_rect(Rect::new(400.0, 400.0, 100.0, 100.0));
        assert_eq!(scale, 3.2);
        assert_eq!(view.zoom_scale(), 3.2);
        // The rect's centre is (450, 450) in content points; at 3.2x that is
        // 1440,1440, minus half the bounds (160,240) = (1280, 1200).
        assert_eq!(view.content_offset(), (1280.0, 1200.0));
    }

    #[test]
    fn zoom_to_rect_never_exceeds_the_limits() {
        let mut view = scroll_view();
        view.set_minimum_zoom_scale(1.0);
        view.set_maximum_zoom_scale(2.0);
        // A tiny rect asks for a huge scale; the maximum wins.
        assert_eq!(view.zoom_to_rect(Rect::new(0.0, 0.0, 1.0, 1.0)), 2.0);
        // A huge rect asks for a tiny scale; the minimum wins.
        assert_eq!(view.zoom_to_rect(Rect::new(0.0, 0.0, 5000.0, 5000.0)), 1.0);
        // The centring maths still applies: the rect's centre is (2500, 2500),
        // so the offset that shows it centred is (2340, 2260). Clamping that to
        // the content's own bounds belongs to the offset surface, not here.
        assert_eq!(view.content_offset(), (2340.0, 2260.0));
    }

    #[test]
    fn content_size_grows_with_the_zoom_scale() {
        let mut view = scroll_view();
        view.set_minimum_zoom_scale(0.5);
        view.set_maximum_zoom_scale(2.0);
        assert_eq!(view.content_size(), Size::new(1000.0, 1000.0));
        view.set_zoom_scale(2.0);
        assert_eq!(view.content_size(), Size::new(2000.0, 2000.0));
        view.set_zoom_scale(0.5);
        assert_eq!(view.content_size(), Size::new(500.0, 500.0));
    }

    #[test]
    fn the_delegate_sees_will_begin_did_zoom_then_did_end_at_the_final_scale() {
        let mut view = scroll_view();
        view.set_minimum_zoom_scale(0.5);
        view.set_maximum_zoom_scale(4.0);
        view.begin_zooming();
        view.set_zoom_scale(2.0);
        view.zoom_to_rect(Rect::new(400.0, 400.0, 100.0, 100.0));
        view.end_zooming();
        assert_eq!(
            view.take_events(),
            vec![
                Event::WillBeginZooming,
                Event::DidZoom,
                Event::DidZoom,
                Event::DidZoom,
                Event::DidEndZooming(3.2),
            ]
        );
        // Draining twice yields nothing: the guest got each callback once.
        assert!(view.take_events().is_empty());
        // Ending again is a no-op, and a scale change outside a gesture does not
        // synthesize a did-zoom.
        view.end_zooming();
        view.set_zoom_scale(1.0);
        assert!(view.take_events().is_empty());
    }

    #[test]
    fn fit_scale_is_the_scale_at_which_content_exactly_fills_the_bounds() {
        let view = scroll_view();
        // 320/1000 vs 480/1000: the width is the tighter constraint.
        assert_eq!(view.fit_scale(), 0.32);
        let square = Zoom::new(Size::new(400.0, 400.0), Size::new(800.0, 800.0));
        assert_eq!(square.fit_scale(), 0.5);
        let empty = Zoom::new(Size::new(400.0, 400.0), Size::new(0.0, 0.0));
        assert_eq!(empty.fit_scale(), 1.0);
    }
}
