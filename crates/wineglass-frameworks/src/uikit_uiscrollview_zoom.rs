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
//! numbers a test can assert. The guest-visible part — `zoomScale` and its
//! limits storing real state on a live scroll view — is wired here through
//! [`instance_message`]; the offset that a zoom must produce is still owned by
//! the scroll-view offset surface
//! (`uikit_uiscrollview_contentoffset`), which this module reads the content size
//! from so one authority owns that value. Zooming geometry that needs a gesture
//! recogniser or an animation clock (`zoomToRect:animated:`, the zoom delegate
//! callbacks) is not wired.

use super::{FrameworkState, GuestMemory, StubOutcome};
use std::cell::RefCell;
use std::collections::HashMap;
use wineglass_runtime::stubs::StubArgs;

/// The selectors this module answers for a `UIScrollView`.
pub(crate) const SELECTORS: &[&str] = &[
    "zoomScale",
    "setZoomScale:",
    "setZoomScale:animated:",
    "minimumZoomScale",
    "setMinimumZoomScale:",
    "maximumZoomScale",
    "setMaximumZoomScale:",
];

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

    /// The viewport the scroll view shows, as the layout gave it. The runtime
    /// updates this from the live view frame before each zoom question, so the
    /// geometry matches what the guest actually laid out.
    pub fn set_bounds_size(&mut self, bounds: Size) {
        self.bounds = bounds;
    }

    /// The content size at scale 1, which the scroll-view offset surface owns.
    pub fn set_content_size(&mut self, content: Size) {
        self.content = content;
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

// ---------------------------------------------------------------------------
// Runtime wiring
// ---------------------------------------------------------------------------

const CLASS: &str = "UIScrollView";

thread_local! {
    /// Guest object address -> zoom state. The interpreter runs guest code on one
    /// thread, and a per-thread registry also keeps unit tests isolated.
    static ZOOM_STATES: RefCell<HashMap<u64, Zoom>> = RefCell::new(HashMap::new());
}

fn with_zoom<R>(receiver: u64, f: impl FnOnce(&mut Zoom) -> R) -> R {
    ZOOM_STATES.with(|cells| {
        let mut cells = cells.borrow_mut();
        let zoom = cells
            .entry(receiver)
            .or_insert_with(|| Zoom::new(Size::new(0.0, 0.0), Size::new(0.0, 0.0)));
        f(zoom)
    })
}

/// Drop every scroll view's zoom state, for the same reason the offset surface
/// resets: a recycled guest object address must not inherit an old scale.
pub(crate) fn reset() {
    ZOOM_STATES.with(|cells| cells.borrow_mut().clear());
}

/// The scroll view's laid-out size and its content size, read before the zoom
/// registry is borrowed so the geometry follows real layout rather than a
/// zero-sized default.
fn laid_out_geometry(g: &FrameworkState, receiver: u64) -> Option<(Size, Size)> {
    let state = g.views.get(&receiver)?;
    let bounds = Size::new(f64::from(state.frame.width), f64::from(state.frame.height));
    let (width, height) = super::uikit_uiscrollview_contentoffset::content_size(receiver);
    Some((bounds, Size::new(width, height)))
}

fn sync_geometry(zoom: &mut Zoom, geometry: Option<(Size, Size)>) {
    if let Some((bounds, content)) = geometry {
        zoom.set_bounds_size(bounds);
        zoom.set_content_size(content);
    }
}

pub(crate) fn instance_message(
    g: &mut FrameworkState,
    receiver: u64,
    selector: &str,
    a: &StubArgs<'_>,
    _mem: &GuestMemory,
) -> Option<StubOutcome> {
    if !SELECTORS.contains(&selector) {
        return None;
    }
    let class = g.objc.object_class(receiver)?.to_owned();
    if !g.objc.is_subclass_of(&class, CLASS) {
        return None;
    }
    match selector {
        "zoomScale" => {
            let geometry = laid_out_geometry(g, receiver);
            let scale = with_zoom(receiver, |zoom| {
                sync_geometry(zoom, geometry);
                zoom.zoom_scale()
            });
            Some(StubOutcome::ReturnFloat(scale.to_bits()))
        }
        // `animated:` is not modelled: the runtime has no animation clock, so the
        // call lands on the final scale immediately. Only the endpoint differs
        // from UIKit, not the value the limited range allows.
        "setZoomScale:" | "setZoomScale:animated:" => {
            let requested = f64::from_bits(a.fp[0]);
            let geometry = laid_out_geometry(g, receiver);
            with_zoom(receiver, |zoom| {
                sync_geometry(zoom, geometry);
                zoom.set_zoom_scale(requested);
            });
            Some(StubOutcome::Return(0))
        }
        "minimumZoomScale" => {
            let geometry = laid_out_geometry(g, receiver);
            let scale = with_zoom(receiver, |zoom| {
                sync_geometry(zoom, geometry);
                zoom.minimum_zoom_scale()
            });
            Some(StubOutcome::ReturnFloat(scale.to_bits()))
        }
        "setMinimumZoomScale:" => {
            let requested = f64::from_bits(a.fp[0]);
            let geometry = laid_out_geometry(g, receiver);
            with_zoom(receiver, |zoom| {
                sync_geometry(zoom, geometry);
                zoom.set_minimum_zoom_scale(requested);
            });
            Some(StubOutcome::Return(0))
        }
        "maximumZoomScale" => {
            let geometry = laid_out_geometry(g, receiver);
            let scale = with_zoom(receiver, |zoom| {
                sync_geometry(zoom, geometry);
                zoom.maximum_zoom_scale()
            });
            Some(StubOutcome::ReturnFloat(scale.to_bits()))
        }
        "setMaximumZoomScale:" => {
            let requested = f64::from_bits(a.fp[0]);
            let geometry = laid_out_geometry(g, receiver);
            with_zoom(receiver, |zoom| {
                sync_geometry(zoom, geometry);
                zoom.set_maximum_zoom_scale(requested);
            });
            Some(StubOutcome::Return(0))
        }
        _ => None,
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

    // -- runtime wiring ----------------------------------------------------

    use std::collections::HashMap;
    use std::sync::Arc;
    use wineglass_runtime::stubs::StubArgs;

    fn message(receiver: u64, fp: [u64; 8]) -> StubArgs<'static> {
        StubArgs {
            name: "objc_msgSend",
            args: [receiver, 0, 0, 0, 0, 0, 0, 0],
            fp,
            call_site: 0,
            guest_pc: 0,
            on_main_thread: true,
            sp: 0,
            all_regs: [0; 31],
            addr_names: Arc::new(HashMap::new()),
        }
    }

    fn scale(receiver: u64, value: f64) -> StubArgs<'static> {
        message(receiver, [value.to_bits(), 0, 0, 0, 0, 0, 0, 0])
    }

    fn fixture() -> (FrameworkState, u64) {
        let mut g = FrameworkState::new();
        crate::uikit_uiscrollview_contentoffset::register_class(&mut g.objc);
        let scroll = g.objc.alloc_object("UIScrollView");
        let a = message(scroll, [0; 8]);
        let mem = GuestMemory::new();
        // A live scroll view starts as a view, exactly as `init` leaves it.
        assert!(crate::uikit_uiscrollview_contentoffset::instance_message(
            &mut g, scroll, "init", &a, &mem
        )
        .is_some());
        (g, scroll)
    }

    fn send(
        g: &mut FrameworkState,
        receiver: u64,
        selector: &str,
        a: &StubArgs<'_>,
    ) -> StubOutcome {
        let mem = GuestMemory::new();
        instance_message(g, receiver, selector, a, &mem)
            .unwrap_or_else(|| panic!("{selector} was not answered for a UIScrollView"))
    }

    #[test]
    fn zoom_scale_stores_real_state_and_stays_inside_the_limits() {
        let (mut g, scroll) = fixture();
        let a = message(scroll, [0; 8]);
        // UIKit's default: 1.0, with both limits at 1.0 so no zoom is possible.
        assert_eq!(
            send(&mut g, scroll, "zoomScale", &a),
            StubOutcome::ReturnFloat(1.0_f64.to_bits())
        );
        assert_eq!(
            send(&mut g, scroll, "maximumZoomScale", &a),
            StubOutcome::ReturnFloat(1.0_f64.to_bits())
        );
        // Raising the maximum and then setting a scale inside the range stores
        // the requested value.
        assert_eq!(
            send(&mut g, scroll, "setMaximumZoomScale:", &scale(scroll, 4.0)),
            StubOutcome::Return(0)
        );
        assert_eq!(
            send(&mut g, scroll, "setZoomScale:", &scale(scroll, 2.5)),
            StubOutcome::Return(0)
        );
        assert_eq!(
            send(&mut g, scroll, "zoomScale", &a),
            StubOutcome::ReturnFloat(2.5_f64.to_bits())
        );
        // A request beyond the maximum is clamped, as the documented range
        // requires, and the stored value is the clamped one.
        assert_eq!(
            send(&mut g, scroll, "setZoomScale:", &scale(scroll, 9.0)),
            StubOutcome::Return(0)
        );
        assert_eq!(
            send(&mut g, scroll, "zoomScale", &a),
            StubOutcome::ReturnFloat(4.0_f64.to_bits())
        );
        // A non-positive request is ignored rather than corrupting the scale.
        assert_eq!(
            send(&mut g, scroll, "setZoomScale:", &scale(scroll, 0.0)),
            StubOutcome::Return(0)
        );
        assert_eq!(
            send(&mut g, scroll, "zoomScale", &a),
            StubOutcome::ReturnFloat(4.0_f64.to_bits())
        );
    }

    #[test]
    fn animated_zoom_lands_on_the_same_scale_as_the_direct_setter() {
        // The runtime has no animation clock, so the endpoint is the observable
        // contract and both forms must reach it.
        let (mut g, scroll) = fixture();
        send(&mut g, scroll, "setMaximumZoomScale:", &scale(scroll, 4.0));
        assert_eq!(
            send(
                &mut g,
                scroll,
                "setZoomScale:animated:",
                &scale(scroll, 3.0)
            ),
            StubOutcome::Return(0)
        );
        let a = message(scroll, [0; 8]);
        assert_eq!(
            send(&mut g, scroll, "zoomScale", &a),
            StubOutcome::ReturnFloat(3.0_f64.to_bits())
        );
    }
}
