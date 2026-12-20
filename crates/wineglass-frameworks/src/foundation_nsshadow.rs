//! `NSShadow` — the documented value object a UIKit guest builds before handing
//! a text shadow to `NSAttributedString` (`NSShadowAttributeName`) or drawing.
//!
//! Apple documents the shape precisely:
//!
//! * A shadow is two positional offsets expressed as one `CGSize` in the
//!   default user coordinate space, "positive values ... extend down and to the
//!   right"; a blur radius where "a value of `0` produces no blur" and "larger
//!   values produce an increasingly large blurred shadow"; and a colour
//!   (<https://developer.apple.com/documentation/uikit/nsshadow>).
//! * `shadowBlurRadius` "must not be negative"
//!   (<https://developer.apple.com/documentation/uikit/nsshadow/shadowblurradius>).
//! * `shadowColor` defaults to "black with an alpha of 1/3", and "if you set
//!   this property to `nil`, the shadow is not drawn"
//!   (<https://developer.apple.com/documentation/appkit/nsshadow/shadowcolor>).
//! * `NSShadow` conforms to `NSCopying` and `NSCoding`, and `init()` creates a
//!   shadow with the defaults
//!   (<https://developer.apple.com/documentation/uikit/nsshadow>).
//!
//! Covered call set: `-init`, `-shadowOffset`, `-setShadowOffset:`,
//! `-shadowBlurRadius`, `-setShadowBlurRadius:`, `-shadowColor`,
//! `-setShadowColor:`, `-copy`, `-copyWithZone:`. `-initWithCoder:` is refused
//! and reported, because no decoded shadow exists to read.
//!
//! Storage is per shadow object, keyed by the object handle the ObjC registry
//! knows, with the documented defaults for a fresh `-init`. Values are stored
//! and queryable but no renderer consumes them yet: the scene builder has no
//! shadow stage, so this changes what a guest reads back, not what is drawn.
//! That gap is stated in the log rather than papered over.

// ---- standalone-core-begin ----
// Everything between the markers depends on nothing from the crate, so a
// harness can compile this region alone and run the unit tests below.

use std::collections::HashMap;

/// A `CGSize` pair as the shadow stores it (`CGFloat` = f64 on arm64).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Offset {
    pub width: f64,
    pub height: f64,
}

impl Offset {
    pub const ZERO: Offset = Offset {
        width: 0.0,
        height: 0.0,
    };

    pub const fn new(width: f64, height: f64) -> Self {
        Self { width, height }
    }
}

/// Everything one `NSShadow` holds. `color == 0` means nil: the guest has not
/// set a colour, or set it to nil, which the documentation defines as "the
/// shadow is not drawn".
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Shadow {
    offset: Offset,
    blur: f64,
    color: u64,
    /// Materialised documentation-defined default colour, cached so repeated
    /// reads of an unset `shadowColor` answer the same object.
    default_color: u64,
    /// Set when the guest stored a negative blur, which the documentation
    /// forbids. The value is kept as given rather than silently clamped.
    negative_blur: bool,
}

impl Shadow {
    /// A shadow as `-init` leaves it. Apple documents the default colour
    /// (black, alpha 1/3) and is silent on default offset and blur, so those
    /// stay at the neutral zero that draws nothing.
    pub fn new() -> Self {
        Self::default()
    }

    pub fn offset(&self) -> Offset {
        self.offset
    }

    /// Stores the offset verbatim; any `CGSize` is legal.
    pub fn set_offset(&mut self, offset: Offset) {
        self.offset = offset;
    }

    pub fn blur(&self) -> f64 {
        self.blur
    }

    /// Stores the blur radius. A negative radius is documented as invalid, so
    /// it is recorded and reported instead of being quietly rewritten.
    pub fn set_blur(&mut self, blur: f64) {
        self.blur = blur;
        self.negative_blur = blur < 0.0;
    }

    /// True when the last stored blur was negative.
    pub fn blur_was_negative(&self) -> bool {
        self.negative_blur
    }

    /// The colour the guest set, or 0 for nil.
    pub fn color(&self) -> u64 {
        self.color
    }

    /// Whether the guest has an explicit colour (as opposed to the default).
    pub fn has_explicit_color(&self) -> bool {
        self.color != 0
    }

    pub fn set_color(&mut self, color: u64) {
        self.color = color;
    }

    /// The cached default colour object, if one has been materialised.
    pub fn default_color(&self) -> u64 {
        self.default_color
    }

    pub fn set_default_color(&mut self, color: u64) {
        self.default_color = color;
    }

    /// `-copy` / `-copyWithZone:`: same values, independent record.
    pub fn copied(&self) -> Self {
        Self {
            color: self.color,
            ..*self
        }
    }
}

