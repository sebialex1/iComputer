//! `UIUserInterfaceStyle` semantics for guest games.
//!
//! Games ship light/dark artwork and pick between the two at runtime, most often
//! by reading `-traitCollection.userInterfaceStyle` or by setting
//! `overrideUserInterfaceStyle` to force one appearance. This module models that
//! contract so those reads answer something truthful instead of zero.
//!
//! Covered call set, per the public Apple documentation:
//!   instance: `-overrideUserInterfaceStyle` / `-setOverrideUserInterfaceStyle:`
//!             on views, `-traitCollection` on views,
//!             `-userInterfaceStyle` on `UITraitCollection`
//!   class:    `+[UITraitCollection traitCollectionWithUserInterfaceStyle:]`
//!
//! Documented behaviour honoured: the default of `overrideUserInterfaceStyle` is
//! `UIUserInterfaceStyleUnspecified`; assigning a style makes the view and its
//! subviews adopt it; `unspecified` means "inherit from a parent view or the
//! system", which is resolved by walking the guest's view hierarchy (the runtime
//! records `subviews`, so the parent is found by containment) and falling back to
//! the host appearance. Guest-supplied values are stored and echoed back
//! verbatim, so no enum numbering is invented for round trips; only validation
//! range-checks them against the three documented cases.
//!
//! Limits, each recorded as a ranked missing-API line rather than hidden:
//!   * a style set on a view controller cannot reach that controller's views,
//!     because the runtime has no view-controller-to-view link (`-view`);
//!   * `+[UITraitCollection currentTraitCollection]` needs an ambient trait
//!     environment this runtime does not model, so it is answered with nil;
//!   * out-of-range style values are discarded to `unspecified`.
//!
//! Sources: <https://developer.apple.com/documentation/uikit/uiview/overrideuserinterfacestyle>,
//! <https://developer.apple.com/documentation/uikit/uiviewcontroller/overrideuserinterfacestyle>,
//! <https://developer.apple.com/documentation/uikit/uiuserinterfacestyle>,
//! <https://developer.apple.com/documentation/uikit/uitraitcollection/userinterfacestyle>,
//! <https://developer.apple.com/documentation/uikit/choosing-a-specific-interface-style-for-your-ios-app>.

#![allow(unexpected_cfgs)]

// Same shape as every other framework module: crate-root items arrive through
// the parent glob so the dispatch glue can name `super::…`. Gated out of the
// dependency-free core harness.
#[cfg(not(wg_core_only))]
use super::*;

use std::collections::{BTreeMap, HashMap};

/// `UIUserInterfaceStyleUnspecified`: follow the parent or the system. Declared
/// first in Apple's enumeration and documented as the default of
/// `overrideUserInterfaceStyle`.
pub(super) const UNSPECIFIED: i64 = 0;
/// `UIUserInterfaceStyleLight`.
pub(super) const LIGHT: i64 = 1;
/// `UIUserInterfaceStyleDark`.
pub(super) const DARK: i64 = 2;
/// Deepest parent chain walked when resolving an inherited style. Guards against
/// a guest building a cycle in `subviews`.
const MAX_DEPTH: usize = 64;
/// Bound on modelled trait collections, matching the other UI models.
const MAX_TRAIT_COLLECTIONS: usize = 512;

/// True for the three documented `UIUserInterfaceStyle` cases.
pub(super) fn is_valid_style(style: i64) -> bool {
    (UNSPECIFIED..=DARK).contains(&style)
}

/// Why a style request could not be honoured exactly. Weights drive the ranked
/// missing-API line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Unsupported {
    /// A view controller's style cannot reach its views: the runtime records no
    /// `-view` link, so the hierarchy walk cannot see the controller.
    ViewControllerInheritance,
    /// `+[UITraitCollection currentTraitCollection]` has no ambient environment
    /// here; the call is answered with nil.
    CurrentTraitCollection,
    /// A style value outside the three documented cases was discarded.
    InvalidStyle,
}

