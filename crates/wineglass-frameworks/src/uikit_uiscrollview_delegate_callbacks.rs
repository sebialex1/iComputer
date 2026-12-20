//! `UIScrollViewDelegate` callbacks: the documented ordering and arguments a
//! guest delegate observes for scrolling, dragging, deceleration, scrolling
//! animations, scroll-to-top, zooming and inset changes.
//!
//! Real games drive scroll views constantly — inventory lists, level select,
//! map panning — and their delegates are state machines that break visibly if a
//! callback arrives out of order, twice, or not at all. This module is that
//! state machine: it takes the host's input events (drag begin, offset change,
//! touch-up with velocity, deceleration tick, animation end, zoom events, status
//! bar tap, adjusted-inset change) and returns the exact ordered list of
//! delegate calls UIKit documents, filtered by which optional methods the
//! delegate actually implements.
//!
//! Documented behaviour encoded here, with the source of each rule:
//!
//! * A drag delivers `scrollViewWillBeginDragging:` once before any
//!   `scrollViewDidScroll:`, because the latter "tells the delegate when the
//!   user scrolls the content view" and the former "when the scroll view is
//!   about to start scrolling the content".
//! * At touch-up the delegate gets `scrollViewWillEndDragging:withVelocity:targetContentOffset:`
//!   then `scrollViewDidEndDragging:willDecelerate:`. The velocity is "in
//!   points per millisecond ... at the moment the touch was released", and the
//!   `targetContentOffset` pointer is writable: "your application can change
//!   the value ... to adjust where the scrollview finishes its scrolling
//!   animation". So the target a delegate rewrites is the target used.
//! * `willDecelerate` is `true` when "the scrolling movement will continue, but
//!   decelerate, after a touch-up"; only then do
//!   `scrollViewWillBeginDecelerating:` and, later,
//!   `scrollViewDidEndDecelerating:` arrive.
//! * A direct `contentOffset` set or a non-animated scroll delivers "a single"
//!   `scrollViewDidScroll:`; an animated scroll delivers "a series" and then
//!   `scrollViewDidEndScrollingAnimation:` — "but only if animations are
//!   requested", and that end call belongs only to
//!   `setContentOffset:animated:` / `scrollRectToVisible:animated:`.
//! * Scroll-to-top: if `scrollsToTop` is false, the delegate returns false from
//!   `scrollViewShouldScrollToTop:`, or the content is already at the top,
//!   "nothing happens"; otherwise after scrolling to the top the delegate gets
//!   `scrollViewDidScrollToTop:`. A delegate that does not implement
//!   `scrollViewShouldScrollToTop:` is assumed to return true.
//! * Zooming requires `viewForZoomingInScrollView:` to return a view ("return
//!   nil if you don't want zooming to occur", and UIScrollView states the
//!   delegate must implement both that method and
//!   `scrollViewDidEndZooming:withView:atScale:` for zooming to work).
//!   `scrollViewWillBeginZooming:withView:` arrives at the beginning of zoom
//!   gestures and for animated zoom changes; `scrollViewDidEndZooming:withView:atScale:`
//!   arrives "after any 'bounce' animations", after animated zoom changes and
//!   after a zoom gesture ends "regardless of whether the gesture resulted in a
//!   change to the zoom level". The scale "must be between the limits
//!   established by ... maximumZoomScale and minimumZoomScale".
//! * `scrollViewDidChangeAdjustedContentInset:` tells the delegate "when the
//!   scroll view's inset values change", so it fires on an actual change to the
//!   adjusted inset, not on an assignment that leaves it where it was.
//!
//! Two limits are stated rather than hidden. First, whether a touch-up
//! decelerates depends on UIKit's internal velocity thresholds, which Apple does
//! not publish; the host passes `will_decelerate` and this module enforces the
//! ordering that follows from it. Second, Apple's `scrollsToTop` discussion says
//! that when the content is already at the top "nothing happens", while
//! `scrollViewDidScrollToTop:` notes it "might call it immediately if the top of
//! the content is already shown"; the explicit "nothing happens" rule is
//! implemented and the ambiguity is recorded here rather than guessed away.
//!
//! This module also carries the delivery of `scrollViewDidScroll:` to a real
//! guest delegate: the scroll-view offset surface
//! (`uikit_uiscrollview_contentoffset`) calls [`did_scroll`] when the offset it
//! stores actually moved, and this module resolves the delegate's guest IMP and
//! builds the synchronous call. The ordering model above stays the description of
//! what the delegate observes; delivery is the one method the runtime can run
//! today, because it needs no animation clock or gesture recogniser.

