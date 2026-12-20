//! `UISegmentedControl`: documented selection, segment and width semantics.
//!
//! Documented behaviour this encodes:
//!
//! * `selectedSegmentIndex` "identifies the selected segment that the user last
//!   touched", and "the default value is `noSegment` (no segment selected) until
//!   the user touches a segment". Setting it to `-1` turns the selection off, so
//!   `noSegment` is `-1` and a control with no user interaction reports it.
//! * "`UISegmentedControl` ignores this property when `isMomentary` is `true`",
//!   and with `isMomentary` true "segments in the control don't show selected
//!   state and don't update the value of `selectedSegmentIndex` after tracking
//!   ends". So in momentary mode no selection is observable, whatever was
//!   assigned before.
//! * `setWidth:forSegmentAt:` / `widthForSegment:` require an index "between 0
//!   and the number of segments minus 1" and "the segmented control pins values
//!   exceeding this upper range to the last segment"; a width of `0.0` means
//!   "`UISegmentedControl` automatically sizes the segment". The same pinning is
//!   documented for `isEnabledForSegment:`/`setEnabled:forSegmentAt:`, whose
//!   segments are enabled by default.
//! * `apportionsSegmentWidthsByContent` is `false` by default, and when true the
//!   control adjusts "segments whose width value is `0`" to their content widths.
//! * A segmented control is "a linear set of two or more segments", each of
//!   which functions as a button, so a touch is per segment and a disabled
//!   segment is not a button.
//!
//! Points Apple does not document are marked `DECISION` and chosen to be the
//! least surprising reading rather than a guess dressed up as fact:
//!
//! - An index below 0 other than `noSegment`, or an index past the last segment,
//!   assigned to `selectedSegmentIndex` is not applied. Apple documents pinning
//!   only for the width and enabled accessors, and documents `-1` as the single
//!   "no selection" value, so silently pinning a selection to the last segment
//!   would invent behaviour in the one place where being wrong changes what the
//!   app displays.
//! - Touching an enabled segment fires the control's action even when it is
//!   already selected. A segmented control is a set of buttons, and a button
//!   press is an event; a disabled segment fires nothing and selects nothing.
//! - Removing segments leaves the selection on its segment when that segment
//!   still exists, and clears it to `noSegment` when the selected index no
//!   longer exists. Apple documents no re-selection rule, and keeping an index
//!   past the end would make `selectedSegmentIndex` point at nothing.
//! - Auto-sized widths are reported as [`SegmentWidth::Auto`] and left to the
//!   layout layer. Turning "width 0" into a number needs font metrics this
//!   runtime does not have for a guest string, so no number is fabricated here.
//!
//! Not implemented: guest dispatch. No `UISegmentedControl` class is registered
//! and `ViewKind` has no segmented variant, so there is no receiver for a guest
//! message and nothing this model could be wired to yet. That is stated as the
//! blocker rather than covered with a stub class that would look alive.

/// `UISegmentedControl.noSegment`: the documented value for "no selected
/// segment", which is also the default.
pub const NO_SEGMENT: i64 = -1;

/// A segment's width as the control resolves it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SegmentWidth {
    /// Width `0.0`: the control sizes the segment itself.
    Auto,
    /// An explicit width in points.
    Fixed(f64),
}

#[derive(Debug, Clone, PartialEq)]
struct Segment {
    title: String,
    enabled: bool,
    /// `0.0` means auto, as documented.
    width: f64,
}

/// What an assignment to `selectedSegmentIndex` did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Selection {
    /// Applied and changed the selection.
    Changed,
    /// Applied but the segment was already selected.
    Unchanged,
    /// Momentary controls ignore the property, as documented.
    IgnoredMomentary,
    /// Not a segment index and not `noSegment`; left unchanged (`DECISION`).
    IgnoredOutOfRange,
}

/// What a user touch on one segment did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tap {
    /// Whether the control's action fires (an enabled segment was pressed).
    pub acted: bool,
    /// Whether the visible selection changed.
    pub selection_changed: bool,
}

/// A segmented control's state.
#[derive(Debug, Clone, PartialEq)]
pub struct SegmentedControl {
    segments: Vec<Segment>,
    selected: i64,
    momentary: bool,
    apportions: bool,
}