impl Unsupported {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::ViewControllerInheritance => "view-controller-style-inheritance",
            Self::CurrentTraitCollection => "current-trait-collection",
            Self::InvalidStyle => "invalid-style-discarded",
        }
    }

    /// Table key. Distinct per variant, unlike the weight, because two reasons
    /// can share a weight.
    fn key(self) -> u8 {
        match self {
            Self::ViewControllerInheritance => 0,
            Self::CurrentTraitCollection => 1,
            Self::InvalidStyle => 2,
        }
    }

    fn from_key(key: u8) -> Option<Self> {
        match key {
            0 => Some(Self::ViewControllerInheritance),
            1 => Some(Self::CurrentTraitCollection),
            2 => Some(Self::InvalidStyle),
            _ => None,
        }
    }

    /// Relative importance of the reason, independent of how often it fires.
    fn weight(self) -> u64 {
        match self {
            Self::ViewControllerInheritance => 2,
            Self::CurrentTraitCollection => 1,
            Self::InvalidStyle => 1,
        }
    }
}

#[derive(Debug, Default, Clone)]
struct MissingEntry {
    calls: u64,
}

/// One ranked missing-API record, ready to log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct MissingNote {
    pub rank: usize,
    pub impact: u64,
    pub calls: u64,
    pub reason: &'static str,
}

/// Per-session interface-style model. `Default` gives a light host appearance,
/// which is what an unconfigured Android host presents.
#[derive(Debug, Default, Clone)]
pub(super) struct Styles {
    /// Objects (views, view controllers, windows) with a non-zero override.
    overrides: HashMap<u64, i64>,
    /// `UITraitCollection` objects this module created, with their style.
    traits: HashMap<u64, i64>,
    /// Appearance the host reports: `LIGHT` unless the platform says otherwise.
    system: i64,
    missing: BTreeMap<u8, MissingEntry>,
}

impl Styles {
    /// Host appearance. `LIGHT` is the documented default assumption of this
    /// port (an Android host in light mode); a dark host should call
    /// [`Self::set_system_style`] with `DARK`.
    pub(super) fn system_style(&self) -> i64 {
        if self.system == UNSPECIFIED {
            LIGHT
        } else {
            self.system
        }
    }

    /// Records the host appearance. `unspecified` is not a valid device
    /// appearance, so it falls back to `LIGHT` and is counted.
    pub(super) fn set_system_style(&mut self, style: i64) {
        if style == LIGHT || style == DARK {
            self.system = style;
        } else {
            self.system = LIGHT;
            self.note_unsupported(Unsupported::InvalidStyle);
        }
    }

    /// `-setOverrideUserInterfaceStyle:`. `unspecified` clears the override, as
    /// documented ("inherit from a parent view"). Returns `false` when the value
    /// is not one of the three documented cases; nothing is stored then.
    pub(super) fn set_override(&mut self, object: u64, style: i64) -> bool {
        if !is_valid_style(style) {
            self.note_unsupported(Unsupported::InvalidStyle);
            return false;
        }
        if style == UNSPECIFIED {
            self.overrides.remove(&object);
        } else {
            self.overrides.insert(object, style);
        }
        true
    }

    /// `-overrideUserInterfaceStyle`: the documented default is `unspecified`.
    pub(super) fn override_style(&self, object: u64) -> i64 {
        self.overrides.get(&object).copied().unwrap_or(UNSPECIFIED)
    }

    /// The style an object actually presents: its own override, else the nearest
    /// ancestor's override, else the host appearance. `parent_of` is how the
    /// caller reaches the view hierarchy; a cycle is cut after `MAX_DEPTH` steps.
    pub(super) fn effective_style(
        &self,
        object: u64,
        parent_of: impl Fn(u64) -> Option<u64>,
    ) -> i64 {
        let mut current = object;
        let mut seen: Vec<u64> = Vec::new();
        for _ in 0..MAX_DEPTH {
            if let Some(&style) = self.overrides.get(&current) {
                if style != UNSPECIFIED {
                    return style;
                }
            }
            if seen.contains(&current) {
                break;
            }
            seen.push(current);
            match parent_of(current) {
                Some(parent) if parent != 0 && parent != current => current = parent,
                _ => break,
            }
        }
        self.system_style()
    }

    /// Registers a `UITraitCollection` carrying one style.
    pub(super) fn new_trait_collection(
        &mut self,
        style: i64,
        mut alloc: impl FnMut() -> u64,
    ) -> Option<u64> {
        if !is_valid_style(style) {
            self.note_unsupported(Unsupported::InvalidStyle);
            return None;
        }
        if self.traits.len() >= MAX_TRAIT_COLLECTIONS {
            return None;
        }
        let object = alloc();
        self.traits.insert(object, style);
        Some(object)
    }