use super::{FrameworkState, StubOutcome};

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

/// `UIEdgeInsets`, defaulting to zero.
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

/// One optional `UIScrollViewDelegate` method.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DelegateMethod {
    DidScroll,
    WillBeginDragging,
    WillEndDragging,
    DidEndDragging,
    WillBeginDecelerating,
    DidEndDecelerating,
    DidScrollToTop,
    DidEndScrollingAnimation,
    WillBeginZooming,
    DidZoom,
    DidEndZooming,
    DidChangeAdjustedContentInset,
    ShouldScrollToTop,
}

impl DelegateMethod {
    fn bit(self) -> u16 {
        1 << (self as u16)
    }
}

/// Which optional delegate methods the guest delegate implements. UIKit sends
/// an optional method only when the delegate responds to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Responds {
    bits: u16,
}

impl Responds {
    /// A delegate that implements nothing.
    pub fn none() -> Self {
        Self { bits: 0 }
    }

    /// A delegate that implements every method in this module.
    pub fn all() -> Self {
        Self {
            bits: u16::MAX & ((1 << 13) - 1),
        }
    }

    pub fn with(mut self, method: DelegateMethod) -> Self {
        self.bits |= method.bit();
        self
    }

    pub fn responds(&self, method: DelegateMethod) -> bool {
        self.bits & method.bit() != 0
    }
}

/// One delivered delegate call, with the arguments UIKit passes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DelegateCall {
    DidScroll,
    WillBeginDragging,
    /// `target` is the value the delegate left in the writable
    /// `targetContentOffset` pointer.
    WillEndDragging {
        velocity: Point,
        target: Point,
    },
    DidEndDragging {
        will_decelerate: bool,
    },
    WillBeginDecelerating,
    DidEndDecelerating,
    DidScrollToTop,
    DidEndScrollingAnimation,
    WillBeginZooming {
        view: u64,
    },
    DidZoom,
    DidEndZooming {
        view: u64,
        scale: f64,
    },
    DidChangeAdjustedContentInset,
}

impl DelegateCall {
    /// The optional method this call is delivered through.
    pub fn method(&self) -> DelegateMethod {
        match self {
            Self::DidScroll => DelegateMethod::DidScroll,
            Self::WillBeginDragging => DelegateMethod::WillBeginDragging,
            Self::WillEndDragging { .. } => DelegateMethod::WillEndDragging,
            Self::DidEndDragging { .. } => DelegateMethod::DidEndDragging,
            Self::WillBeginDecelerating => DelegateMethod::WillBeginDecelerating,
            Self::DidEndDecelerating => DelegateMethod::DidEndDecelerating,
            Self::DidScrollToTop => DelegateMethod::DidScrollToTop,
            Self::DidEndScrollingAnimation => DelegateMethod::DidEndScrollingAnimation,
            Self::WillBeginZooming { .. } => DelegateMethod::WillBeginZooming,
            Self::DidZoom => DelegateMethod::DidZoom,
            Self::DidEndZooming { .. } => DelegateMethod::DidEndZooming,
            Self::DidChangeAdjustedContentInset => DelegateMethod::DidChangeAdjustedContentInset,
        }
    }
}

/// The guest delegate as far as this module needs it: which optional methods it
/// implements, what `scrollViewShouldScrollToTop:` returns, and what
/// `viewForZoomingInScrollView:` returns (`None` for nil or unimplemented, both
/// of which disable zooming).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Delegate {
    pub responds: Responds,
    /// The answer to `scrollViewShouldScrollToTop:`; ignored unless
    /// `responds` covers it, in which case an unimplemented method defaults to
    /// true as Apple documents.
    pub should_scroll_to_top: bool,
    pub view_for_zooming: Option<u64>,
}

impl Delegate {
    pub fn new(responds: Responds) -> Self {
        Self {
            responds,
            should_scroll_to_top: true,
            view_for_zooming: None,
        }
    }

    /// A delegate answering every method, with the given zoom view.
    pub fn with_zoom_view(view: u64) -> Self {
        Self {
            responds: Responds::all(),
            should_scroll_to_top: true,
            view_for_zooming: Some(view),
        }
    }

    pub fn should_scroll_to_top_answer(&self) -> bool {
        // "If the delegate doesn't implement this method, true is assumed."
        if self.responds.responds(DelegateMethod::ShouldScrollToTop) {
            self.should_scroll_to_top
        } else {
            true
        }
    }
}