impl SegmentedControl {
    /// A control with `titles` as its segments. Selection starts at
    /// `noSegment`, the documented default before any touch.
    pub fn new<I, S>(titles: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            segments: titles
                .into_iter()
                .map(|title| Segment {
                    title: title.into(),
                    enabled: true,
                    width: 0.0,
                })
                .collect(),
            selected: NO_SEGMENT,
            momentary: false,
            apportions: false,
        }
    }

    pub fn number_of_segments(&self) -> usize {
        self.segments.len()
    }

    /// The documented `selectedSegmentIndex`. In momentary mode the property is
    /// ignored, so nothing is selected and `noSegment` is reported.
    pub fn selected_segment_index(&self) -> i64 {
        if self.momentary {
            NO_SEGMENT
        } else {
            self.selected
        }
    }

    pub fn is_momentary(&self) -> bool {
        self.momentary
    }

    pub fn set_momentary(&mut self, momentary: bool) {
        self.momentary = momentary;
    }

    pub fn apportions_segment_widths_by_content(&self) -> bool {
        self.apportions
    }

    pub fn set_apportions_segment_widths_by_content(&mut self, apportions: bool) {
        self.apportions = apportions;
    }

    /// Assign `selectedSegmentIndex`, applying the documented `-1` "turn the
    /// selection off" case and the documented momentary-mode ignore.
    pub fn set_selected_segment_index(&mut self, index: i64) -> Selection {
        if self.momentary {
            return Selection::IgnoredMomentary;
        }
        if index == NO_SEGMENT {
            let changed = self.selected != NO_SEGMENT;
            self.selected = NO_SEGMENT;
            return if changed {
                Selection::Changed
            } else {
                Selection::Unchanged
            };
        }
        if index < 0 || index as usize >= self.segments.len() {
            return Selection::IgnoredOutOfRange;
        }
        if self.selected == index {
            Selection::Unchanged
        } else {
            self.selected = index;
            Selection::Changed
        }
    }

    /// A user touch on `index`.
    ///
    /// A disabled segment is not a button, so it neither fires the action nor
    /// changes the selection. A momentary control fires the action but never
    /// shows or records a selection.
    pub fn touch(&mut self, index: usize) -> Tap {
        let Some(segment) = self.segments.get(index) else {
            return Tap {
                acted: false,
                selection_changed: false,
            };
        };
        if !segment.enabled {
            return Tap {
                acted: false,
                selection_changed: false,
            };
        }
        if self.momentary {
            return Tap {
                acted: true,
                selection_changed: false,
            };
        }
        let changed = self.selected != index as i64;
        self.selected = index as i64;
        Tap {
            acted: true,
            selection_changed: changed,
        }
    }

    pub fn title_for_segment(&self, index: usize) -> Option<&str> {
        self.segments
            .get(index)
            .map(|segment| segment.title.as_str())
    }

    /// `insertSegmentWithTitle:atIndex:animated:`. An index past the end appends,
    /// which is what inserting at the count means; a selection at or after the
    /// insertion point moves with its segment so it keeps pointing at the same
    /// title rather than at its neighbour.
    pub fn insert_segment(&mut self, title: &str, index: usize) {
        let index = index.min(self.segments.len());
        self.segments.insert(
            index,
            Segment {
                title: title.to_owned(),
                enabled: true,
                width: 0.0,
            },
        );
        if self.selected != NO_SEGMENT && self.selected >= index as i64 {
            self.selected += 1;
        }
    }

    /// `removeSegmentAtIndex:animated:`. Removing the selected segment clears the
    /// selection (`DECISION`), as does any removal that leaves the selected index
    /// past the end.
    pub fn remove_segment(&mut self, index: usize) -> bool {
        if index >= self.segments.len() {
            return false;
        }
        self.segments.remove(index);
        if self.selected == index as i64 {
            self.selected = NO_SEGMENT;
        } else if self.selected != NO_SEGMENT && self.selected > index as i64 {
            self.selected -= 1;
        }
        if self.selected as usize >= self.segments.len() {
            self.selected = NO_SEGMENT;
        }
        true
    }

    /// `removeAllSegments`: no segment can remain selected.
    pub fn remove_all_segments(&mut self) {
        self.segments.clear();
        self.selected = NO_SEGMENT;
    }

    /// `widthForSegmentAtIndex:`, with the documented pin of an out-of-range
    /// index to the last segment. A negative index has no documented meaning and
    /// returns `None` instead of a pinned answer.
    pub fn width_for_segment(&self, index: i64) -> Option<SegmentWidth> {
        let index = self.pin(index)?;
        let width = self.segments[index].width;
        Some(if width == 0.0 {
            SegmentWidth::Auto
        } else {
            SegmentWidth::Fixed(width)
        })
    }

    /// `setWidth:forSegmentAtIndex:`. `0.0` restores automatic sizing.
    pub fn set_width_for_segment(&mut self, width: f64, index: i64) -> bool {
        let Some(index) = self.pin(index) else {
            return false;
        };
        // A negative width has no documented meaning; the control sizes segments
        // from zero upward, so it is rejected rather than stored.
        if !(width >= 0.0) {
            return false;
        }
        self.segments[index].width = width;
        true
    }

    /// `isEnabledForSegmentAtIndex:`. Segments are enabled by default.
    pub fn is_enabled_for_segment(&self, index: i64) -> Option<bool> {
        let index = self.pin(index)?;
        Some(self.segments[index].enabled)
    }

    pub fn set_enabled_for_segment(&mut self, enabled: bool, index: i64) -> bool {
        let Some(index) = self.pin(index) else {
            return false;
        };
        self.segments[index].enabled = enabled;
        // A disabled segment cannot stay selected and visible as selected; the
        // documented enabled/disabled distinction is about whether the segment
        // responds, so the selection is cleared rather than left on a dead
        // segment. Apple does not document this case, hence the explicit choice.
        if !enabled && self.selected == index as i64 {
            self.selected = NO_SEGMENT;
        }
        true
    }

    /// The documented pin: "the segmented control pins values exceeding this
    /// upper range to the last segment". Lower out-of-range values have no
    /// documented mapping and are refused.
    fn pin(&self, index: i64) -> Option<usize> {
        if self.segments.is_empty() || index < 0 {
            return None;
        }
        Some((index as usize).min(self.segments.len() - 1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn control() -> SegmentedControl {
        SegmentedControl::new(["Day", "Week", "Month"])
    }

    #[test]
    fn a_fresh_control_has_no_selected_segment() {
        let control = control();
        assert_eq!(control.selected_segment_index(), NO_SEGMENT);
        assert_eq!(NO_SEGMENT, -1);
        assert_eq!(control.number_of_segments(), 3);
        assert!(!control.is_momentary());
        assert!(!control.apportions_segment_widths_by_content());
    }

    #[test]
    fn assigning_a_segment_selects_it_and_minus_one_clears_it() {
        let mut control = control();
        assert_eq!(control.set_selected_segment_index(1), Selection::Changed);
        assert_eq!(control.selected_segment_index(), 1);
        assert_eq!(control.set_selected_segment_index(1), Selection::Unchanged);
        // Documented: "Set this property to -1 to turn off the current selection."
        assert_eq!(control.set_selected_segment_index(-1), Selection::Changed);
        assert_eq!(control.selected_segment_index(), NO_SEGMENT);
    }

    #[test]
    fn an_index_past_the_end_is_not_pinned_into_a_selection() {
        let mut control = control();
        control.set_selected_segment_index(0);
        assert_eq!(
            control.set_selected_segment_index(99),
            Selection::IgnoredOutOfRange
        );
        assert_eq!(control.selected_segment_index(), 0);
        assert_eq!(
            control.set_selected_segment_index(-7),
            Selection::IgnoredOutOfRange
        );
        assert_eq!(control.selected_segment_index(), 0);
    }

    #[test]
    fn momentary_ignores_the_property_and_keeps_no_selection() {
        let mut control = control();
        control.set_selected_segment_index(2);
        control.set_momentary(true);
        // Documented: the property is ignored while momentary.
        assert_eq!(control.selected_segment_index(), NO_SEGMENT);
        assert_eq!(
            control.set_selected_segment_index(1),
            Selection::IgnoredMomentary
        );
        assert_eq!(control.selected_segment_index(), NO_SEGMENT);
    }

    #[test]
    fn tapping_selects_and_fires_the_action() {
        let mut control = control();
        let tap = control.touch(2);
        assert!(tap.acted);
        assert!(tap.selection_changed);
        assert_eq!(control.selected_segment_index(), 2);
        // A second press on the same segment is still a button press.
        let again = control.touch(2);
        assert!(again.acted);
        assert!(!again.selection_changed);
    }

    #[test]
    fn a_momentary_tap_fires_without_selecting() {
        let mut control = control();
        control.set_momentary(true);
        let tap = control.touch(1);
        assert!(tap.acted);
        assert!(!tap.selection_changed);
        assert_eq!(control.selected_segment_index(), NO_SEGMENT);
    }

    #[test]
    fn a_disabled_segment_is_not_a_button() {
        let mut control = control();
        assert_eq!(control.is_enabled_for_segment(1), Some(true));
        assert!(control.set_enabled_for_segment(false, 1));
        assert_eq!(control.is_enabled_for_segment(1), Some(false));
        let tap = control.touch(1);
        assert!(!tap.acted);
        assert!(!tap.selection_changed);
        assert_eq!(control.selected_segment_index(), NO_SEGMENT);
    }

    #[test]
    fn disabling_the_selected_segment_clears_the_selection() {
        let mut control = control();
        control.set_selected_segment_index(1);
        control.set_enabled_for_segment(false, 1);
        assert_eq!(control.selected_segment_index(), NO_SEGMENT);
    }

    #[test]
    fn a_zero_width_means_automatic_and_a_past_end_index_pins_to_the_last() {
        let mut control = control();
        assert_eq!(control.width_for_segment(0), Some(SegmentWidth::Auto));
        assert!(control.set_width_for_segment(72.0, 0));
        assert_eq!(
            control.width_for_segment(0),
            Some(SegmentWidth::Fixed(72.0))
        );
        // Documented pin: values exceeding the upper range go to the last segment.
        assert_eq!(control.width_for_segment(99), Some(SegmentWidth::Auto));
        // The last segment was still auto, and the write above hit it.
        assert_eq!(control.width_for_segment(2), Some(SegmentWidth::Auto));
        assert!(control.set_width_for_segment(10.0, 99));
        assert_eq!(
            control.width_for_segment(2),
            Some(SegmentWidth::Fixed(10.0))
        );
        // A negative index has no documented meaning; nothing is pinned.
        assert_eq!(control.width_for_segment(-1), None);
        assert!(!control.set_width_for_segment(5.0, -1));
        assert!(!control.set_width_for_segment(-5.0, 0));
    }

    #[test]
    fn enabled_state_pins_out_of_range_but_not_below_zero() {
        let mut control = control();
        assert!(control.set_enabled_for_segment(false, 99));
        assert_eq!(control.is_enabled_for_segment(2), Some(false));
        assert_eq!(control.is_enabled_for_segment(0), Some(true));
        assert_eq!(control.is_enabled_for_segment(-1), None);
    }

    #[test]
    fn inserting_before_the_selection_moves_the_selection_with_its_title() {
        let mut control = control();
        control.set_selected_segment_index(1);
        assert_eq!(control.title_for_segment(1), Some("Week"));
        control.insert_segment("Hour", 0);
        assert_eq!(control.number_of_segments(), 4);
        assert_eq!(control.selected_segment_index(), 2);
        assert_eq!(control.title_for_segment(2), Some("Week"));
    }

    #[test]
    fn inserting_after_the_selection_leaves_it_alone() {
        let mut control = control();
        control.set_selected_segment_index(0);
        control.insert_segment("Year", 3);
        assert_eq!(control.number_of_segments(), 4);
        assert_eq!(control.selected_segment_index(), 0);
        // Inserting past the end appends rather than failing.
        control.insert_segment("Era", 99);
        assert_eq!(control.title_for_segment(4), Some("Era"));
    }

    #[test]
    fn removing_the_selected_segment_clears_the_selection() {
        let mut control = control();
        control.set_selected_segment_index(1);
        assert!(control.remove_segment(1));
        assert_eq!(control.number_of_segments(), 2);
        assert_eq!(control.selected_segment_index(), NO_SEGMENT);
        assert!(!control.remove_segment(9));
    }

    #[test]
    fn removing_before_the_selection_keeps_it_on_the_same_title() {
        let mut control = control();
        control.set_selected_segment_index(2);
        assert!(control.remove_segment(0));
        assert_eq!(control.selected_segment_index(), 1);
        assert_eq!(control.title_for_segment(1), Some("Month"));
    }

    #[test]
    fn removing_all_segments_clears_the_selection() {
        let mut control = control();
        control.set_selected_segment_index(1);
        control.remove_all_segments();
        assert_eq!(control.number_of_segments(), 0);
        assert_eq!(control.selected_segment_index(), NO_SEGMENT);
        assert_eq!(
            control.set_selected_segment_index(0),
            Selection::IgnoredOutOfRange
        );
    }

    #[test]
    fn apportioning_flag_defaults_off_and_round_trips() {
        let mut control = control();
        assert!(!control.apportions_segment_widths_by_content());
        control.set_apportions_segment_widths_by_content(true);
        assert!(control.apportions_segment_widths_by_content());
        // The flag does not change a resolved width on its own: a zero width
        // stays Auto, since the number needs font metrics this model lacks.
        assert_eq!(control.width_for_segment(0), Some(SegmentWidth::Auto));
    }
}

// ---- crate-side dispatch (called from the lib.rs message chain) ----

use super::*;
use std::sync::{Mutex, OnceLock};

/// The class this module answers, subclasses included.
const DISPATCH_CLASS: &str = "UISegmentedControl";

const SELECTORS: &[&str] = &[
    "initWithItems:",
    "numberOfSegments",
    "selectedSegmentIndex",
    "setSelectedSegmentIndex:",
    "isMomentary",
    "setMomentary:",
    "apportionsSegmentWidthsByContent",
    "setApportionsSegmentWidthsByContent:",
];

fn registry() -> &'static Mutex<std::collections::HashMap<u64, SegmentedControl>> {
    static STATE: OnceLock<Mutex<std::collections::HashMap<u64, SegmentedControl>>> =
        OnceLock::new();
    STATE.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}

/// Drops every control, so a fresh guest run starts with no segments.
pub(super) fn reset() {
    let mut guard = registry().lock().unwrap_or_else(|p| p.into_inner());
    guard.clear();
}

/// Segment titles from the `NSArray` of `NSString`s a guest passes to
/// `-initWithItems:`. Unresolvable elements become empty titles, which is what
/// UIKit shows for a nil/invalid item.
fn titles_from_array(g: &FrameworkState, array: u64) -> Vec<String> {
    let Some(items) = g.arrays.get(&array) else {
        return Vec::new();
    };
    items
        .iter()
        .map(|id| g.strings.get(id).cloned().unwrap_or_default())
        .collect()
}

/// Answers `UISegmentedControl` instance selectors and returns `None` for every
/// other receiver or selector.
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
    if sel == "initWithItems:" {
        // Build the model from the guest's array before touching the registry.
        let titles = titles_from_array(g, a.args[2]);
        let control = SegmentedControl::new(titles);
        let mut guard = registry().lock().unwrap_or_else(|p| p.into_inner());
        guard.insert(receiver, control);
        return Some(StubOutcome::Return(receiver));
    }
    let mut guard = registry().lock().unwrap_or_else(|p| p.into_inner());
    // A control that was never initialised still answers: it has no segments,
    // which is what `-init` leaves a control with.
    let control = guard
        .entry(receiver)
        .or_insert_with(|| SegmentedControl::new(Vec::<String>::new()));
    Some(match sel {
        "numberOfSegments" => StubOutcome::Return(control.number_of_segments() as u64),
        "selectedSegmentIndex" => StubOutcome::Return(control.selected_segment_index() as u64),
        "setSelectedSegmentIndex:" => {
            control.set_selected_segment_index(a.args[2] as i64);
            StubOutcome::Return(0)
        }
        "isMomentary" => StubOutcome::Return(u64::from(control.is_momentary())),
        "setMomentary:" => {
            control.set_momentary(a.args[2] != 0);
            StubOutcome::Return(0)
        }
        "apportionsSegmentWidthsByContent" => {
            StubOutcome::Return(u64::from(control.apportions_segment_widths_by_content()))
        }
        "setApportionsSegmentWidthsByContent:" => {
            control.set_apportions_segment_widths_by_content(a.args[2] != 0);
            StubOutcome::Return(0)
        }
        _ => return None,
    })
}