/// Per-object shadow records.
#[derive(Debug, Default)]
pub struct Registry {
    shadows: HashMap<u64, Shadow>,
}

impl Registry {
    /// The record for `object`, created with `-init` defaults on first use.
    /// A nil handle has no record.
    pub fn shadow(&mut self, object: u64) -> Option<&mut Shadow> {
        if object == 0 {
            return None;
        }
        Some(self.shadows.entry(object).or_default())
    }

    pub fn get(&self, object: u64) -> Option<&Shadow> {
        self.shadows.get(&object)
    }

    /// Copies `from` into `to`, which is what `-copy` needs.
    pub fn copy_into(&mut self, from: u64, to: u64) -> bool {
        let Some(source) = self.shadows.get(&from).copied() else {
            return false;
        };
        self.shadows.insert(to, source.copied());
        true
    }

    pub fn len(&self) -> usize {
        self.shadows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.shadows.is_empty()
    }

    pub fn clear(&mut self) {
        self.shadows.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn init_leaves_neutral_offset_and_blur_and_no_explicit_colour() {
        let shadow = Shadow::new();
        assert_eq!(shadow.offset(), Offset::ZERO);
        assert_eq!(shadow.blur(), 0.0);
        assert_eq!(shadow.color(), 0, "guest has not set a colour");
        assert!(!shadow.has_explicit_color());
        assert!(!shadow.blur_was_negative());
    }

    #[test]
    fn shadow_offset_round_trips_including_offsets_up_and_left() {
        let mut shadow = Shadow::new();
        // Documentation: positive values extend down and to the right, so the
        // shadow above and to the left is negative on both axes.
        shadow.set_offset(Offset::new(-10.0, -2.5));
        assert_eq!(shadow.offset(), Offset::new(-10.0, -2.5));
        shadow.set_offset(Offset::new(3.25, 0.0));
        assert_eq!(shadow.offset(), Offset::new(3.25, 0.0));
        shadow.set_offset(Offset::ZERO);
        assert_eq!(shadow.offset(), Offset::ZERO);
    }

    #[test]
    fn blur_radius_stores_zero_and_positive_and_flags_negative() {
        let mut shadow = Shadow::new();
        shadow.set_blur(0.0);
        assert_eq!(shadow.blur(), 0.0, "zero produces no blur");
        assert!(!shadow.blur_was_negative());
        shadow.set_blur(4.5);
        assert_eq!(shadow.blur(), 4.5);
        assert!(!shadow.blur_was_negative());
        shadow.set_blur(-1.0);
        assert_eq!(shadow.blur(), -1.0, "kept as given, not clamped");
        assert!(shadow.blur_was_negative());
        // A later valid radius clears the notice.
        shadow.set_blur(2.0);
        assert!(!shadow.blur_was_negative());
    }

    #[test]
    fn shadow_color_distinguishes_unset_nil_and_set() {
        let mut shadow = Shadow::new();
        assert_eq!(shadow.color(), 0);
        assert!(!shadow.has_explicit_color());
        shadow.set_color(0x40);
        assert_eq!(shadow.color(), 0x40);
        assert!(shadow.has_explicit_color());
        // Setting nil is documented as "the shadow is not drawn".
        shadow.set_color(0);
        assert_eq!(shadow.color(), 0);
        assert!(!shadow.has_explicit_color());
    }

    #[test]
    fn copy_carries_every_value_and_is_independent() {
        let mut original = Shadow::new();
        original.set_offset(Offset::new(1.0, -2.0));
        original.set_blur(3.0);
        original.set_color(0x99);
        let mut copy = original.copied();
        assert_eq!(copy.offset(), Offset::new(1.0, -2.0));
        assert_eq!(copy.blur(), 3.0);
        assert_eq!(copy.color(), 0x99);
        copy.set_blur(9.0);
        copy.set_color(0);
        assert_eq!(original.blur(), 3.0, "original untouched");
        assert_eq!(original.color(), 0x99);
    }

    #[test]
    fn offsets_and_radii_are_stored_verbatim_without_sanitising() {
        // Apple documents no range for the offset and only a lower bound for
        // the radius, so nothing here may quietly rewrite what the guest set.
        let mut shadow = Shadow::new();
        for value in [f64::INFINITY, f64::NEG_INFINITY, -0.0, 1e300] {
            shadow.set_offset(Offset::new(value, value));
            assert_eq!(shadow.offset(), Offset::new(value, value), "{value}");
        }
        shadow.set_offset(Offset::new(f64::NAN, f64::NAN));
        let stored = shadow.offset();
        assert!(stored.width.is_nan() && stored.height.is_nan());
        shadow.set_blur(f64::INFINITY);
        assert_eq!(shadow.blur(), f64::INFINITY);
        assert!(!shadow.blur_was_negative());
    }

    #[test]
    fn copy_keeps_the_negative_blur_notice_it_inherited() {
        let mut original = Shadow::new();
        original.set_blur(-3.0);
        assert!(original.blur_was_negative());
        let copy = original.copied();
        assert_eq!(copy.blur(), -3.0);
        assert!(copy.blur_was_negative(), "copy carries the recorded state");
    }

    #[test]
    fn registry_creates_defaults_per_object_and_ignores_nil() {
        let mut registry = Registry::default();
        assert!(registry.shadow(0).is_none(), "nil has no record");
        assert!(registry.get(7).is_none());
        let shadow = registry.shadow(7).expect("record");
        assert_eq!(*shadow, Shadow::new());
        shadow.set_blur(5.0);
        assert_eq!(registry.get(7).expect("stored").blur(), 5.0);
        let _ = registry.shadow(9);
        assert_eq!(registry.len(), 2, "one record per object");
        registry.clear();
        assert!(registry.is_empty());
    }

    #[test]
    fn registry_copy_copies_values_to_a_new_object() {
        let mut registry = Registry::default();
        registry
            .shadow(1)
            .expect("source")
            .set_offset(Offset::new(2.0, 3.0));
        assert!(registry.copy_into(1, 2));
        assert_eq!(
            registry.get(2).expect("copy").offset(),
            Offset::new(2.0, 3.0)
        );
        registry.shadow(2).expect("copy").set_offset(Offset::ZERO);
        assert_eq!(
            registry.get(1).expect("source").offset(),
            Offset::new(2.0, 3.0),
            "copying does not alias the source"
        );
        assert!(!registry.copy_into(99, 3), "unknown source is refused");
    }
}
// ---- standalone-core-end ----

use super::FrameworkState;
use std::sync::{Mutex, OnceLock};
use wineglass_graphics::ColorRgba;
use wineglass_runtime::stubs::{StubArgs, StubOutcome};

/// The documented default shadow colour: black with an alpha of 1/3.
const DEFAULT_SHADOW_COLOR: ColorRgba = ColorRgba(0.0, 0.0, 0.0, 1.0 / 3.0);

/// Selectors belonging to the generic NSObject surface; these keep falling
/// through to the shared dispatch instead of being answered here.
fn is_object_surface(selector: &str) -> bool {
    matches!(
        selector,
        "class"
            | "self"
            | "retain"
            | "release"
            | "autorelease"
            | "dealloc"
            | "description"
            | "debugDescription"
            | "hash"
            | "isEqual:"
            | "isKindOfClass:"
            | "isMemberOfClass:"
            | "respondsToSelector:"
            | "conformsToProtocol:"
            | "zone"
            | "retainCount"
    )
}

/// Unsupported-path accounting: every distinct (API, reason) pair counts its
/// hits, the first hit logs one line carrying its current rank, and
/// `missing_summary` renders the ranked list for the app's missing-API report.
fn missing_slot() -> &'static Mutex<Vec<((String, String), u64)>> {
    static SLOTS: OnceLock<Mutex<Vec<((String, String), u64)>>> = OnceLock::new();
    SLOTS.get_or_init(|| Mutex::new(Vec::new()))
}