/// A scroll view's state as far as its delegate can observe it.
#[derive(Debug, Clone, PartialEq)]
pub struct ScrollView {
    content_offset: Point,
    content_size: Size,
    bounds_size: Size,
    adjusted_inset: EdgeInsets,
    scrolls_to_top: bool,
    zoom_scale: f64,
    min_zoom_scale: f64,
    max_zoom_scale: f64,
    dragging: bool,
    decelerating: bool,
    zooming: bool,
    /// A `setContentOffset:animated:`-style animation is in flight, so its
    /// completion owes the delegate a `scrollViewDidEndScrollingAnimation:`.
    pending_animation: bool,
    delegate: Delegate,
}

impl ScrollView {
    pub fn new(bounds_size: Size, content_size: Size) -> Self {
        Self {
            content_offset: Point::default(),
            content_size,
            bounds_size,
            adjusted_inset: EdgeInsets::default(),
            scrolls_to_top: true,
            zoom_scale: 1.0,
            min_zoom_scale: 1.0,
            max_zoom_scale: 1.0,
            dragging: false,
            decelerating: false,
            zooming: false,
            pending_animation: false,
            delegate: Delegate::new(Responds::all()),
        }
    }

    pub fn set_delegate(&mut self, delegate: Delegate) {
        self.delegate = delegate;
    }

    pub fn delegate(&self) -> &Delegate {
        &self.delegate
    }

    pub fn content_offset(&self) -> Point {
        self.content_offset
    }

    pub fn content_size(&self) -> Size {
        self.content_size
    }

    pub fn set_content_size(&mut self, size: Size) {
        self.content_size = size;
    }

    pub fn bounds_size(&self) -> Size {
        self.bounds_size
    }

    pub fn set_bounds_size(&mut self, size: Size) {
        self.bounds_size = size;
    }

    pub fn adjusted_inset(&self) -> EdgeInsets {
        self.adjusted_inset
    }

    pub fn set_scrolls_to_top(&mut self, enabled: bool) {
        self.scrolls_to_top = enabled;
    }

    pub fn set_zoom_limits(&mut self, minimum: f64, maximum: f64) {
        self.min_zoom_scale = minimum;
        self.max_zoom_scale = maximum;
    }

    pub fn zoom_scale(&self) -> f64 {
        self.zoom_scale
    }

    pub fn is_dragging(&self) -> bool {
        self.dragging
    }

    pub fn is_decelerating(&self) -> bool {
        self.decelerating
    }

    /// The offset of the top of the content, which is where the content's
    /// origin sits once the top adjusted inset is accounted for.
    pub fn top_offset(&self) -> Point {
        Point::new(self.content_offset.x, -self.adjusted_inset.top)
    }

    fn push(&self, out: &mut Vec<DelegateCall>, call: DelegateCall) {
        if self.delegate.responds.responds(call.method()) {
            out.push(call);
        }
    }

    fn emit(&self, call: DelegateCall) -> Vec<DelegateCall> {
        let mut out = Vec::new();
        self.push(&mut out, call);
        out
    }

    /// The user's finger goes down and starts dragging. Delivers
    /// `scrollViewWillBeginDragging:` once per drag.
    pub fn begin_drag(&mut self) -> Vec<DelegateCall> {
        if self.dragging {
            return Vec::new();
        }
        self.dragging = true;
        self.decelerating = false;
        self.emit(DelegateCall::WillBeginDragging)
    }

    /// The content offset changes while the finger is down. Every change
    /// delivers `scrollViewDidScroll:`.
    pub fn drag_to(&mut self, offset: Point) -> Vec<DelegateCall> {
        if self.content_offset == offset {
            return Vec::new();
        }
        self.content_offset = offset;
        self.emit(DelegateCall::DidScroll)
    }

    /// The user's finger lifts after dragging.
    ///
    /// `adjust_target` is the delegate's chance to write the writable
    /// `targetContentOffset` pointer: whatever it returns is both what the
    /// delivered call reports and the offset deceleration will aim at.
    /// `will_decelerate` comes from the host gesture recognizer (UIKit's
    /// velocity thresholds are not documented).
    pub fn end_drag(
        &mut self,
        velocity: Point,
        target: Point,
        adjust_target: impl FnOnce(Point) -> Point,
        will_decelerate: bool,
    ) -> Vec<DelegateCall> {
        if !self.dragging {
            // A touch-up without a drag is not a drag-end event.
            return Vec::new();
        }
        self.dragging = false;
        let target = adjust_target(target);
        let mut out = Vec::new();
        self.push(
            &mut out,
            DelegateCall::WillEndDragging { velocity, target },
        );
        self.push(
            &mut out,
            DelegateCall::DidEndDragging { will_decelerate },
        );
        if will_decelerate {
            self.decelerating = true;
            self.push(&mut out, DelegateCall::WillBeginDecelerating);
        }
        out
    }

