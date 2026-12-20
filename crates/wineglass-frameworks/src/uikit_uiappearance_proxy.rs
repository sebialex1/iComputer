//! `UIAppearance`: appearance proxies that restyle views as they enter the
//! hierarchy.
//!
//! Apple documents the mechanism like this: you customise the appearance of
//! instances of a class by sending appearance-modification messages to the
//! class's appearance proxy (`+appearance`), you can refine that with a proxy
//! that only matches when the instance is contained in a given container class
//! (`+appearanceWhenContainedInInstancesOfClasses:`), iOS applies the recorded
//! appearance "when a view enters a window" and does not change a view that is
//! already in a window, and "in any given view hierarchy, the outermost
//! appearance proxy wins".
//!
//! What this module implements:
//!
//! * A per-class record book. Sending a modelled appearance setter to a proxy
//!   records `(class, scope, property, value)`; it does not touch any existing
//!   view, because the documented behaviour is that existing views keep their
//!   appearance.
//! * `AppearanceBook::apply`, which resolves the recorded values for a view
//!   from its class chain and its ancestor chain and writes them into a plain
//!   target struct. The caller applies that to the view model once, when the
//!   view enters the hierarchy.
//! * Precedence, in the order this module resolves it:
//!   1. a contained-in record beats an unqualified one, because it is the more
//!      specific request;
//!   2. among contained-in records, the one whose outermost container sits
//!      highest in the ancestor chain wins, per Apple's "the outermost
//!      appearance proxy wins";
//!   3. a record for a more-derived class beats one for a superclass, so a
//!      `UILabel` appearance beats a `UIView` appearance on a label;
//!   4. otherwise the most recently recorded value wins.
//!   Steps 1, 3 and 4 are this module's decisions: Apple documents 2 explicitly
//!   and does not spell out the others, so they are pinned by unit tests rather
//!   than claimed as documented.
//! * Appearance is applied once per view. `mark_appeared` answers whether this
//!   is the first time the view entered the hierarchy, which is how the module
//!   honours "it doesn't change the appearance of a view that's already in a
//!   window".
//!
//! What this module does not do: restyle views that are already in the
//! hierarchy, evaluate trait-collection-specific proxies, or support appearance
//! properties it has no model for. An unsupported appearance selector records a
//! ranked missing-API line and changes nothing, rather than pretending to work.
#![allow(dead_code)]

/// An RGBA colour, layout-compatible with the runtime's `ColorRgba`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rgba(pub f32, pub f32, pub f32, pub f32);

impl Rgba {
    pub const CLEAR: Self = Self(0.0, 0.0, 0.0, 0.0);
    pub const WHITE: Self = Self(1.0, 1.0, 1.0, 1.0);
    pub const BLACK: Self = Self(0.0, 0.0, 0.0, 1.0);
}

/// Appearance-modelled properties, one per supported appearance setter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Property {
    BackgroundColor,
    TintColor,
    TextColor,
    CornerRadius,
    ClipsToBounds,
}

/// What kind of argument a property takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValueKind {
    Color,
    Scalar,
    Boolean,
}

impl Property {
    /// Map an appearance setter selector to the property it sets.
    pub fn from_selector(selector: &str) -> Option<(Property, ValueKind)> {
        Some(match selector {
            "setBackgroundColor:" => (Property::BackgroundColor, ValueKind::Color),
            "setTintColor:" => (Property::TintColor, ValueKind::Color),
            "setTextColor:" => (Property::TextColor, ValueKind::Color),
            "setCornerRadius:" => (Property::CornerRadius, ValueKind::Scalar),
            "setClipsToBounds:" => (Property::ClipsToBounds, ValueKind::Boolean),
            _ => return None,
        })
    }

    pub fn selector(self) -> &'static str {
        match self {
            Property::BackgroundColor => "setBackgroundColor:",
            Property::TintColor => "setTintColor:",
            Property::TextColor => "setTextColor:",
            Property::CornerRadius => "setCornerRadius:",
            Property::ClipsToBounds => "setClipsToBounds:",
        }
    }
}

/// A recorded appearance value.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Value {
    Color(Rgba),
    Scalar(f32),
    Boolean(bool),
}

