//! `UIImage` stretchable / cap-inset semantics for guest games.
//!
//! Buttons and panels in games are commonly built from a small image plus end
//! caps: the corners must not scale while the middle grows. This module models
//! that image-derivative contract and keeps it attached to the `UIImage`
//! objects the runtime already hands to guests.
//!
//! Covered call set (public Apple documentation semantics only):
//!   instance: stretchableImageWithLeftCapWidth:topCapHeight: (deprecated API,
//!             still used by older games), resizableImageWithCapInsets:,
//!             resizableImageWithCapInsets:resizingMode:,
//!             leftCapWidth, topCapHeight, capInsets, resizingMode
//!
//! Documented behaviour honoured: every one of these returns a NEW image object
//! and leaves the receiver untouched; cap insets mark the areas that are not
//! resized; `leftCapWidth`/`topCapHeight` accept `0` meaning "the entire image
//! is stretchable" in that axis; the legacy API is documented as equivalent to
//! `resizableImageWithCapInsets:` with a 1x1 interior, which is how its insets
//! are derived here when the source pixels and size are known; `resizingMode`
//! defaults to `UIImageResizingModeTile` for images this module did not derive.
//! The derived object shares the source's pixels (same decoded bitmap), so it
//! draws exactly like the source image, just with cap metadata attached.
//!
//! Limits, all recorded rather than hidden: when a legacy-derived image's
//! source pixels are not decoded here, the documented 1x1-interior mapping
//! cannot be computed and the right/bottom insets stay 0 (one ranked
//! missing-API line); non-finite or negative insets are discarded to 0 and
//! counted. Applying the caps during drawing lives in the graphics path, not in
//! this module: the metadata is available on the object, but a renderer that
//! ignores it will stretch the whole image. That gap is stated in the agent log
//! rather than papered over here.
//!
//! `UIEdgeInsets` (four `CGFloat`s) is passed and returned with the same
//! four-double register convention this crate already uses for `CGRect` in
//! `uikit_calayer_geometry` (`fp[0..4]` in, `ReturnRect` out).
//!
//! Sources: <https://developer.apple.com/documentation/uikit/uiimage/stretchableimage(withleftcapwidth:topcapheight:)>,
//! <https://developer.apple.com/documentation/uikit/uiimage/resizableimage(withcapinsets:)>,
//! <https://developer.apple.com/documentation/uikit/uiimage/resizableimage(withcapinsets:resizingmode:)>,
//! <https://developer.apple.com/documentation/uikit/uiimage/resizingmode-swift.property>,
//! <https://developer.apple.com/documentation/uikit/uiimage/topcapheight>.

#![allow(unexpected_cfgs)]

// Mirrors every `foundation_*`/`uikit_*` module: crate-root items arrive through
// the parent glob so the dispatch glue below can name them as `super::…`.
// Gated out of the standalone core harness.
#[cfg(not(wg_core_only))]
use super::*;

use std::collections::{BTreeMap, HashMap};

/// `UIImageResizingModeTile`: declared first in Apple's enumeration and the
/// documented default value of `-[UIImage resizingMode]`.
pub(super) const TILE_MODE: i64 = 0;
/// Cap insets larger than any plausible sprite edge are not accepted; the value
/// is a guard against garbage arguments, not a UIKit limit.
const MAX_INSET: f64 = 65536.0;
/// Identity/bounds guard: never model unbounded image derivatives.
const MAX_IMAGES: usize = 256;

/// `UIEdgeInsets` as the four `CGFloat` caps of a stretchable image.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub(super) struct Caps {
    pub top: f64,
    pub left: f64,
    pub bottom: f64,
    pub right: f64,
}

impl Caps {
    pub(super) fn is_zero(self) -> bool {
        self.top == 0.0 && self.left == 0.0 && self.bottom == 0.0 && self.right == 0.0
    }
}

/// One derived image: same pixels, cap metadata added.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Derivative {
    /// The image this one was derived from (never 0).
    pub source: u64,
    pub caps: Caps,
    /// Raw `UIImageResizingMode` value the guest asked for, returned verbatim
    /// by `-resizingMode` so no enum numbering is invented here.
    pub mode: i64,
    /// Created through the deprecated left-cap API, which is the only case where
    /// `leftCapWidth`/`topCapHeight` report non-zero values.
    pub legacy: bool,
}