    /// The deceleration animation moves the content. Every change delivers
    /// `scrollViewDidScroll:`.
    pub fn decelerate_to(&mut self, offset: Point) -> Vec<DelegateCall> {
        if self.content_offset == offset {
            return Vec::new();
        }
        self.content_offset = offset;
        self.emit(DelegateCall::DidScroll)
    }

    /// Deceleration comes to rest. Delivers `scrollViewDidEndDecelerating:`
    /// only when the scroll view was actually decelerating.
    pub fn end_decelerating(&mut self) -> Vec<DelegateCall> {
        if !self.decelerating {
            return Vec::new();
        }
        self.decelerating = false;
        self.emit(DelegateCall::DidEndDecelerating)
    }

    /// A direct `contentOffset` set, or `setContentOffset:animated:`.
    ///
    /// A non-animated change delivers a single `scrollViewDidScroll:` and no
    /// animation-end callback. An animated change also delivers
    /// `scrollViewDidScroll:` now, marks the animation as in flight, and owes
    /// `scrollViewDidEndScrollingAnimation:` when
    /// [`Self::finish_scrolling_animation`] is called; the intermediate
    /// `scrollViewDidScroll:` callbacks of the animation come from
    /// [`Self::animation_step`].
    pub fn set_content_offset(&mut self, offset: Point, animated: bool) -> Vec<DelegateCall> {
        if animated {
            self.pending_animation = true;
            if self.content_offset == offset {
                // Nothing moved, but the animation was still requested and its
                // completion still owes the delegate its end callback.
                return Vec::new();
            }
            self.content_offset = offset;
            return self.emit(DelegateCall::DidScroll);
        }
        self.pending_animation = false;
        if self.content_offset == offset {
            return Vec::new();
        }
        self.content_offset = offset;
        self.emit(DelegateCall::DidScroll)
    }

    /// An intermediate frame of an animated scroll, which delivers
    /// `scrollViewDidScroll:` like any other offset change.
    pub fn animation_step(&mut self, offset: Point) -> Vec<DelegateCall> {
        if self.content_offset == offset {
            return Vec::new();
        }
        self.content_offset = offset;
        self.emit(DelegateCall::DidScroll)
    }

    /// The animated scroll finished. Delivers `scrollViewDidEndScrollingAnimation:`
    /// only when animations were requested; a plain offset change owes nothing.
    pub fn finish_scrolling_animation(&mut self) -> Vec<DelegateCall> {
        if !self.pending_animation {
            return Vec::new();
        }
        self.pending_animation = false;
        self.emit(DelegateCall::DidEndScrollingAnimation)
    }

    /// Whether an animated scroll is still in flight.
    pub fn is_scroll_animating(&self) -> bool {
        self.pending_animation
    }

    /// A tap on the status bar.
    ///
    /// Nothing happens when `scrollsToTop` is false, when the delegate answers
    /// false to `scrollViewShouldScrollToTop:`, or when the content is already
    /// at the top. Otherwise the content scrolls to the top — a
    /// `scrollViewDidScroll:` worth of movement — and the delegate gets
    /// `scrollViewDidScrollToTop:`.
    pub fn status_bar_tapped(&mut self) -> Vec<DelegateCall> {
        if !self.scrolls_to_top || !self.delegate.should_scroll_to_top_answer() {
            return Vec::new();
        }
        let top = self.top_offset();
        if self.content_offset == top {
            return Vec::new();
        }
        self.content_offset = top;
        let mut out = Vec::new();
        self.push(&mut out, DelegateCall::DidScroll);
        self.push(&mut out, DelegateCall::DidScrollToTop);
        out
    }

    /// A zoom gesture or animated zoom change begins.
    ///
    /// Zooming only occurs when the delegate supplies a view for
    /// `viewForZoomingInScrollView:`; with nil there is no zoom and therefore no
    /// callback.
    pub fn begin_zoom(&mut self) -> Vec<DelegateCall> {
        let Some(view) = self.delegate.view_for_zooming else {
            return Vec::new();
        };
        if self.zooming {
            return Vec::new();
        }
        self.zooming = true;
        self.emit(DelegateCall::WillBeginZooming { view })
    }

