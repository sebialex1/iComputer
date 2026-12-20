//! `UIPageControl`: page count, current page pinning, deferred display, and the
//! one-page-per-tap rule.
//!
//! Documented behaviour this encodes:
//! - `numberOfPages` defaults to `0` and is "the number of pages for the page
//!   control to show as dots".
//! - `currentPage` defaults to `0`, and "values outside the possible range are
//!   pinned to either 0 or `numberOfPages` minus 1".
//! - `hidesForSinglePage` defaults to `false`; `true` hides the control when
//!   there is only one page.
//! - `defersCurrentPageDisplay` defaults to `false`. With `true`, a tap-driven
//!   page change is held back until `updateCurrentPageDisplay()` is called; with
//!   `false` the indicator updates immediately and `updateCurrentPageDisplay()`
//!   is ignored. Setting `currentPage` directly updates the indicator
//!   immediately either way.
//! - "The page control advances only one page in either direction."
//!
//! What this is not: a rendered control. This runtime has no view hierarchy and
//! no UIKit drawing, so the dot strip cannot be drawn or screenshotted. This
//! module holds the state a renderer would read (`displayed_page`,
//! `is_hidden`, `number_of_pages`) and the value-changed events a target/action
//! would receive. The rendering half is recorded as a blocker rather than faked.

/// What a page control tells its target when the user changes the page.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Event {
    /// `UIControlEventValueChanged` with the new `currentPage`.
    ValueChanged(i64),
}

/// The state of one page control.
#[derive(Debug, Clone)]
pub struct PageControl {
    number_of_pages: i64,
    current: i64,
    displayed: i64,
    hides_for_single_page: bool,
    defers_display: bool,
    events: Vec<Event>,
}

impl Default for PageControl {
    fn default() -> Self {
        Self::new()
    }
}

impl PageControl {
    /// A fresh control with UIKit's defaults: no pages, page 0 current, single
    /// pages shown, immediate display.
    pub fn new() -> Self {
        Self {
            number_of_pages: 0,
            current: 0,
            displayed: 0,
            hides_for_single_page: false,
            defers_display: false,
            events: Vec::new(),
        }
    }

    pub fn number_of_pages(&self) -> i64 {
        self.number_of_pages
    }

    /// `-currentPage`: the page the control considers current, which is what a
    /// target/action reads. This can run ahead of `displayed_page` while
    /// `defersCurrentPageDisplay` is on.
    pub fn current_page(&self) -> i64 {
        self.current
    }

    /// The page the indicator actually shows. Equal to `current_page` unless a
    /// deferred update is pending.
    pub fn displayed_page(&self) -> i64 {
        self.displayed
    }

    pub fn hides_for_single_page(&self) -> bool {
        self.hides_for_single_page
    }

    pub fn defers_current_page_display(&self) -> bool {
        self.defers_display
    }

    /// `-setNumberOfPages:`. The current page is pinned into the new range, and
    /// the indicator follows immediately: this is a model change, not a user
    /// interaction, so it sends no value-changed event.
    pub fn set_number_of_pages(&mut self, pages: i64) {
        self.number_of_pages = pages.max(0);
        self.current = self.pin(self.current);
        self.displayed = self.current;
    }

    /// `-setCurrentPage:`. Pinned to the possible range, and the indicator is
    /// updated immediately even when `defersCurrentPageDisplay` is on —
    /// deferral applies to tap-driven changes, not to direct assignments.
    pub fn set_current_page(&mut self, page: i64) {
        self.current = self.pin(page);
        self.displayed = self.current;
    }

    /// `-setHidesForSinglePage:`.
    pub fn set_hides_for_single_page(&mut self, hides: bool) {
        self.hides_for_single_page = hides;
    }

    /// `-setDefersCurrentPageDisplay:`. Turning deferral off resolves any
    /// pending indicator update, because the display is then always current.
    pub fn set_defers_current_page_display(&mut self, defers: bool) {
        self.defers_display = defers;
        if !defers {
            self.displayed = self.current;
        }
    }

    /// `-isHidden` as far as the page control itself decides: it hides itself
    /// when `hidesForSinglePage` is set and there is at most one page.
    pub fn is_hidden(&self) -> bool {
        self.hides_for_single_page && self.number_of_pages <= 1
    }

    /// A tap on the control. It "advances only one page in either direction", so
    /// a tap at either end moves by one and stops; there is no wrapping.
    ///
    /// Returns the new `currentPage`. Fires value-changed, and updates the
    /// indicator unless the display is deferred.
    pub fn tap_next(&mut self) -> i64 {
        self.tap(1)
    }