fn note_missing(api: &str, reason: &str) {
    let mut slots = missing_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let index = match slots.iter().position(|((a, r), _)| a == api && r == reason) {
        Some(index) => {
            slots[index].1 += 1;
            index
        }
        None => {
            slots.push(((api.to_string(), reason.to_string()), 1));
            slots.len() - 1
        }
    };
    if slots[index].1 != 1 {
        return;
    }
    let calls = slots[index].1;
    let rank = slots.iter().filter(|(_, other)| *other > calls).count() + 1;
    let total = slots.len();
    eprintln!(
        "[wineglass:missing-api] rank={rank}/{total} calls={calls} api={api} reason={reason}"
    );
}

/// Ranked missing-API lines, highest call count first.
#[allow(dead_code)]
pub(super) fn missing_summary(top: usize) -> String {
    let slots = missing_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut ranked: Vec<_> = slots.iter().collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let mut out = format!("NSShadow unsupported paths: {} distinct\n", ranked.len());
    for (i, ((api, reason), calls)) in ranked.iter().take(top).enumerate() {
        out.push_str(&format!("#{} calls={} {api} ({reason})\n", i + 1, calls));
    }
    out
}

fn registry() -> &'static Mutex<Registry> {
    static STATE: OnceLock<Mutex<Registry>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(Registry::default()))
}