/// One recorded appearance setting.
#[derive(Debug, Clone, PartialEq)]
pub struct Record {
    /// Class whose appearance proxy recorded this value.
    pub class: String,
    /// Containing classes in ascending hierarchical order; empty for
    /// `+appearance`.
    pub scope: Vec<String>,
    pub property: Property,
    pub value: Value,
    seq: u64,
}

/// A view's appearance fields, as the guest-visible view model exposes them.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Styled {
    pub background: Rgba,
    pub tint: Rgba,
    pub text_color: Rgba,
    pub corner_radius: f32,
    pub clips_to_bounds: bool,
}

impl Default for Styled {
    fn default() -> Self {
        Self {
            background: Rgba::CLEAR,
            tint: Rgba::WHITE,
            text_color: Rgba::BLACK,
            corner_radius: 0.0,
            clips_to_bounds: false,
        }
    }
}

impl Styled {
    fn set(&mut self, property: Property, value: Value) {
        match (property, value) {
            (Property::BackgroundColor, Value::Color(c)) => self.background = c,
            (Property::TintColor, Value::Color(c)) => self.tint = c,
            (Property::TextColor, Value::Color(c)) => self.text_color = c,
            (Property::CornerRadius, Value::Scalar(s)) => self.corner_radius = s.max(0.0),
            (Property::ClipsToBounds, Value::Boolean(b)) => self.clips_to_bounds = b,
            // Value kinds are fixed by the property, so a mismatch cannot come
            // from the public API; ignoring it beats inventing a value.
            _ => {}
        }
    }
}

/// How a record won for its property, used to compare candidates.
#[derive(Debug, Clone, Copy)]
struct Rank {
    scoped: bool,
    /// Index in the ancestor chain of the outermost matching container; lower is
    /// further out. Only meaningful when `scoped`.
    outer: usize,
    /// Index in the view's class chain; 0 is the view's own class.
    class_depth: usize,
    seq: u64,
}

impl Rank {
    /// True when `self` beats `other` for the same property.
    fn beats(&self, other: &Rank) -> bool {
        if self.scoped != other.scoped {
            return self.scoped;
        }
        if self.scoped && self.outer != other.outer {
            return self.outer < other.outer;
        }
        if self.class_depth != other.class_depth {
            return self.class_depth < other.class_depth;
        }
        self.seq > other.seq
    }
}

#[derive(Debug, Clone, Default)]
pub struct AppearanceBook {
    records: Vec<Record>,
    next_seq: u64,
    appeared: Vec<u64>,
    missing: MissingTally,
}

/// Bound on recorded appearance settings, so a guest loop cannot grow the book
/// without limit.
pub const MAX_RECORDS: usize = 4096;
/// Bound on the set of views already styled.
pub const MAX_APPEARED: usize = 16384;

impl AppearanceBook {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record one appearance value. Returns the record's sequence number, or
    /// `None` when the book is full.
    pub fn record(
        &mut self,
        class: &str,
        scope: Vec<String>,
        property: Property,
        value: Value,
    ) -> Option<u64> {
        if self.records.len() >= MAX_RECORDS {
            return None;
        }
        let seq = self.next_seq;
        self.next_seq += 1;
        self.records.push(Record {
            class: class.to_owned(),
            scope,
            property,
            value,
            seq,
        });
        Some(seq)
    }

    /// Number of recorded settings.
    pub fn len(&self) -> usize {
        self.records.len()
    }

    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    /// Mark a view as having entered the hierarchy. Returns true only the first
    /// time, which is when its appearance should be applied.
    pub fn mark_appeared(&mut self, view: u64) -> bool {
        if self.appeared.contains(&view) {
            return false;
        }
        if self.appeared.len() >= MAX_APPEARED {
            return false;
        }
        self.appeared.push(view);
        true
    }

    pub fn has_appeared(&self, view: u64) -> bool {
        self.appeared.contains(&view)
    }