    /// `-userInterfaceStyle` on a trait collection: an object this module did not
    /// create reports `unspecified`, which is what a default `UITraitCollection`
    /// holds.
    pub(super) fn trait_style(&self, object: u64) -> i64 {
        self.traits.get(&object).copied().unwrap_or(UNSPECIFIED)
    }

    pub(super) fn trait_count(&self) -> usize {
        self.traits.len()
    }

    /// Counts one hit for a request that could not be honoured exactly.
    pub(super) fn note_unsupported(&mut self, kind: Unsupported) {
        self.missing.entry(kind.key()).or_default().calls += 1;
    }

    /// Unsupported reasons ordered by impact (weight x calls), highest first.
    pub(super) fn ranked_missing(&self) -> Vec<(Unsupported, u64)> {
        let mut ranked: Vec<(Unsupported, u64)> = self
            .missing
            .iter()
            .filter_map(|(&key, entry)| Unsupported::from_key(key).map(|kind| (kind, entry.calls)))
            .collect();
        ranked.sort_by_key(|(kind, calls)| std::cmp::Reverse(kind.weight() * calls));
        ranked
    }

    /// The ranked note for one reason, or `None` if it never happened.
    pub(super) fn missing_note(&self, kind: Unsupported) -> Option<MissingNote> {
        let calls = self.missing.get(&kind.key())?.calls;
        let rank = self
            .ranked_missing()
            .iter()
            .position(|(entry, _)| *entry == kind)?
            + 1;
        Some(MissingNote {
            rank,
            impact: kind.weight() * calls,
            calls,
            reason: kind.label(),
        })
    }