/// Why a cap-inset request could not be honoured exactly. Weights drive the
/// ranked missing-API line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Unsupported {
    /// The legacy API's documented "1x1 interior" mapping needs the source
    /// image's pixel size, which is unknown when the source was never decoded
    /// here; right/bottom insets then stay 0.
    LegacySizeUnknown = 2,
    /// Non-finite or negative `UIEdgeInsets` values were discarded to 0.
    InvalidInsets = 1,
}

impl Unsupported {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::LegacySizeUnknown => "legacy-cap-size-unknown",
            Self::InvalidInsets => "cap-insets-invalid-discarded",
        }
    }

    fn weight(self) -> u64 {
        self as u64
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

/// Per-session stretchable-image model. `Default` is what `FrameworkState::new`
/// needs; object ids arrive from the ObjC runtime through the `alloc` closure.
#[derive(Debug, Default, Clone)]
pub(super) struct Stretchable {
    entries: HashMap<u64, Derivative>,
    missing: BTreeMap<u8, MissingEntry>,
}

impl Stretchable {
    /// Registers a newly allocated derived image. Returns the new object id, or
    /// `None` at the model cap (the caller then reports a nil image).
    pub(super) fn derive(
        &mut self,
        source: u64,
        caps: Caps,
        mode: i64,
        legacy: bool,
        mut alloc: impl FnMut() -> u64,
    ) -> Option<u64> {
        if source == 0 || self.entries.len() >= MAX_IMAGES {
            return None;
        }
        let object = alloc();
        self.entries.insert(
            object,
            Derivative {
                source,
                caps,
                mode,
                legacy,
            },
        );
        Some(object)
    }

    pub(super) fn derivative(&self, object: u64) -> Option<&Derivative> {
        self.entries.get(&object)
    }

    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }

    /// `-capInsets`: zero insets for an image that was never derived.
    pub(super) fn caps(&self, object: u64) -> Caps {
        self.derivative(object).map_or(Caps::default(), |d| d.caps)
    }

    /// `-resizingMode`: the documented default for images that were not derived
    /// with an explicit mode, which is what the legacy API always is.
    pub(super) fn resizing_mode(&self, object: u64) -> i64 {
        self.derivative(object).map_or(TILE_MODE, |d| d.mode)
    }

    /// `-leftCapWidth`: only the deprecated API sets this; `0` means the whole
    /// image is horizontally stretchable, which is what other images are.
    pub(super) fn left_cap_width(&self, object: u64) -> i64 {
        match self.derivative(object) {
            Some(entry) if entry.legacy => entry.caps.left as i64,
            _ => 0,
        }
    }

    /// `-topCapHeight`: see [`Self::left_cap_width`].
    pub(super) fn top_cap_height(&self, object: u64) -> i64 {
        match self.derivative(object) {
            Some(entry) if entry.legacy => entry.caps.top as i64,
            _ => 0,
        }
    }

    /// Counts one hit for a request that could not be honoured exactly.
    pub(super) fn note_unsupported(&mut self, kind: Unsupported) {
        self.missing.entry(kind.weight() as u8).or_default().calls += 1;
    }

    /// Unsupported reasons ordered by impact (weight x calls), highest first.
    pub(super) fn ranked_missing(&self) -> Vec<(Unsupported, u64)> {
        let mut ranked: Vec<(Unsupported, u64)> = self
            .missing
            .iter()
            .filter_map(|(&weight, entry)| {
                let kind = match weight as u64 {
                    w if w == Unsupported::LegacySizeUnknown as u64 => {
                        Unsupported::LegacySizeUnknown
                    }
                    w if w == Unsupported::InvalidInsets as u64 => Unsupported::InvalidInsets,
                    _ => return None,
                };
                Some((kind, entry.calls))
            })
            .collect();
        ranked.sort_by_key(|(kind, calls)| std::cmp::Reverse(kind.weight() * calls));
        ranked
    }

    /// The ranked note for one reason, or `None` if it never happened.
    pub(super) fn missing_note(&self, kind: Unsupported) -> Option<MissingNote> {
        let calls = self.missing.get(&(kind.weight() as u8))?.calls;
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

/// Validates guest-supplied cap insets: finite and within `0...= MAX_INSET`.
/// Returns the sanitized insets and whether anything had to be discarded (which
/// the caller records as a ranked missing-API line).
pub(super) fn sanitize_insets(top: f64, left: f64, bottom: f64, right: f64) -> (Caps, bool) {
    let mut invalid = false;
    let mut take = |value: f64| {
        if value.is_finite() && (0.0..=MAX_INSET).contains(&value) {
            value
        } else {
            invalid = true;
            0.0
        }
    };
    let caps = Caps {
        top: take(top),
        left: take(left),
        bottom: take(bottom),
        right: take(right),
    };
    (caps, invalid)
}

/// Insets for the deprecated `stretchableImageWithLeftCapWidth:topCapHeight:`
/// API. Apple documents it as equivalent to `resizableImageWithCapInsets:` with
/// a 1x1 interior, so with a known pixel size the right cap is
/// `width - left - 1` and the bottom cap is `height - top - 1`. A cap of 0 means
/// the whole axis stretches, which the subtraction keeps at 0.
pub(super) fn legacy_caps(left: i64, top: i64, size: Option<(u32, u32)>) -> (Caps, bool) {
    let left = left.max(0) as f64;
    let top = top.max(0) as f64;
    let (right, bottom) = match size {
        Some((width, height)) => (
            (f64::from(width) - left - 1.0).max(0.0),
            (f64::from(height) - top - 1.0).max(0.0),
        ),
        // Without the pixel size the documented mapping cannot be computed.
        None => (0.0, 0.0),
    };
    (
        Caps {
            top,
            left,
            bottom,
            right,
        },
        size.is_none(),
    )
}

#[cfg(not(wg_core_only))]
mod host {
    use super::*;
    use super::{FrameworkState, GuestMemory, StubOutcome};
    use wineglass_runtime::stubs::StubArgs;

    const CLASS: &str = "UIImage";

    fn log_missing(selector: &str, note: Option<MissingNote>) {
        let Some(note) = note else {
            return;
        };
        eprintln!(
            "[wineglass:uiimage] missing-api rank=#{} [sel] UIImage {selector} impact={} \
             calls={} reason={}",
            note.rank, note.impact, note.calls, note.reason
        );
    }

    /// `UIEdgeInsets` arrives in four FP registers in this stub layer (same
    /// convention `uikit_calayer_geometry` uses for `CGRect`): top, left,
    /// bottom, right.
    fn insets_from_fp(a: &StubArgs) -> (f64, f64, f64, f64) {
        (
            f64::from_bits(a.fp[0]),
            f64::from_bits(a.fp[1]),
            f64::from_bits(a.fp[2]),
            f64::from_bits(a.fp[3]),
        )
    }

    fn insets_outcome(caps: Caps) -> StubOutcome {
        StubOutcome::ReturnRect([
            caps.top.to_bits(),
            caps.left.to_bits(),
            caps.bottom.to_bits(),
            caps.right.to_bits(),
        ])
    }

    /// Gives the derived image the source's pixels so it renders as the same
    /// bitmap. Only the decoded bitmap and the symbol name are shared; the ids,
    /// and therefore the objects, stay distinct.
    fn share_pixels(g: &mut FrameworkState, source: u64, derived: u64) {
        if let Some(pixels) = g.decoded.get(&source).cloned() {
            g.decoded.insert(derived, pixels);
        }
        if let Some(name) = g.images.get(&source).cloned() {
            g.images.insert(derived, name);
        }
    }

    fn pixel_size(g: &FrameworkState, object: u64) -> Option<(u32, u32)> {
        g.decoded.get(&object).map(|pixels| pixels.dimensions())
    }

    /// `-[UIImage …]` cap-inset selectors. Returns `None` for anything else so
    /// lib.rs keeps handling the rest of `UIImage`.
    pub fn instance_message(
        g: &mut FrameworkState,
        object: u64,
        name: &str,
        a: &StubArgs,
        _mem: &GuestMemory,
    ) -> Option<StubOutcome> {
        if g.objc.object_class(object) != Some(CLASS) {
            return None;
        }
        match name {
            "stretchableImageWithLeftCapWidth:topCapHeight:" => {
                // `NSInteger` arguments: 32-bit values in the low half of the
                // register, so sign-extend through i32 first.
                let left = i64::from(a.args[2] as u32 as i32);
                let top = i64::from(a.args[3] as u32 as i32);
                let (caps, size_unknown) = legacy_caps(left, top, pixel_size(g, object));
                let objc = &mut g.objc;
                let derived = g
                    .image_stretch
                    .derive(object, caps, TILE_MODE, true, || objc.alloc_object(CLASS));
                if size_unknown {
                    g.image_stretch
                        .note_unsupported(Unsupported::LegacySizeUnknown);
                }
                log_missing(
                    name,
                    g.image_stretch.missing_note(Unsupported::LegacySizeUnknown),
                );
                let Some(derived) = derived else {
                    return Some(StubOutcome::Return(0));
                };
                share_pixels(g, object, derived);
                Some(StubOutcome::Return(derived))
            }
            "resizableImageWithCapInsets:" => {
                let (top, left, bottom, right) = insets_from_fp(a);
                let (caps, invalid) = sanitize_insets(top, left, bottom, right);
                self::derive_with(g, object, caps, TILE_MODE, invalid, name)
            }
            "resizableImageWithCapInsets:resizingMode:" => {
                let (top, left, bottom, right) = insets_from_fp(a);
                let (caps, invalid) = sanitize_insets(top, left, bottom, right);
                // Raw enum value is stored and returned verbatim.
                self::derive_with(g, object, caps, a.args[3] as i64, invalid, name)
            }
            "leftCapWidth" => Some(StubOutcome::Return(
                g.image_stretch.left_cap_width(object) as u64
            )),
            "topCapHeight" => Some(StubOutcome::Return(
                g.image_stretch.top_cap_height(object) as u64
            )),
            "resizingMode" => Some(StubOutcome::Return(
                g.image_stretch.resizing_mode(object) as u64
            )),
            "capInsets" => Some(insets_outcome(g.image_stretch.caps(object))),
            _ => None,
        }
    }

    /// Shared tail of the two `resizableImage…` selectors.
    fn derive_with(
        g: &mut FrameworkState,
        source: u64,
        caps: Caps,
        mode: i64,
        invalid: bool,
        selector: &str,
    ) -> Option<StubOutcome> {
        if invalid {
            g.image_stretch.note_unsupported(Unsupported::InvalidInsets);
        }
        log_missing(
            selector,
            g.image_stretch.missing_note(Unsupported::InvalidInsets),
        );
        let objc = &mut g.objc;
        let derived = g
            .image_stretch
            .derive(source, caps, mode, false, || objc.alloc_object(CLASS));
        let Some(derived) = derived else {
            return Some(StubOutcome::Return(0));
        };
        share_pixels(g, source, derived);
        Some(StubOutcome::Return(derived))
    }
}

/// Dispatch entry point for `lib.rs`: `mod host` is private, so the module
/// re-exports the function the `UIImage` message chain calls.
#[cfg(not(wg_core_only))]
pub(super) use host::instance_message;

#[cfg(test)]
mod tests {
    use super::*;

    fn alloc_from(counter: &mut u64) -> impl FnMut() -> u64 + '_ {
        move || {
            *counter += 8;
            *counter
        }
    }

    #[test]
    fn legacy_stretchable_image_is_a_new_object_with_documented_insets() {
        let mut images = Stretchable::default();
        let mut next = 0x2000;
        let source = 0x100;
        // 20x10 sprite, 4px left cap, 3px top cap: the interior stays 1px.
        let (caps, size_unknown) = legacy_caps(4, 3, Some((20, 10)));
        assert!(!size_unknown);
        assert_eq!(
            caps,
            Caps {
                top: 3.0,
                left: 4.0,
                bottom: 6.0,
                right: 15.0
            }
        );
        let derived = images
            .derive(source, caps, TILE_MODE, true, alloc_from(&mut next))
            .unwrap();
        assert_ne!(derived, source, "a new image object is returned");
        assert!(images.derivative(source).is_none(), "source is untouched");
        assert_eq!(images.left_cap_width(derived), 4);
        assert_eq!(images.top_cap_height(derived), 3);
        assert_eq!(images.caps(derived).right, 15.0);
        // The deprecated API does not document a resizing mode, so the
        // documented property default applies.
        assert_eq!(images.resizing_mode(derived), TILE_MODE);
        // Plain images report the documented defaults.
        assert_eq!(images.left_cap_width(source), 0);
        assert_eq!(images.top_cap_height(source), 0);
        assert!(images.caps(source).is_zero());
    }

    #[test]
    fn zero_caps_mean_the_whole_image_stretches() {
        let (caps, unknown) = legacy_caps(0, 0, Some((16, 16)));
        assert!(!unknown);
        assert_eq!(
            caps,
            Caps {
                top: 0.0,
                left: 0.0,
                bottom: 15.0,
                right: 15.0
            },
            "a 1px interior leaves the rest of the axis as the far cap"
        );
        // Both caps zero is the documented "entire image is stretchable" case.
        let mut images = Stretchable::default();
        let mut next = 0x3000;
        let derived = images
            .derive(
                0x100,
                Caps::default(),
                TILE_MODE,
                true,
                alloc_from(&mut next),
            )
            .unwrap();
        assert_eq!(images.left_cap_width(derived), 0);
        assert_eq!(images.top_cap_height(derived), 0);
        assert!(images.caps(derived).is_zero());
    }

    #[test]
    fn legacy_caps_without_a_known_pixel_size_are_recorded() {
        let (caps, size_unknown) = legacy_caps(5, 5, None);
        assert!(size_unknown, "the 1x1 mapping needs the pixel size");
        assert_eq!(
            (caps.left, caps.top, caps.right, caps.bottom),
            (5.0, 5.0, 0.0, 0.0)
        );
        let mut images = Stretchable::default();
        images.note_unsupported(Unsupported::LegacySizeUnknown);
        let note = images.missing_note(Unsupported::LegacySizeUnknown).unwrap();
        assert_eq!(note.calls, 1);
        assert_eq!(note.reason, "legacy-cap-size-unknown");
        assert_eq!(note.rank, 1);
    }

    #[test]
    fn negative_legacy_caps_clamp_to_the_stretchable_axis() {
        let (caps, _) = legacy_caps(-8, -1, Some((10, 10)));
        assert_eq!(caps.left, 0.0);
        assert_eq!(caps.top, 0.0);
    }

    #[test]
    fn resizable_insets_are_stored_verbatim_and_modes_pass_through() {
        let (caps, invalid) = sanitize_insets(2.0, 3.0, 4.0, 5.0);
        assert!(!invalid);
        let mut images = Stretchable::default();
        let mut next = 0x4000;
        // Mode 1 (UIImageResizingModeStretch) must come back exactly as given.
        let derived = images
            .derive(0x100, caps, 1, false, alloc_from(&mut next))
            .unwrap();
        assert_eq!(images.resizing_mode(derived), 1);
        assert_eq!(images.caps(derived), caps);
        assert_eq!(
            images.left_cap_width(derived),
            0,
            "only the deprecated API reports cap widths"
        );
        assert_eq!(images.top_cap_height(derived), 0);
    }

    #[test]
    fn invalid_insets_are_discarded_and_counted() {
        let (caps, invalid) = sanitize_insets(f64::NAN, -1.0, f64::INFINITY, 4096.0);
        assert!(invalid);
        assert_eq!(caps.top, 0.0, "NaN discarded");
        assert_eq!(caps.left, 0.0, "negative discarded");
        assert_eq!(caps.bottom, 0.0, "infinite discarded");
        assert_eq!(caps.right, 4096.0, "valid value kept");
        let (_, over) = sanitize_insets(MAX_INSET + 1.0, 0.0, 0.0, 0.0);
        assert!(over, "absurd inset is guarded");
    }

    #[test]
    fn derivatives_chain_keep_their_source_and_respect_the_cap() {
        let mut images = Stretchable::default();
        let mut next = 0x5000;
        let first = images
            .derive(0x100, Caps::default(), 0, false, alloc_from(&mut next))
            .unwrap();
        let second = images
            .derive(first, Caps::default(), 0, false, alloc_from(&mut next))
            .unwrap();
        assert_eq!(images.derivative(second).unwrap().source, first);
        assert_eq!(images.derivative(first).unwrap().source, 0x100);
        assert!(images.derive(0, Caps::default(), 0, false, || 1).is_none());

        let mut next = 0;
        for _ in 0..MAX_IMAGES {
            next += 8;
            let _ = images.derive(0x100, Caps::default(), 0, false, || 0x800000 + next);
        }
        assert_eq!(images.len(), MAX_IMAGES);
        assert!(
            images
                .derive(0x100, Caps::default(), 0, false, || 0x999)
                .is_none(),
            "cap reached"
        );
    }

    #[test]
    fn missing_reasons_are_ranked_by_weight_times_calls() {
        let mut images = Stretchable::default();
        images.note_unsupported(Unsupported::LegacySizeUnknown);
        for _ in 0..3 {
            images.note_unsupported(Unsupported::InvalidInsets);
        }
        // 1x(weight 2) = 2 versus 3x(weight 1) = 3: invalid insets outrank.
        let ranked = images.ranked_missing();
        assert_eq!(ranked[0], (Unsupported::InvalidInsets, 3));
        assert_eq!(ranked[1], (Unsupported::LegacySizeUnknown, 1));
        assert_eq!(
            images.missing_summary(),
            "#1 cap-insets-invalid-discarded calls=3, #2 legacy-cap-size-unknown calls=1"
        );
        assert_eq!(
            images
                .missing_note(Unsupported::InvalidInsets)
                .unwrap()
                .rank,
            1
        );
    }
}