    /// The zoom scale changed during a zoom. The scale is clamped into the
    /// documented `minimumZoomScale ..= maximumZoomScale` range.
    pub fn zoom_to(&mut self, scale: f64) -> Vec<DelegateCall> {
        if self.delegate.view_for_zooming.is_none() {
            return Vec::new();
        }
        let clamped = scale.clamp(self.min_zoom_scale, self.max_zoom_scale);
        if clamped == self.zoom_scale {
            return Vec::new();
        }
        self.zoom_scale = clamped;
        self.emit(DelegateCall::DidZoom)
    }

    /// The zoom ended, a bounce animation settled, or an animated zoom change
    /// finished. Delivers `scrollViewDidEndZooming:withView:atScale:` even when
    /// the gesture did not change the scale, which Apple documents explicitly.
    pub fn end_zoom(&mut self) -> Vec<DelegateCall> {
        let Some(view) = self.delegate.view_for_zooming else {
            return Vec::new();
        };
        if !self.zooming {
            return Vec::new();
        }
        self.zooming = false;
        self.emit(DelegateCall::DidEndZooming {
            view,
            scale: self.zoom_scale,
        })
    }

    /// The adjusted content inset changed, for example after a safe-area or
    /// content-inset change. Delivers
    /// `scrollViewDidChangeAdjustedContentInset:` only on an actual change.
    pub fn set_adjusted_inset(&mut self, inset: EdgeInsets) -> Vec<DelegateCall> {
        if self.adjusted_inset == inset {
            return Vec::new();
        }
        self.adjusted_inset = inset;
        self.emit(DelegateCall::DidChangeAdjustedContentInset)
    }
}

/// The selector UIKit sends when the content offset changes.
const DID_SCROLL: &str = "scrollViewDidScroll:";