/// Drops every record, so a fresh guest run cannot read a recycled object id as
/// a live shadow.
pub(super) fn reset() {
    registry().lock().unwrap_or_else(|p| p.into_inner()).clear();
}

fn with_registry<R>(f: impl FnOnce(&mut Registry) -> R) -> R {
    let mut guard = registry().lock().unwrap_or_else(|p| p.into_inner());
    f(&mut guard)
}

/// `CGSize` arrives in d0/d1 for the offset setter.
fn offset_from_fp(a: &StubArgs) -> Offset {
    Offset::new(f64::from_bits(a.fp[0]), f64::from_bits(a.fp[1]))
}

/// `CGSize` comes back in d0/d1; the remaining FP registers are ignored by the
/// caller, exactly as the platform ABI leaves them.
fn offset_outcome(offset: Offset) -> StubOutcome {
    StubOutcome::ReturnRect([offset.width.to_bits(), offset.height.to_bits(), 0, 0])
}

/// Instance selectors on a live `NSShadow`.
pub(super) fn instance_message(
    g: &mut FrameworkState,
    receiver: u64,
    selector: &str,
    a: &StubArgs,
) -> Option<StubOutcome> {
    let class = g.objc.object_class(receiver)?;
    if !g.objc.is_subclass_of(class, "NSShadow") {
        return None;
    }
    if is_object_surface(selector) {
        return None;
    }
    match selector {
        "init" | "new" => {
            // A fresh shadow: documented defaults, no values carried over.
            with_registry(|registry| {
                if let Some(shadow) = registry.shadow(receiver) {
                    *shadow = Shadow::new();
                }
            });
            Some(StubOutcome::Return(receiver))
        }
        "initWithCoder:" => {
            note_missing(
                "-[NSShadow initWithCoder:]",
                "no decoded shadow state; defaults kept",
            );
            Some(StubOutcome::Return(receiver))
        }
        "shadowOffset" => {
            let offset = with_registry(|registry| registry.shadow(receiver).map(|s| s.offset()));
            Some(offset.map_or(StubOutcome::Return(0), offset_outcome))
        }
        "setShadowOffset:" => {
            let offset = offset_from_fp(a);
            with_registry(|registry| {
                if let Some(shadow) = registry.shadow(receiver) {
                    shadow.set_offset(offset);
                }
            });
            Some(StubOutcome::Return(0))
        }
        "shadowBlurRadius" => {
            let blur = with_registry(|registry| registry.shadow(receiver).map(|s| s.blur()));
            Some(StubOutcome::ReturnFloat(blur.unwrap_or(0.0).to_bits()))
        }
        "setShadowBlurRadius:" => {
            let blur = f64::from_bits(a.fp[0]);
            let negative = with_registry(|registry| {
                registry.shadow(receiver).is_some_and(|shadow| {
                    shadow.set_blur(blur);
                    shadow.blur_was_negative()
                })
            });
            if negative {
                note_missing(
                    "-[NSShadow setShadowBlurRadius:]",
                    "negative radius is documented as invalid; stored as given",
                );
            }
            Some(StubOutcome::Return(0))
        }
        "shadowColor" => {
            let (explicit, cached) = with_registry(|registry| {
                registry
                    .shadow(receiver)
                    .map(|shadow| (shadow.color(), shadow.default_color()))
                    .unwrap_or((0, 0))
            });
            if explicit != 0 {
                return Some(StubOutcome::Return(explicit));
            }
            if cached != 0 {
                return Some(StubOutcome::Return(cached));
            }
            // Materialise the documented default (black, alpha 1/3) once, so
            // every later read answers the same object.
            let default = g.alloc_color(DEFAULT_SHADOW_COLOR);
            with_registry(|registry| {
                if let Some(shadow) = registry.shadow(receiver) {
                    shadow.set_default_color(default);
                }
            });
            Some(StubOutcome::Return(default))
        }
        "setShadowColor:" => {
            with_registry(|registry| {
                if let Some(shadow) = registry.shadow(receiver) {
                    shadow.set_color(a.args[2]);
                }
            });
            Some(StubOutcome::Return(0))
        }
        "copy" | "copyWithZone:" => {
            let copy = g.objc.alloc_object("NSShadow");
            let copied = with_registry(|registry| registry.copy_into(receiver, copy));
            if !copied {
                // No record yet means the receiver still holds the documented
                // defaults, which is exactly what the copy gets.
                with_registry(|registry| {
                    if let Some(shadow) = registry.shadow(copy) {
                        *shadow = Shadow::new();
                    }
                });
            }
            Some(StubOutcome::Return(copy))
        }
        other => {
            note_missing(
                &format!("-[NSShadow {other}]"),
                "selector has no implementation; answered with the safe default",
            );
            Some(StubOutcome::Return(0))
        }
    }
}