    /// Resolve the appearance for a view.
    ///
    /// `class_chain` is the view's class followed by its superclasses, so index
    /// 0 is the most derived. `ancestors` is its containing views from the
    /// outermost to the immediate superview.
    pub fn resolve(&self, class_chain: &[String], ancestors: &[String]) -> Vec<(Property, Value)> {
        let mut winners: Vec<(Property, Value, Rank)> = Vec::new();
        for record in &self.records {
            let Some(class_depth) = class_chain.iter().position(|name| name == &record.class)
            else {
                continue;
            };
            let outer = match scope_match(&record.scope, ancestors) {
                Some(outer) => outer,
                None => continue,
            };
            let rank = Rank {
                scoped: !record.scope.is_empty(),
                outer,
                class_depth,
                seq: record.seq,
            };
            match winners.iter_mut().find(|(p, _, _)| *p == record.property) {
                Some(slot) => {
                    if rank.beats(&slot.2) {
                        slot.1 = record.value;
                        slot.2 = rank;
                    }
                }
                None => winners.push((record.property, record.value, rank)),
            }
        }
        winners
            .into_iter()
            .map(|(property, value, _)| (property, value))
            .collect()
    }

    /// Apply the resolved appearance to `target`. Fields with no recorded value
    /// keep whatever the target already had.
    pub fn apply(&self, class_chain: &[String], ancestors: &[String], target: &mut Styled) {
        for (property, value) in self.resolve(class_chain, ancestors) {
            target.set(property, value);
        }
    }

    /// Record one unsupported appearance selector; the first hit for each emits
    /// a ranked line.
    pub fn note_unsupported(
        &mut self,
        selector: &str,
        on_main_thread: bool,
        call_site: u64,
    ) -> Option<String> {
        self.missing.record(selector, on_main_thread, call_site)
    }

    pub fn missing_distinct(&self) -> usize {
        self.missing.distinct()
    }
}

/// Match a contained-in scope against an ancestor chain.
///
/// The scope is in ascending hierarchical order, so each scope class must appear
/// in the ancestor chain after the previous one. Returns the index of the
/// outermost matching container, or `Some(0)` for an empty scope (which matches
/// every hierarchy).
fn scope_match(scope: &[String], ancestors: &[String]) -> Option<usize> {
    if scope.is_empty() {
        return Some(0);
    }
    let mut search_from = 0usize;
    let mut outer = None;
    for (position, wanted) in scope.iter().enumerate() {
        let found = ancestors
            .iter()
            .enumerate()
            .skip(search_from)
            .find(|(_, name)| *name == wanted)
            .map(|(index, _)| index)?;
        if position == 0 {
            outer = Some(found);
        }
        search_from = found + 1;
    }
    outer
}

// ---- Ranked missing-API accounting ---------------------------------------
// Same weights as the shared missing-API log so ranks are comparable: a call
// counts once, a main-thread call four more, and every call may consume a
// fabricated default, so it counts once more.

#[derive(Debug, Clone, Default)]
struct MissingHit {
    calls: u64,
    main_calls: u64,
    first_site: u64,
}

#[derive(Debug, Clone, Default)]
pub struct MissingTally {
    entries: Vec<(String, MissingHit)>,
}

fn impact(hit: &MissingHit) -> u64 {
    hit.calls + hit.main_calls * 4 + hit.calls
}

impl MissingTally {
    fn record(&mut self, selector: &str, on_main_thread: bool, call_site: u64) -> Option<String> {
        let first = !self.entries.iter().any(|(name, _)| name == selector);
        if first {
            self.entries.push((
                selector.to_owned(),
                MissingHit {
                    calls: 0,
                    main_calls: 0,
                    first_site: call_site,
                },
            ));
        }
        let hit = self
            .entries
            .iter_mut()
            .find(|(name, _)| name == selector)
            .map(|(_, hit)| hit)?;
        hit.calls += 1;
        if on_main_thread {
            hit.main_calls += 1;
        }
        let (calls, main_calls, first_site, score) =
            (hit.calls, hit.main_calls, hit.first_site, impact(hit));
        if !first {
            return None;
        }
        let mut ranked: Vec<(&str, u64)> = self
            .entries
            .iter()
            .map(|(name, hit)| (name.as_str(), impact(hit)))
            .collect();
        ranked.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
        let rank = ranked.iter().position(|(name, _)| *name == selector)?;
        Some(format!(
            "[wineglass:uiappearance] missing-API rank #{}/{} [sel] UIAppearance {selector} impact={score} calls={calls} main={main_calls} first_site=0x{first_site:x}",
            rank + 1,
            ranked.len(),
        ))
    }