/// The synchronous `scrollViewDidScroll:` call owed to `delegate` after a scroll
/// view's offset moved.
///
/// `None` means there is nothing to call: there is no delegate, or the delegate
/// does not implement the optional method, which UIKit never sends. A `Some`
/// result is the guest call itself with UIKit's arguments — the delegate as the
/// receiver, the selector, and the scroll view as the sender — ready to be
/// returned from the dispatch arm that changed the offset, so the guest delegate
/// runs before that `setContentOffset:` returns.
pub(crate) fn did_scroll(
    g: &mut FrameworkState,
    scroll_view: u64,
    delegate: u64,
) -> Option<StubOutcome> {
    if delegate == 0 {
        return None;
    }
    let class = g.objc.object_class(delegate)?.to_owned();
    let imp = g.objc.lookup_guest_imp(&class, DID_SCROLL)?;
    let selector = g.objc.intern_selector(DID_SCROLL);
    Some(StubOutcome::CallGuestWithArgs(
        imp,
        [delegate, selector, scroll_view, 0, 0, 0, 0, 0],
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scroll_view() -> ScrollView {
        // A 320x480 viewport over 320x2000 content: a vertical list, the shape
        // a game's inventory or level-select screen uses.
        ScrollView::new(Size::new(320.0, 480.0), Size::new(320.0, 2000.0))
    }

    fn trace(calls: &[DelegateCall]) -> Vec<String> {
        calls
            .iter()
            .map(|call| format!("{:?}", call.method()))
            .collect()
    }

    #[test]
    fn drag_ordering_with_deceleration_matches_documentation() {
        let mut view = scroll_view();
        assert_eq!(trace(&view.begin_drag()), ["WillBeginDragging"]);
        assert_eq!(
            trace(&view.drag_to(Point::new(0.0, 40.0))),
            ["DidScroll"]
        );
        assert_eq!(
            trace(&view.drag_to(Point::new(0.0, 90.0))),
            ["DidScroll"]
        );
        let calls = view.end_drag(
            Point::new(0.0, 1.5),
            Point::new(0.0, 300.0),
            |target| target,
            true,
        );
        assert_eq!(
            trace(&calls),
            ["WillEndDragging", "DidEndDragging", "WillBeginDecelerating"]
        );
        // The velocity is passed through unchanged, in points per millisecond.
        assert_eq!(
            calls[0],
            DelegateCall::WillEndDragging {
                velocity: Point::new(0.0, 1.5),
                target: Point::new(0.0, 300.0),
            }
        );
        assert_eq!(
            calls[1],
            DelegateCall::DidEndDragging {
                will_decelerate: true
            }
        );
        assert_eq!(
            trace(&view.decelerate_to(Point::new(0.0, 180.0))),
            ["DidScroll"]
        );
        assert_eq!(trace(&view.end_decelerating()), ["DidEndDecelerating"]);
        // A second end without a deceleration in flight delivers nothing.
        assert!(view.end_decelerating().is_empty());
    }

    #[test]
    fn no_deceleration_skips_the_deceleration_callbacks() {
        let mut view = scroll_view();
        view.begin_drag();
        view.drag_to(Point::new(0.0, 30.0));
        let calls = view.end_drag(
            Point::new(0.0, 0.0),
            Point::new(0.0, 30.0),
            |target| target,
            false,
        );
        assert_eq!(
            trace(&calls),
            ["WillEndDragging", "DidEndDragging"],
            "isDecelerating false must not announce or end deceleration"
        );
        assert_eq!(
            calls[1],
            DelegateCall::DidEndDragging {
                will_decelerate: false
            }
        );
        assert!(!view.is_decelerating());
        // Nothing to end later.
        assert!(view.end_decelerating().is_empty());
    }

    #[test]
    fn delegate_can_rewrite_the_target_content_offset() {
        // The documented paging idiom: snap the target to a page boundary.
        let mut view = scroll_view();
        view.begin_drag();
        view.drag_to(Point::new(0.0, 150.0));
        let calls = view.end_drag(
            Point::new(0.0, 0.8),
            Point::new(0.0, 210.0),
            |target| Point::new(target.x, (target.y / 320.0).round() * 320.0),
            true,
        );
        assert_eq!(
            calls[0],
            DelegateCall::WillEndDragging {
                velocity: Point::new(0.0, 0.8),
                target: Point::new(0.0, 320.0),
            },
            "the delegate's rewritten target is what it must observe"
        );
    }

    #[test]
    fn direct_and_animated_offset_changes_differ_in_callbacks() {
        // Non-animated: a single scrollViewDidScroll:, no animation end.
        let mut direct = scroll_view();
        let calls = direct.set_content_offset(Point::new(0.0, 120.0), false);
        assert_eq!(trace(&calls), ["DidScroll"]);
        assert!(direct.finish_scrolling_animation().is_empty());
        // Setting the same offset again is not a change.
        assert!(direct
            .set_content_offset(Point::new(0.0, 120.0), false)
            .is_empty());

        // Animated: scroll callbacks during the animation, then exactly one
        // scrollViewDidEndScrollingAnimation: at the end.
        let mut animated = scroll_view();
        assert_eq!(
            trace(&animated.set_content_offset(Point::new(0.0, 400.0), true)),
            ["DidScroll"]
        );
        assert!(animated.is_scroll_animating());
        assert_eq!(
            trace(&animated.animation_step(Point::new(0.0, 260.0))),
            ["DidScroll"]
        );
        assert_eq!(
            trace(&animated.finish_scrolling_animation()),
            ["DidEndScrollingAnimation"]
        );
        assert!(!animated.is_scroll_animating());
        // A second completion delivers nothing.
        assert!(animated.finish_scrolling_animation().is_empty());
    }

    #[test]
    fn scroll_to_top_respects_the_documented_gates() {
        let mut view = scroll_view();
        view.set_content_offset(Point::new(0.0, 500.0), false);

        // Permitted: scroll to the top, then report it.
        assert_eq!(
            trace(&view.status_bar_tapped()),
            ["DidScroll", "DidScrollToTop"]
        );
        assert_eq!(view.content_offset(), Point::new(0.0, 0.0));

        // Already at the top: nothing happens.
        assert!(view.status_bar_tapped().is_empty());

        // scrollsToTop false: nothing happens even from a scrolled position.
        view.set_content_offset(Point::new(0.0, 500.0), false);
        view.set_scrolls_to_top(false);
        assert!(view.status_bar_tapped().is_empty());
        assert_eq!(view.content_offset(), Point::new(0.0, 500.0));

        // Delegate answers false: nothing happens.
        view.set_scrolls_to_top(true);
        let mut delegate = Delegate::new(Responds::all());
        delegate.should_scroll_to_top = false;
        view.set_delegate(delegate);
        assert!(view.status_bar_tapped().is_empty());

        // An unimplemented scrollViewShouldScrollToTop: defaults to true, so the
        // scroll to the top still happens; a delegate that implements nothing
        // observes nothing, because optional methods are only sent to a
        // delegate that responds to them.
        view.set_delegate(Delegate::new(Responds::none()));
        assert!(
            view.status_bar_tapped().is_empty(),
            "a delegate implementing no optional method is owed no callback"
        );
        assert_eq!(
            view.content_offset(),
            view.top_offset(),
            "the unimplemented shouldScrollToTop: default still scrolls to the top"
        );
    }

    #[test]
    fn zoom_requires_a_view_and_reports_end_even_without_scale_change() {
        let mut view = scroll_view();
        view.set_zoom_limits(1.0, 4.0);

        // No viewForZoomingInScrollView: value means no zooming at all.
        view.set_delegate(Delegate::new(Responds::all()));
        assert!(view.begin_zoom().is_empty());
        assert!(view.zoom_to(2.0).is_empty());
        assert!(view.end_zoom().is_empty());
        assert_eq!(view.zoom_scale(), 1.0);

        // With a zoom view: will begin, did zoom per change, did end.
        view.set_delegate(Delegate::with_zoom_view(0xabc));
        assert_eq!(
            view.begin_zoom(),
            vec![DelegateCall::WillBeginZooming { view: 0xabc }]
        );
        assert_eq!(trace(&view.zoom_to(2.0)), ["DidZoom"]);
        assert!(view.zoom_to(2.0).is_empty(), "no change, no callback");
        assert_eq!(
            view.end_zoom(),
            vec![DelegateCall::DidEndZooming {
                view: 0xabc,
                scale: 2.0
            }]
        );
        assert!(view.end_zoom().is_empty(), "zoom already ended");

        // A gesture that ends without changing the scale still reports its end.
        view.begin_zoom();
        assert_eq!(
            view.end_zoom(),
            vec![DelegateCall::DidEndZooming {
                view: 0xabc,
                scale: 2.0
            }]
        );
    }

    #[test]
    fn zoom_scale_is_clamped_into_the_configured_limits() {
        let mut view = scroll_view();
        view.set_zoom_limits(1.0, 3.0);
        view.set_delegate(Delegate::with_zoom_view(1));
        view.begin_zoom();
        assert_eq!(trace(&view.zoom_to(10.0)), ["DidZoom"]);
        assert_eq!(view.zoom_scale(), 3.0, "above maximumZoomScale");
        assert_eq!(trace(&view.zoom_to(0.1)), ["DidZoom"]);
        assert_eq!(view.zoom_scale(), 1.0, "below minimumZoomScale");
        // 5 clamps to the maximum, 3, which is a change from the current 1.0 and
        // therefore a `scrollViewDidZoom:` worth of movement.
        assert_eq!(trace(&view.zoom_to(5.0)), ["DidZoom"]);
        assert_eq!(view.zoom_scale(), 3.0, "clamped to maximumZoomScale");
    }

    #[test]
    fn adjusted_inset_callback_only_fires_on_change() {
        let mut view = scroll_view();
        assert!(view
            .set_adjusted_inset(EdgeInsets::default())
            .is_empty());
        assert_eq!(
            trace(&view.set_adjusted_inset(EdgeInsets::new(44.0, 0.0, 34.0, 0.0))),
            ["DidChangeAdjustedContentInset"]
        );
        assert!(view
            .set_adjusted_inset(EdgeInsets::new(44.0, 0.0, 34.0, 0.0))
            .is_empty());
        // The adjusted inset moves the top of the content.
        assert_eq!(view.top_offset(), Point::new(0.0, -44.0));
    }

    #[test]
    fn unimplemented_optional_methods_are_not_delivered() {
        let mut view = scroll_view();
        view.set_delegate(Delegate::new(
            Responds::none()
                .with(DelegateMethod::DidScroll)
                .with(DelegateMethod::DidEndZooming),
        ));
        view.set_delegate(Delegate {
            view_for_zooming: Some(7),
            ..view.delegate().clone()
        });
        assert!(view.begin_drag().is_empty(), "delegate has no willBegin");
        assert_eq!(trace(&view.drag_to(Point::new(0.0, 10.0))), ["DidScroll"]);
        let calls = view.end_drag(
            Point::new(0.0, 0.0),
            Point::new(0.0, 10.0),
            |target| target,
            false,
        );
        assert!(calls.is_empty(), "no willEnd/didEnd implemented");
        // Zoom end is implemented, so it is delivered while willBegin and
        // didZoom are not.
        view.begin_zoom();
        assert!(view.zoom_to(2.0).is_empty());
        assert_eq!(
            view.end_zoom(),
            vec![DelegateCall::DidEndZooming { view: 7, scale: 1.0 }]
        );
    }

    #[test]
    fn photo_viewer_scenario_produces_the_documented_callback_trace() {
        // A real guest shape: a map/photo view the user pans, flicks, lets
        // decelerate, then taps the status bar, then pinches and releases.
        let mut view = ScrollView::new(Size::new(390.0, 844.0), Size::new(1200.0, 900.0));
        view.set_delegate(Delegate::with_zoom_view(0x5150));
        view.set_zoom_limits(1.0, 5.0);
        let mut log: Vec<DelegateCall> = Vec::new();

        log.extend(view.begin_drag());
        log.extend(view.drag_to(Point::new(-60.0, -20.0)));
        log.extend(view.drag_to(Point::new(-120.0, -40.0)));
        log.extend(view.end_drag(
            Point::new(-0.9, -0.2),
            Point::new(-400.0, -120.0),
            |target| target,
            true,
        ));
        log.extend(view.decelerate_to(Point::new(-260.0, -80.0)));
        log.extend(view.end_decelerating());
        log.extend(view.status_bar_tapped());
        log.extend(view.begin_zoom());
        log.extend(view.zoom_to(2.5));
        log.extend(view.end_zoom());

        assert_eq!(
            trace(&log),
            [
                "WillBeginDragging",
                "DidScroll",
                "DidScroll",
                "WillEndDragging",
                "DidEndDragging",
                "WillBeginDecelerating",
                "DidScroll",
                "DidEndDecelerating",
                "DidScroll",
                "DidScrollToTop",
                "WillBeginZooming",
                "DidZoom",
                "DidEndZooming",
            ]
        );
        // Scroll-to-top lands on the top of the content, which keeps the
        // horizontal offset the pan left behind.
        assert_eq!(view.content_offset(), view.top_offset());
        assert_eq!(view.content_offset(), Point::new(-260.0, 0.0));
        assert_eq!(view.zoom_scale(), 2.5);
    }

    #[test]
    fn responds_bitmask_tracks_each_method_independently() {
        let none = Responds::none();
        assert!(!none.responds(DelegateMethod::DidScroll));
        let some = none
            .with(DelegateMethod::DidScroll)
            .with(DelegateMethod::DidScrollToTop);
        assert!(some.responds(DelegateMethod::DidScroll));
        assert!(some.responds(DelegateMethod::DidScrollToTop));
        assert!(!some.responds(DelegateMethod::DidEndZooming));
        let all = Responds::all();
        for method in [
            DelegateMethod::DidScroll,
            DelegateMethod::WillBeginDragging,
            DelegateMethod::WillEndDragging,
            DelegateMethod::DidEndDragging,
            DelegateMethod::WillBeginDecelerating,
            DelegateMethod::DidEndDecelerating,
            DelegateMethod::DidScrollToTop,
            DelegateMethod::DidEndScrollingAnimation,
            DelegateMethod::WillBeginZooming,
            DelegateMethod::DidZoom,
            DelegateMethod::DidEndZooming,
            DelegateMethod::DidChangeAdjustedContentInset,
            DelegateMethod::ShouldScrollToTop,
        ] {
            assert!(all.responds(method), "missing {method:?} in Responds::all");
        }
    }

    #[test]
    fn did_scroll_calls_the_delegates_real_imp_with_the_scroll_view_as_sender() {
        // The wired path: a delegate class that implements the optional method
        // resolves to a guest IMP, so the delivery is a real guest call.
        const IMP: u64 = 0x7000;
        let mut g = FrameworkState::new();
        let handle = g
            .objc
            .register_class("FixtureScrollDelegate", Some("NSObject"), Vec::new());
        let selector = g.objc.intern_selector("scrollViewDidScroll:");
        assert!(g.objc.add_method(handle, selector, IMP));
        let delegate = g.objc.alloc_object("FixtureScrollDelegate");
        assert_eq!(
            did_scroll(&mut g, 0x2000, delegate),
            Some(StubOutcome::CallGuestWithArgs(
                IMP,
                [delegate, selector, 0x2000, 0, 0, 0, 0, 0]
            ))
        );
        // A nil delegate, and a delegate that does not implement the optional
        // method, are both owed nothing — UIKit never sends it to them.
        assert!(did_scroll(&mut g, 0x2000, 0).is_none());
        let plain = g.objc.alloc_object("NSString");
        assert!(did_scroll(&mut g, 0x2000, plain).is_none());
    }
}