    /// One line summarising what is missing, for the session log.
    pub(super) fn missing_summary(&self) -> String {
        let ranked = self.ranked_missing();
        if ranked.is_empty() {
            return "none".to_string();
        }
        ranked
            .iter()
            .take(3)
            .enumerate()
            .map(|(index, (kind, calls))| format!("#{} {} calls={calls}", index + 1, kind.label()))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

#[cfg(not(wg_core_only))]
mod host {
    use super::*;
    use super::{FrameworkState, GuestMemory, StubOutcome};
    use wineglass_runtime::stubs::StubArgs;

    const TRAIT_CLASS: &str = "UITraitCollection";

    fn log_missing(selector: &str, note: Option<MissingNote>) {
        let Some(note) = note else {
            return;
        };
        eprintln!(
            "[wineglass:uistyle] missing-api rank=#{} [sel] {} impact={} calls={} reason={}",
            note.rank, selector, note.impact, note.calls, note.reason
        );
    }

    /// The recorded parent view, found by containment in `subviews`. Ties are
    /// broken by the lowest object id so the answer is deterministic even though
    /// `views` is a hash map.
    fn parent_view(g: &FrameworkState, object: u64) -> Option<u64> {
        g.views
            .iter()
            .filter(|(_, view)| view.subviews.contains(&object))
            .map(|(id, _)| *id)
            .min()
    }

    fn effective(g: &FrameworkState, object: u64) -> i64 {
        g.ui_style.effective_style(object, |id| parent_view(g, id))
    }

    fn alloc_trait(g: &mut FrameworkState, style: i64) -> Option<u64> {
        let objc = &mut g.objc;
        let created = g
            .ui_style
            .new_trait_collection(style, || objc.alloc_object(TRAIT_CLASS));
        log_missing(
            TRAIT_CLASS,
            g.ui_style.missing_note(Unsupported::InvalidStyle),
        );
        created
    }

    /// `UIUserInterfaceStyle` selectors. Returns `None` for everything else so
    /// the rest of the `UIView`/`UITraitCollection` chains are untouched.
    pub fn instance_message(
        g: &mut FrameworkState,
        object: u64,
        name: &str,
        a: &StubArgs,
        _mem: &GuestMemory,
    ) -> Option<StubOutcome> {
        let class = g.objc.object_class(object)?;
        if class == TRAIT_CLASS {
            return match name {
                "userInterfaceStyle" => {
                    Some(StubOutcome::Return(g.ui_style.trait_style(object) as u64))
                }
                _ => None,
            };
        }
        let is_view = g.objc.is_subclass_of(class, "UIView");
        let is_controller = g.objc.is_subclass_of(class, "UIViewController");
        if !is_view && !is_controller {
            return None;
        }
        match name {
            "overrideUserInterfaceStyle" => {
                Some(StubOutcome::Return(g.ui_style.override_style(object) as u64))
            }
            "setOverrideUserInterfaceStyle:" => {
                // `NSInteger`: 64-bit register, values 0/1/2 only.
                let style = a.args[2] as i64;
                let applied = g.ui_style.set_override(object, style);
                log_missing(name, g.ui_style.missing_note(Unsupported::InvalidStyle));
                if applied && is_controller && style != UNSPECIFIED {
                    // The controller's views cannot see this style: the runtime
                    // records no view-controller-to-view link.
                    g.ui_style
                        .note_unsupported(Unsupported::ViewControllerInheritance);
                    log_missing(
                        name,
                        g.ui_style
                            .missing_note(Unsupported::ViewControllerInheritance),
                    );
                }
                Some(StubOutcome::Return(0))
            }
            // `-traitCollection` is documented on both views and view
            // controllers; the resolved style is the object's own chain.
            "traitCollection" => {
                let style = effective(g, object);
                let created = alloc_trait(g, style);
                Some(StubOutcome::Return(created.unwrap_or(0)))
            }
            _ => None,
        }
    }

    /// `+[UITraitCollection …]` factories. Returns `None` for other classes.
    pub fn class_message(
        g: &mut FrameworkState,
        class: &str,
        name: &str,
        a: &StubArgs,
        _mem: &GuestMemory,
    ) -> Option<StubOutcome> {
        if class != TRAIT_CLASS {
            return None;
        }
        match name {
            "traitCollectionWithUserInterfaceStyle:" => {
                let style = a.args[2] as i64;
                let created = alloc_trait(g, style);
                Some(StubOutcome::Return(created.unwrap_or(0)))
            }
            "currentTraitCollection" => {
                // Documented to describe the current trait environment; this
                // runtime has none, so nil is returned rather than a guess.
                g.ui_style
                    .note_unsupported(Unsupported::CurrentTraitCollection);
                log_missing(
                    name,
                    g.ui_style.missing_note(Unsupported::CurrentTraitCollection),
                );
                Some(StubOutcome::Return(0))
            }
            _ => None,
        }
    }
}

/// Dispatch entry points for `lib.rs`: `mod host` is private, so the module
/// re-exports the functions its message chains call.
#[cfg(not(wg_core_only))]
pub(super) use host::{class_message, instance_message};

#[cfg(test)]
mod tests {
    use super::*;

    fn chain(parents: &'static [(u64, u64)]) -> impl Fn(u64) -> Option<u64> {
        move |id| {
            parents
                .iter()
                .find(|(child, _)| *child == id)
                .map(|(_, parent)| *parent)
        }
    }

    #[test]
    fn overrides_default_to_unspecified_and_echo_back() {
        let mut styles = Styles::default();
        assert_eq!(styles.override_style(0x100), UNSPECIFIED);
        assert!(styles.set_override(0x100, DARK));
        assert_eq!(styles.override_style(0x100), DARK);
        // `unspecified` clears the override, as documented.
        assert!(styles.set_override(0x100, UNSPECIFIED));
        assert_eq!(styles.override_style(0x100), UNSPECIFIED);
        assert_eq!(
            styles.effective_style(0x100, chain(&[])),
            styles.system_style()
        );
    }

    #[test]
    fn a_view_override_applies_to_its_subviews() {
        // 0x100 -> 0x200 -> 0x300 (child : parent)
        let parents = &[(0x200u64, 0x100u64), (0x300, 0x200)];
        let mut styles = Styles::default();
        assert!(styles.set_override(0x100, DARK));
        assert_eq!(styles.effective_style(0x100, chain(parents)), DARK);
        assert_eq!(styles.effective_style(0x200, chain(parents)), DARK);
        assert_eq!(styles.effective_style(0x300, chain(parents)), DARK);
        // A nearer override wins over the ancestor's.
        assert!(styles.set_override(0x200, LIGHT));
        assert_eq!(styles.effective_style(0x300, chain(parents)), LIGHT);
        assert_eq!(styles.effective_style(0x100, chain(parents)), DARK);
        // Unrelated objects still follow the host appearance.
        assert_eq!(
            styles.effective_style(0x400, chain(parents)),
            styles.system_style()
        );
    }

    #[test]
    fn inherited_style_falls_back_to_the_host_and_survives_cycles() {
        let mut styles = Styles::default();
        assert_eq!(styles.system_style(), LIGHT, "light host by default");
        styles.set_system_style(DARK);
        assert_eq!(styles.system_style(), DARK);
        assert_eq!(styles.effective_style(0x10, chain(&[])), DARK);
        // A cycle must terminate and land on the host appearance.
        let cyclic = &[(0x10u64, 0x20u64), (0x20, 0x10)];
        assert_eq!(styles.effective_style(0x10, chain(cyclic)), DARK);
        // `unspecified` is not a device appearance.
        styles.set_system_style(UNSPECIFIED);
        assert_eq!(styles.system_style(), LIGHT);
        assert_eq!(
            styles
                .missing_note(Unsupported::InvalidStyle)
                .map(|n| n.calls),
            Some(1)
        );
    }

    #[test]
    fn invalid_style_values_are_discarded_and_counted() {
        let mut styles = Styles::default();
        assert!(!styles.set_override(0x100, 7));
        assert!(!styles.set_override(0x100, -1));
        assert_eq!(styles.override_style(0x100), UNSPECIFIED);
        assert_eq!(
            styles
                .missing_note(Unsupported::InvalidStyle)
                .map(|n| n.calls),
            Some(2)
        );
        assert!(is_valid_style(UNSPECIFIED) && is_valid_style(LIGHT));
        assert!(is_valid_style(DARK));
        assert!(!is_valid_style(DARK + 1));
    }

    #[test]
    fn trait_collections_carry_one_style_each() {
        let mut styles = Styles::default();
        let mut next = 0x2000;
        let dark = styles
            .new_trait_collection(DARK, || {
                next += 8;
                next
            })
            .unwrap();
        assert_eq!(styles.trait_style(dark), DARK);
        let light = styles
            .new_trait_collection(LIGHT, || {
                next += 8;
                next
            })
            .unwrap();
        assert_ne!(dark, light);
        assert_eq!(styles.trait_style(light), LIGHT);
        // Objects this module did not create report the documented default.
        assert_eq!(styles.trait_style(0x9999), UNSPECIFIED);
        assert!(styles.new_trait_collection(9, || 0x7777).is_none());
        assert_eq!(styles.trait_count(), 2);
    }

    #[test]
    fn trait_collections_are_bounded() {
        let mut styles = Styles::default();
        let mut next = 0;
        for _ in 0..MAX_TRAIT_COLLECTIONS {
            next += 8;
            let _ = styles.new_trait_collection(LIGHT, || next);
        }
        assert_eq!(styles.trait_count(), MAX_TRAIT_COLLECTIONS);
        assert!(styles.new_trait_collection(LIGHT, || 0x9999).is_none());
    }

    #[test]
    fn missing_reasons_are_ranked_by_weight_times_calls() {
        let mut styles = Styles::default();
        styles.note_unsupported(Unsupported::CurrentTraitCollection);
        for _ in 0..3 {
            styles.note_unsupported(Unsupported::InvalidStyle);
        }
        // impacts: invalid 3x1=3, controller 1x2=2, current 1x1=1.
        styles.note_unsupported(Unsupported::ViewControllerInheritance);
        let ranked = styles.ranked_missing();
        assert_eq!(ranked[0], (Unsupported::InvalidStyle, 3));
        assert_eq!(ranked[1], (Unsupported::ViewControllerInheritance, 1));
        assert_eq!(ranked[2], (Unsupported::CurrentTraitCollection, 1));
        assert_eq!(
            styles.missing_summary(),
            "#1 invalid-style-discarded calls=3, #2 view-controller-style-inheritance calls=1, \
             #3 current-trait-collection calls=1"
        );
        assert_eq!(
            styles.missing_note(Unsupported::InvalidStyle).unwrap().rank,
            1
        );
    }
}