    fn distinct(&self) -> usize {
        self.entries.len()
    }
}

#[cfg(not(wg_standalone_core))]
mod guest {
    use super::{AppearanceBook, Property, Rgba, Styled, Value, ValueKind};
    use crate::{FrameworkState, GuestMemory, StubOutcome};
    use wineglass_graphics::ColorRgba;
    use wineglass_runtime::stubs::StubArgs;

    /// Suffix on the synthesised class name of an appearance proxy object.
    const PROXY_SUFFIX: &str = "AppearanceProxy";

    fn to_rgba(color: ColorRgba) -> Rgba {
        Rgba(color.0, color.1, color.2, color.3)
    }

    fn from_rgba(color: Rgba) -> ColorRgba {
        ColorRgba(color.0, color.1, color.2, color.3)
    }

    /// `+appearance` and the contained-in variants, answered for any `UIView`
    /// subclass because appearance proxies exist on every such class.
    pub(crate) fn class_message(
        g: &mut FrameworkState,
        cls_name: &str,
        sel: &str,
        a: &StubArgs,
        _mem: &GuestMemory,
    ) -> Option<StubOutcome> {
        if !g.objc.is_subclass_of(cls_name, "UIView") {
            return None;
        }
        match sel {
            "appearance" => {
                let proxy = g.objc.alloc_object(&format!("{cls_name}{PROXY_SUFFIX}"));
                eprintln!("[wineglass:uiappearance] proxy class={cls_name} scope=unqualified");
                Some(StubOutcome::Return(proxy))
            }
            // The contained-in variants take Class objects. This runtime has no
            // way to recover the class behind a guest-passed Class value, so the
            // scoped proxy cannot be built; returning nil and logging beats
            // returning an unscoped proxy that would restyle far too much.
            "appearanceWhenContainedInInstancesOfClasses:" | "appearanceWhenContainedIn:" => {
                if let Some(line) =
                    g.appearance
                        .note_unsupported(sel, a.on_main_thread, a.call_site)
                {
                    eprintln!("{line}");
                }
                Some(StubOutcome::Return(0))
            }
            _ => None,
        }
    }

    /// Setters sent to a proxy record values; nothing else on a proxy does
    /// anything, which is what `UIAppearance` documents (only appearance
    /// selectors participate).
    pub(crate) fn instance_message(
        g: &mut FrameworkState,
        receiver: u64,
        sel: &str,
        a: &StubArgs,
        _mem: &mut GuestMemory,
    ) -> Option<StubOutcome> {
        let class = g.objc.object_class(receiver)?.to_owned();
        let target_class = class.strip_suffix(PROXY_SUFFIX)?.to_owned();
        let Some((property, kind)) = Property::from_selector(sel) else {
            if let Some(line) = g
                .appearance
                .note_unsupported(sel, a.on_main_thread, a.call_site)
            {
                eprintln!("[wineglass:uiappearance] proxy class={target_class} {line}");
            }
            return Some(StubOutcome::Return(0));
        };
        let value = match kind {
            ValueKind::Color => {
                let Some(color) = g.colors.get(&a.args[2]).copied() else {
                    // A nil or unknown colour argument sets nothing; say so
                    // rather than recording a fabricated colour.
                    if let Some(line) =
                        g.appearance
                            .note_unsupported(sel, a.on_main_thread, a.call_site)
                    {
                        eprintln!("[wineglass:uiappearance] unresolved colour class={target_class} {line}");
                    }
                    return Some(StubOutcome::Return(0));
                };
                Value::Color(to_rgba(color))
            }
            ValueKind::Scalar => Value::Scalar(f64::from_bits(a.fp[0]) as f32),
            ValueKind::Boolean => Value::Boolean(a.args[2] != 0),
        };
        if g.appearance
            .record(&target_class, Vec::new(), property, value)
            .is_none()
        {
            eprintln!("[wineglass:uiappearance] record refused class={target_class} reason=limit");
        }
        Some(StubOutcome::Return(0))
    }