    /// A tap that moves back one page.
    pub fn tap_previous(&mut self) -> i64 {
        self.tap(-1)
    }

    fn tap(&mut self, step: i64) -> i64 {
        if self.number_of_pages <= 0 {
            return self.current;
        }
        let next = self.pin(self.current + step);
        if next == self.current {
            // A tap at either end changes nothing, so there is nothing to send.
            return self.current;
        }
        self.current = next;
        if !self.defers_display {
            self.displayed = next;
        }
        self.events.push(Event::ValueChanged(next));
        next
    }

    /// `-updateCurrentPageDisplay`: makes the indicator match `currentPage`.
    /// Ignored (returns `false`) when `defersCurrentPageDisplay` is off, because
    /// the indicator is already current.
    pub fn update_current_page_display(&mut self) -> bool {
        if !self.defers_display {
            return false;
        }
        self.displayed = self.current;
        true
    }

    /// True while a tap-driven page change is waiting for
    /// `update_current_page_display`.
    pub fn has_pending_display_update(&self) -> bool {
        self.displayed != self.current
    }

    /// Drains the recorded events in order.
    pub fn take_events(&mut self) -> Vec<Event> {
        std::mem::take(&mut self.events)
    }

    /// UIKit pins out-of-range values "to either 0 or `numberOfPages` minus 1".
    fn pin(&self, page: i64) -> i64 {
        let last = (self.number_of_pages - 1).max(0);
        page.clamp(0, last)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_uikit() {
        let control = PageControl::new();
        assert_eq!(control.number_of_pages(), 0);
        assert_eq!(control.current_page(), 0);
        assert_eq!(control.displayed_page(), 0);
        assert!(!control.hides_for_single_page());
        assert!(!control.defers_current_page_display());
        // One page or none: not hidden, because hidesForSinglePage is off.
        assert!(!control.is_hidden());
        // No pages means no taps to answer.
        let mut control = control;
        assert_eq!(control.tap_next(), 0);
        assert!(control.take_events().is_empty());
    }

    #[test]
    fn current_page_is_pinned_to_the_possible_range() {
        let mut control = PageControl::new();
        control.set_number_of_pages(5);
        control.set_current_page(3);
        assert_eq!(control.current_page(), 3);
        // Past the last page: pinned to numberOfPages - 1.
        control.set_current_page(99);
        assert_eq!(control.current_page(), 4);
        assert_eq!(control.displayed_page(), 4);
        // Below the first page: pinned to 0.
        control.set_current_page(-7);
        assert_eq!(control.current_page(), 0);
        assert_eq!(control.displayed_page(), 0);
        // Direct assignment never fires value-changed.
        assert!(control.take_events().is_empty());
    }

    #[test]
    fn shrinking_the_page_count_pins_the_current_page_and_sends_nothing() {
        let mut control = PageControl::new();
        control.set_number_of_pages(10);
        control.set_current_page(8);
        assert_eq!(control.current_page(), 8);
        control.set_number_of_pages(5);
        assert_eq!(control.current_page(), 4);
        assert_eq!(control.displayed_page(), 4);
        control.take_events();
        control.set_number_of_pages(0);
        assert_eq!(control.current_page(), 0);
        assert!(control.take_events().is_empty());
    }

    #[test]
    fn a_tap_advances_exactly_one_page_and_stops_at_the_ends() {
        let mut control = PageControl::new();
        control.set_number_of_pages(3);
        assert_eq!(control.tap_next(), 1);
        assert_eq!(control.tap_next(), 2);
        // At the last page a further tap changes nothing and fires nothing.
        control.take_events();
        assert_eq!(control.tap_next(), 2);
        assert!(control.take_events().is_empty());
        assert_eq!(control.tap_previous(), 1);
        assert_eq!(control.take_events(), vec![Event::ValueChanged(1)]);
        assert_eq!(control.tap_previous(), 0);
        control.take_events();
        // At the first page, back does nothing.
        assert_eq!(control.tap_previous(), 0);
        assert!(control.take_events().is_empty());
    }

    #[test]
    fn the_indicator_follows_a_tap_immediately_by_default() {
        let mut control = PageControl::new();
        control.set_number_of_pages(4);
        control.tap_next();
        assert_eq!(control.current_page(), 1);
        assert_eq!(control.displayed_page(), 1);
        assert!(!control.has_pending_display_update());
        // updateCurrentPageDisplay is ignored when the display is not deferred.
        assert!(!control.update_current_page_display());
    }

    #[test]
    fn a_deferred_tap_holds_the_indicator_until_the_update_call() {
        let mut control = PageControl::new();
        control.set_number_of_pages(4);
        control.set_defers_current_page_display(true);
        control.tap_next();
        // The value a target reads moves at once; the dot strip does not.
        assert_eq!(control.current_page(), 1);
        assert_eq!(control.displayed_page(), 0);
        assert!(control.has_pending_display_update());
        assert!(control.update_current_page_display());
        assert_eq!(control.displayed_page(), 1);
        assert!(!control.has_pending_display_update());
    }

    #[test]
    fn a_direct_assignment_updates_the_indicator_even_when_deferred() {
        let mut control = PageControl::new();
        control.set_number_of_pages(4);
        control.set_defers_current_page_display(true);
        control.set_current_page(3);
        assert_eq!(control.current_page(), 3);
        assert_eq!(control.displayed_page(), 3);
        assert!(!control.has_pending_display_update());
        // Turning deferral off also resolves anything pending.
        control.tap_previous();
        assert_eq!(control.displayed_page(), 3);
        assert!(control.has_pending_display_update());
        control.set_defers_current_page_display(false);
        assert_eq!(control.displayed_page(), 2);
        assert!(!control.has_pending_display_update());
    }

    #[test]
    fn hides_for_single_page_hides_only_at_one_page_or_fewer() {
        let mut control = PageControl::new();
        control.set_hides_for_single_page(true);
        assert!(control.is_hidden());
        control.set_number_of_pages(1);
        assert!(control.is_hidden());
        control.set_number_of_pages(2);
        assert!(!control.is_hidden());
        control.set_number_of_pages(0);
        assert!(control.is_hidden());
        control.set_hides_for_single_page(false);
        assert!(!control.is_hidden());
    }
}

// ---- crate-side dispatch (called from the lib.rs message chain) ----

use super::*;
use std::sync::{Mutex, OnceLock};

/// The class this module answers. Subclasses are included, so a guest's own
/// `UIPageControl` subclass reaches the same state.
const DISPATCH_CLASS: &str = "UIPageControl";

/// Selectors this module implements. Anything else falls through to the shared
/// dispatch untouched, and no state is created for it.
const SELECTORS: &[&str] = &[
    "numberOfPages",
    "setNumberOfPages:",
    "currentPage",
    "setCurrentPage:",
    "hidesForSinglePage",
    "setHidesForSinglePage:",
    "defersCurrentPageDisplay",
    "setDefersCurrentPageDisplay:",
    "updateCurrentPageDisplay",
];

fn registry() -> &'static Mutex<std::collections::HashMap<u64, PageControl>> {
    static STATE: OnceLock<Mutex<std::collections::HashMap<u64, PageControl>>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}