    /// Class chain of `class`, most derived first.
    fn class_chain(g: &FrameworkState, class: &str) -> Vec<String> {
        let mut chain = Vec::new();
        let mut current = Some(class.to_owned());
        for _ in 0..16 {
            let Some(name) = current else { break };
            chain.push(name.clone());
            current = g
                .objc
                .class_info(&name)
                .and_then(|info| info.superclass.clone());
        }
        chain
    }

    /// Containing views of `view`, outermost first.
    fn ancestor_chain(g: &FrameworkState, view: u64) -> Vec<String> {
        let mut chain: Vec<String> = Vec::new();
        let mut current = view;
        for _ in 0..32 {
            let Some(parent) = g
                .views
                .values()
                .find(|candidate| candidate.subviews.contains(&current))
                .map(|candidate| candidate.id)
            else {
                break;
            };
            let Some(class) = g.objc.object_class(parent).map(str::to_owned) else {
                break;
            };
            chain.push(class);
            current = parent;
        }
        chain.reverse();
        chain
    }

    fn apply_one(g: &mut FrameworkState, id: u64) {
        if !g.views.contains_key(&id) {
            return;
        }
        let Some(class) = g.objc.object_class(id).map(str::to_owned) else {
            return;
        };
        if !g.objc.is_subclass_of(&class, "UIView") {
            return;
        }
        // Documented: a view already in the hierarchy keeps its appearance, so
        // only the first entry applies.
        if !g.appearance.mark_appeared(id) {
            return;
        }
        let classes = class_chain(g, &class);
        let ancestors = ancestor_chain(g, id);
        let Some(view) = g.views.get(&id) else { return };
        let mut styled = Styled {
            background: to_rgba(view.background),
            tint: to_rgba(view.tint_color),
            text_color: to_rgba(view.text_color),
            corner_radius: view.corner_radius,
            clips_to_bounds: view.clips_to_bounds,
        };
        let before = styled;
        g.appearance.apply(&classes, &ancestors, &mut styled);
        if styled != before {
            if let Some(view) = g.views.get_mut(&id) {
                view.background = from_rgba(styled.background);
                view.tint_color = from_rgba(styled.tint);
                view.text_color = from_rgba(styled.text_color);
                view.corner_radius = styled.corner_radius;
                view.clips_to_bounds = styled.clips_to_bounds;
            }
            eprintln!(
                "[wineglass:uiappearance] applied class={class} view={id:#x} ancestors={}",
                ancestors.len()
            );
        }
    }

    /// Apply recorded appearance to `root` and its subviews, once each, when the
    /// subtree enters the hierarchy.
    pub(super) fn apply_to_subtree(g: &mut FrameworkState, root: u64) {
        if g.appearance.is_empty() || root == 0 {
            return;
        }
        let mut pending = vec![root];
        let mut seen: Vec<u64> = Vec::new();
        while let Some(id) = pending.pop() {
            if seen.contains(&id) {
                continue;
            }
            if seen.len() >= 4096 {
                break;
            }
            seen.push(id);
            apply_one(g, id);
            if let Some(view) = g.views.get(&id) {
                pending.extend(view.subviews.iter().copied());
            }
        }
    }

    /// Count of recorded settings, for the log line callers print after a batch
    /// of appearance configuration.
    pub(super) fn record_count(book: &AppearanceBook) -> usize {
        book.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chain(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    fn label_chain() -> Vec<String> {
        chain(&["UILabel", "UIView", "UIResponder", "NSObject"])
    }

    #[test]
    fn unqualified_appearance_reaches_the_view_and_its_subclasses() {
        let mut book = AppearanceBook::new();
        let red = Rgba(1.0, 0.0, 0.0, 1.0);
        book.record(
            "UIView",
            Vec::new(),
            Property::BackgroundColor,
            Value::Color(red),
        )
        .expect("recorded");

        let mut styled = Styled::default();
        // A UILabel is not a UIView instance, but UIKit applies a superclass
        // appearance to subclass instances, so the UIView record lands on it.
        book.apply(&label_chain(), &[], &mut styled);
        assert_eq!(styled.background, red);
        // Untouched fields keep their defaults.
        assert_eq!(styled.tint, Rgba::WHITE);
        assert_eq!(styled.corner_radius, 0.0);

        // A class outside the chain is unaffected.
        let mut other = Styled::default();
        book.apply(&chain(&["NSObject"]), &[], &mut other);
        assert_eq!(other.background, Rgba::CLEAR);
    }

    #[test]
    fn every_modelled_property_lands_on_its_own_field() {
        let mut book = AppearanceBook::new();
        let blue = Rgba(0.0, 0.0, 1.0, 1.0);
        book.record(
            "UILabel",
            Vec::new(),
            Property::TintColor,
            Value::Color(blue),
        );
        book.record(
            "UILabel",
            Vec::new(),
            Property::TextColor,
            Value::Color(blue),
        );
        book.record(
            "UILabel",
            Vec::new(),
            Property::CornerRadius,
            Value::Scalar(6.0),
        );
        book.record(
            "UILabel",
            Vec::new(),
            Property::ClipsToBounds,
            Value::Boolean(true),
        );

        let mut styled = Styled::default();
        book.apply(&label_chain(), &[], &mut styled);
        assert_eq!(styled.tint, blue);
        assert_eq!(styled.text_color, blue);
        assert_eq!(styled.corner_radius, 6.0);
        assert!(styled.clips_to_bounds);
        assert_eq!(styled.background, Rgba::CLEAR);
    }

    #[test]
    fn contained_in_appearance_needs_a_matching_container() {
        let mut book = AppearanceBook::new();
        let green = Rgba(0.0, 1.0, 0.0, 1.0);
        book.record(
            "UILabel",
            chain(&["UINavigationBar"]),
            Property::BackgroundColor,
            Value::Color(green),
        );

        // No container: the scoped record does not apply.
        let mut plain = Styled::default();
        book.apply(&label_chain(), &[], &mut plain);
        assert_eq!(plain.background, Rgba::CLEAR);

        // Unrelated container: still does not apply.
        let mut windowed = Styled::default();
        book.apply(&label_chain(), &chain(&["UIWindow"]), &mut windowed);
        assert_eq!(windowed.background, Rgba::CLEAR);

        // Matching container: applies.
        let mut contained = Styled::default();
        book.apply(
            &label_chain(),
            &chain(&["UIWindow", "UIViewController", "UINavigationBar"]),
            &mut contained,
        );
        assert_eq!(contained.background, green);
    }

    #[test]
    fn outermost_appearance_proxy_wins() {
        let mut book = AppearanceBook::new();
        let outer = Rgba(1.0, 0.0, 0.0, 1.0);
        let inner = Rgba(0.0, 0.0, 1.0, 1.0);
        // Recorded innermost first, so registration order cannot be what decides.
        book.record(
            "UILabel",
            chain(&["UINavigationBar"]),
            Property::BackgroundColor,
            Value::Color(inner),
        );
        book.record(
            "UILabel",
            chain(&["UIWindow"]),
            Property::BackgroundColor,
            Value::Color(outer),
        );

        let mut styled = Styled::default();
        book.apply(
            &label_chain(),
            &chain(&["UIWindow", "UINavigationBar"]),
            &mut styled,
        );
        // Apple: "In any given view hierarchy, the outermost appearance proxy
        // wins", and UIWindow is outside UINavigationBar here.
        assert_eq!(styled.background, outer);
    }

    #[test]
    fn scoped_beats_unqualified_and_later_registration_breaks_ties() {
        let mut book = AppearanceBook::new();
        let global = Rgba(0.1, 0.1, 0.1, 1.0);
        let scoped = Rgba(0.2, 0.2, 0.2, 1.0);
        book.record(
            "UILabel",
            Vec::new(),
            Property::TintColor,
            Value::Color(global),
        );
        book.record(
            "UILabel",
            chain(&["UIWindow"]),
            Property::TintColor,
            Value::Color(scoped),
        );
        let mut styled = Styled::default();
        book.apply(&label_chain(), &chain(&["UIWindow"]), &mut styled);
        assert_eq!(styled.tint, scoped);

        // Two unqualified records for the same class and property: the later one
        // wins.
        let mut book = AppearanceBook::new();
        let first = Rgba(0.3, 0.3, 0.3, 1.0);
        let second = Rgba(0.4, 0.4, 0.4, 1.0);
        book.record(
            "UILabel",
            Vec::new(),
            Property::TintColor,
            Value::Color(first),
        );
        book.record(
            "UILabel",
            Vec::new(),
            Property::TintColor,
            Value::Color(second),
        );
        let mut styled = Styled::default();
        book.apply(&label_chain(), &[], &mut styled);
        assert_eq!(styled.tint, second);
    }

    #[test]
    fn more_derived_class_beats_superclass() {
        let mut book = AppearanceBook::new();
        let from_view = Rgba(0.5, 0.0, 0.0, 1.0);
        let from_label = Rgba(0.0, 0.5, 0.0, 1.0);
        book.record(
            "UIView",
            Vec::new(),
            Property::BackgroundColor,
            Value::Color(from_view),
        );
        book.record(
            "UILabel",
            Vec::new(),
            Property::BackgroundColor,
            Value::Color(from_label),
        );
        let mut styled = Styled::default();
        book.apply(&label_chain(), &[], &mut styled);
        assert_eq!(styled.background, from_label);

        // A plain UIView only sees the UIView record.
        let mut view = Styled::default();
        book.apply(
            &chain(&["UIView", "UIResponder", "NSObject"]),
            &[],
            &mut view,
        );
        assert_eq!(view.background, from_view);
    }

    #[test]
    fn appearance_applies_once_per_view() {
        let mut book = AppearanceBook::new();
        assert!(book.mark_appeared(0x100));
        assert!(!book.mark_appeared(0x100));
        assert!(book.has_appeared(0x100));
        assert!(!book.has_appeared(0x200));
        assert!(book.mark_appeared(0x200));
    }

    #[test]
    fn record_cap_refuses_rather_than_growing() {
        let mut book = AppearanceBook::new();
        for _ in 0..MAX_RECORDS {
            assert!(book
                .record(
                    "UIView",
                    Vec::new(),
                    Property::CornerRadius,
                    Value::Scalar(1.0)
                )
                .is_some());
        }
        assert!(book
            .record(
                "UIView",
                Vec::new(),
                Property::CornerRadius,
                Value::Scalar(1.0)
            )
            .is_none());
        assert_eq!(book.len(), MAX_RECORDS);
    }

    #[test]
    fn selectors_map_to_the_properties_they_set() {
        assert_eq!(
            Property::from_selector("setBackgroundColor:"),
            Some((Property::BackgroundColor, ValueKind::Color))
        );
        assert_eq!(
            Property::from_selector("setCornerRadius:"),
            Some((Property::CornerRadius, ValueKind::Scalar))
        );
        assert_eq!(
            Property::from_selector("setClipsToBounds:"),
            Some((Property::ClipsToBounds, ValueKind::Boolean))
        );
        assert_eq!(Property::from_selector("setTitleTextAttributes:"), None);
        assert_eq!(Property::from_selector("backgroundColor"), None);
    }

    #[test]
    fn unsupported_appearance_selectors_are_ranked() {
        let mut book = AppearanceBook::new();
        let first = book
            .note_unsupported("setTitleTextAttributes:forState:", true, 0x5001)
            .expect("first hit logs");
        assert!(first.contains("missing-API rank #1/1"), "{first}");
        assert!(
            first.contains("UIAppearance setTitleTextAttributes:forState:"),
            "{first}"
        );
        assert!(first.contains("main=1"), "{first}");
        // Repeat calls count but do not re-log.
        assert!(book
            .note_unsupported("setTitleTextAttributes:forState:", true, 0x5002)
            .is_none());
        book.note_unsupported("appearanceWhenContainedIn:", false, 0x5003)
            .expect("new selector logs");
        assert_eq!(book.missing_distinct(), 2);
    }
}

/// Dispatch entry points for `lib.rs`: `mod guest` is private, so the module
/// re-exports the functions its message chains call.
#[cfg(not(wg_standalone_core))]
pub(super) use guest::{class_message, instance_message};