/// Drops every control, so a fresh guest run cannot read the previous run's
/// page count.
pub(super) fn reset() {
    let mut guard = registry().lock().unwrap_or_else(|p| p.into_inner());
    guard.clear();
}

/// Answers `UIPageControl` instance selectors and returns `None` for every other
/// receiver or selector.
pub(super) fn instance_message(
    g: &mut FrameworkState,
    receiver: u64,
    sel: &str,
    a: &StubArgs,
) -> Option<StubOutcome> {
    if !g
        .objc
        .is_subclass_of(g.objc.object_class(receiver)?, DISPATCH_CLASS)
    {
        return None;
    }
    if !SELECTORS.contains(&sel) {
        return None;
    }
    let mut guard = registry().lock().unwrap_or_else(|p| p.into_inner());
    let control = guard.entry(receiver).or_insert_with(PageControl::new);
    Some(match sel {
        "numberOfPages" => StubOutcome::Return(control.number_of_pages() as u64),
        "setNumberOfPages:" => {
            control.set_number_of_pages(a.args[2] as i64);
            StubOutcome::Return(0)
        }
        "currentPage" => StubOutcome::Return(control.current_page() as u64),
        "setCurrentPage:" => {
            control.set_current_page(a.args[2] as i64);
            StubOutcome::Return(0)
        }
        "hidesForSinglePage" => StubOutcome::Return(u64::from(control.hides_for_single_page())),
        "setHidesForSinglePage:" => {
            control.set_hides_for_single_page(a.args[2] != 0);
            StubOutcome::Return(0)
        }
        "defersCurrentPageDisplay" => {
            StubOutcome::Return(u64::from(control.defers_current_page_display()))
        }
        "setDefersCurrentPageDisplay:" => {
            control.set_defers_current_page_display(a.args[2] != 0);
            StubOutcome::Return(0)
        }
        "updateCurrentPageDisplay" => {
            StubOutcome::Return(u64::from(control.update_current_page_display()))
        }
        _ => return None,
    })
}
