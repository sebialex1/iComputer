//! `UIScreen` size and scale metrics: `scale`, `nativeScale`, `bounds`, `nativeBounds`.
//!
//! Apple documents this family as follows
//! (<https://developer.apple.com/documentation/uikit/uiscreen>):
//!
//! * `bounds` is "the bounding rectangle of the screen, measured in points"
//!   (<https://developer.apple.com/documentation/uikit/uiscreen/bounds>).
//! * `scale` is "the natural scale factor associated with the screen", which "reflects the scale
//!   factor needed to convert from the default logical coordinate space into the device coordinate
//!   space of this screen"; the default logical space is measured in points, Retina scale factors
//!   "may be `3.0` or `2.0`", and a standard-resolution display has `1.0`
//!   (<https://developer.apple.com/documentation/uikit/uiscreen/scale>).
//! * `nativeScale` is "the native scale factor for the physical screen"
//!   (<https://developer.apple.com/documentation/uikit/uiscreen/nativescale>).
//! * `nativeBounds` is "the bounding rectangle of the physical screen, measured in pixels", and
//!   "this rectangle is based on the device in a portrait-up orientation"
//!   (<https://developer.apple.com/documentation/uikit/uiscreen/nativebounds>).
//!
//! Two consequences drive this module's behaviour, both documented rather than invented:
//!
//! 1. `nativeBounds` does not rotate. Apple anchors it to the portrait-up device, so a landscape
//!    app sees `bounds` swap width and height while `nativeBounds` keeps the portrait pixel grid.
//!    A model that computed `nativeBounds` from the current `bounds` would rotate it too, and a
//!    renderer sizing its drawable from `nativeBounds` would then allocate a transposed buffer.
//! 2. `nativeBounds` and `nativeScale` can disagree with `bounds * scale` on real hardware. Apple's
//!    device table shows the iPhone Plus family rendering at a UIKit scale of `3.0` (1242 x 2208
//!    pixels) and then downsampling to a native `1080 x 1920` at a native scale of `2.608`; iOS
//!    "first renders the content at the UIKit scale factor and then scales it to fit into the
//!    native number of pixels"
//!    (<https://developer.apple.com/library/archive/documentation/DeviceInformation/Reference/iOSDeviceCompatibility/Displays/Displays.html>).
//!    This runtime models one host drawable whose pixel grid *is* `points * scale`: there is no
//!    second, separately observable native resolution to report, and the platform layer exposes no
//!    per-device downsample factor. So `nativeScale` answers the same number as `scale`, and
//!    `nativeBounds` is exactly the portrait point size multiplied by it. The invariant
//!    `nativeBounds.size == portrait bounds.size * nativeScale` therefore holds exactly, which is
//!    the property a renderer relies on; a device-specific 2.608-style downsample ratio is not
//!    modelled and is not guessed at here.
//!
//! The main screen object is also answered here. `+[UIScreen mainScreen]` describes the device's
//! own screen (<https://developer.apple.com/documentation/uikit/uiscreen/main>), and Apple's sample
//! code treats it as a stable object it can hold across calls, e.g. `[UIScreen mainScreen]` used for
//! the window frame and `self.window.screen ?: [UIScreen mainScreen]` for drawable sizing
//! (<https://developer.apple.com/library/archive/qa/qa1909/_index.html>,
//! <https://developer.apple.com/library/archive/documentation/WindowsViews/Conceptual/WindowAndScreenGuide/WindowScreenRolesinApp/WindowScreenRolesinApp.html>).
//! The shared dispatch arm allocates a fresh object on every call, which breaks pointer identity
//! between two reads of the same device screen and grows the object table without bound. This
//! module caches one handle per runtime and prefers it while it still resolves to a `UIScreen`.
//!
//! Not implemented here, and recorded as ranked missing-API lines rather than faked:
//! `+[UIScreen screens]` (an `NSArray` of attached screens; this runtime models exactly one, and
//! answering `nil` is the documented-empty shape a guest can iterate safely), `captured`,
//! `availableModes`, `preferredMode`, `currentMode`, `mirroredScreen`, and the
//! `convertPoint:toCoordinateSpace:` / `convertRect:toCoordinateSpace:` family. `brightness` and
//! `wantsSoftwareDimming` belong to `uikit_uiscreen_brightness`, and `maximumFramesPerSecond` to
//! `display_link`; this module deliberately stays out of their way.
#![allow(dead_code)]

use super::*;
use std::sync::{Mutex, OnceLock};
use wineglass_objc::missing::MissingApiLog;

/// The class this model answers for.
const CLASS: &str = "UIScreen";
/// Ranked missing-API entries echoed per first sighting of a selector.
const MISSING_SUMMARY_TOP: usize = 4;
/// Portrait-up point size used only if the display profile somehow reports an unusable size.
/// `DisplayProfile::DEFAULT` is 390 x 844 points, so this cannot differ in practice.
const FALLBACK_METRICS: ScreenMetrics = ScreenMetrics {
    portrait_points: (390.0, 844.0),
    scale: 1.0,
};

/// Selectors that generic object machinery answers; recording them as missing would be noise.
const GENERIC_SELECTORS: &[&str] = &[
    "alloc",
    "allocWithZone:",
    "new",
    "init",
    "class",
    "superclass",
    "description",
    "debugDescription",
    "copy",
    "mutableCopy",
    "retain",
    "release",
    "autorelease",
    "retainCount",
    "hash",
    "isEqual:",
    "isKindOfClass:",
    "isMemberOfClass:",
    "respondsToSelector:",
    "instancesRespondToSelector:",
    "conformsToProtocol:",
    "performSelector:",
    "performSelector:withObject:",
    "dealloc",
];

// ---------------------------------------------------------------------------------------------
// Pure model
// ---------------------------------------------------------------------------------------------

/// The documented size/scale relationship of one display.
///
/// The size is stored portrait-up, mirroring Apple's anchoring of `nativeBounds` to the portrait
/// device, so orientation can only ever change `bounds` and never `nativeBounds`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScreenMetrics {
    portrait_points: (f64, f64),
    scale: f64,
}

impl ScreenMetrics {
    /// Builds metrics from a portrait-up point size and a scale factor.
    ///
    /// Returns `None` unless both dimensions and the scale are finite and strictly positive: a
    /// zero or NaN scale would make `nativeBounds` unusable and is not a value the documented
    /// properties can carry.
    pub fn new(portrait_points: (f64, f64), scale: f64) -> Option<Self> {
        let (width, height) = portrait_points;
        let usable = width.is_finite()
            && height.is_finite()
            && width > 0.0
            && height > 0.0
            && scale.is_finite()
            && scale > 0.0;
        usable.then_some(Self {
            portrait_points,
            scale,
        })
    }

    /// The portrait-up point size this model was built from.
    pub fn portrait_points(&self) -> (f64, f64) {
        self.portrait_points
    }

    /// `UIScreen.scale`: points to device pixels, the documented 1.0 / 2.0 / 3.0 family.
    pub fn scale(&self) -> f64 {
        self.scale
    }

    /// `UIScreen.nativeScale`: native pixels per point of the physical screen.
    ///
    /// The host drawable is modelled as exactly `points * scale` pixels, so this equals `scale`;
    /// see the module note on why a downsample ratio is not invented.
    pub fn native_scale(&self) -> f64 {
        self.scale
    }

    /// `UIScreen.bounds` as `(x, y, width, height)` in points, for the given orientation.
    ///
    /// The origin is `(0, 0)`: Apple documents the screen rectangle in points and every
    /// orientation of a full-screen display starts at the origin.
    pub fn bounds(&self, landscape: bool) -> [f64; 4] {
        let (short, long) = self.portrait_points;
        let (width, height) = if landscape {
            (long, short)
        } else {
            (short, long)
        };
        [0.0, 0.0, width, height]
    }

    /// `UIScreen.nativeBounds` as `(x, y, width, height)` in pixels, always portrait-up.
    pub fn native_bounds(&self) -> [f64; 4] {
        let (width, height) = self.portrait_points;
        [0.0, 0.0, width * self.scale, height * self.scale]
    }
}

// ---------------------------------------------------------------------------------------------
// Framework glue
// ---------------------------------------------------------------------------------------------

fn missing_log() -> &'static Mutex<MissingApiLog> {
    static LOG: OnceLock<Mutex<MissingApiLog>> = OnceLock::new();
    LOG.get_or_init(|| Mutex::new(MissingApiLog::new()))
}

/// Records a selector this model does not answer and, on first sighting, emits the ranked
/// missing-API line the runtime uses everywhere else.
fn note_missing(sel: &str, is_class_method: bool, a: &StubArgs) {
    let mut log = missing_log().lock().unwrap_or_else(|p| p.into_inner());
    let first = log.record_selector(
        Some(CLASS),
        sel,
        is_class_method,
        a.on_main_thread,
        a.call_site,
    );
    if first {
        let summary = log.summary(MISSING_SUMMARY_TOP).replace('\n', " | ");
        eprintln!("[wineglass:missing-api] {summary}");
    }
}

/// The metrics of the single display this runtime models.
fn metrics(g: &FrameworkState) -> ScreenMetrics {
    let (width, height) = g.display_profile.dimensions(false);
    ScreenMetrics::new((f64::from(width), f64::from(height)), g.display_scale())
        .unwrap_or(FALLBACK_METRICS)
}

/// `+[UIScreen mainScreen]`: one stable object per runtime.
///
/// The cached handle is re-validated against the object table on every call. A handle that no
/// longer resolves to a `UIScreen` (a fresh runtime in a test, or a recycled id) is replaced rather
/// than handed out, so a stale cache can never alias a non-screen object. If it does resolve to a
/// different `UIScreen` instance, that object is still the same device screen: this runtime has one
/// display, and every `UIScreen` here reports identical metrics, so the answer stays correct.
fn main_screen(g: &mut FrameworkState) -> u64 {
    static MAIN: Mutex<Option<u64>> = Mutex::new(None);
    let mut slot = MAIN.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(handle) = *slot {
        if g.objc.object_class(handle) == Some(CLASS) {
            return handle;
        }
    }
    let handle = g.objc.alloc_object(CLASS);
    *slot = Some(handle);
    handle
}

fn rect_outcome(rect: [f64; 4]) -> StubOutcome {
    StubOutcome::ReturnRect([
        rect[0].to_bits(),
        rect[1].to_bits(),
        rect[2].to_bits(),
        rect[3].to_bits(),
    ])
}

/// Answers `UIScreen` class-side selectors. Returns `None` for every other class.
pub(super) fn class_message(
    g: &mut FrameworkState,
    class: &str,
    sel: &str,
    a: &StubArgs,
    _mem: &mut GuestMemory,
) -> Option<StubOutcome> {
    if class != CLASS {
        return None;
    }
    match sel {
        "mainScreen" => Some(StubOutcome::Return(main_screen(g))),
        // An `NSArray` of attached screens is not modelled. `nil` is the shape that makes a guest's
        // `for (UIScreen *s in [UIScreen screens])` iterate zero times instead of dereferencing a
        // fabricated array, and the missing-API line says why it is empty.
        "screens" => {
            note_missing(sel, true, a);
            Some(StubOutcome::Return(0))
        }
        _ if GENERIC_SELECTORS.contains(&sel) => None,
        _ => {
            note_missing(sel, true, a);
            None
        }
    }
}

/// Answers `UIScreen` instance selectors. Returns `None` for every other receiver.
pub(super) fn instance_message(
    g: &mut FrameworkState,
    receiver: u64,
    sel: &str,
    a: &StubArgs,
    _mem: &mut GuestMemory,
) -> Option<StubOutcome> {
    if g.objc.object_class(receiver) != Some(CLASS) {
        return None;
    }
    let metrics = metrics(g);
    match sel {
        "scale" => Some(StubOutcome::ReturnFloat(metrics.scale().to_bits())),
        "nativeScale" => Some(StubOutcome::ReturnFloat(metrics.native_scale().to_bits())),
        "bounds" => Some(rect_outcome(metrics.bounds(g.landscape))),
        "nativeBounds" => Some(rect_outcome(metrics.native_bounds())),
        _ if GENERIC_SELECTORS.contains(&sel) => None,
        _ => {
            note_missing(sel, false, a);
            None
        }
    }
}

#[cfg(test)]
mod model_tests {
    use super::*;

    fn metrics_fixture() -> ScreenMetrics {
        ScreenMetrics::new((390.0, 844.0), 2.0).expect("fixture must be usable")
    }

    #[test]
    fn portrait_bounds_equal_the_metric_point_size() {
        assert_eq!(metrics_fixture().bounds(false), [0.0, 0.0, 390.0, 844.0]);
    }

    #[test]
    fn landscape_bounds_swap_width_and_height() {
        assert_eq!(metrics_fixture().bounds(true), [0.0, 0.0, 844.0, 390.0]);
    }

    #[test]
    fn native_bounds_stay_portrait_up_in_both_orientations() {
        let metrics = metrics_fixture();
        // Apple anchors nativeBounds to the portrait-up device, so it is orientation independent.
        assert_eq!(metrics.native_bounds(), [0.0, 0.0, 780.0, 1688.0]);
        assert_eq!(metrics.native_bounds(), metrics.native_bounds());
    }

    #[test]
    fn native_bounds_are_the_portrait_points_times_native_scale() {
        let metrics = metrics_fixture();
        let (width, height) = metrics.portrait_points();
        let pixels = metrics.native_bounds();
        assert_eq!(
            pixels,
            [
                0.0,
                0.0,
                width * metrics.native_scale(),
                height * metrics.native_scale()
            ]
        );
    }

    #[test]
    fn native_scale_reports_the_modelled_host_scale() {
        // The host drawable is points * scale pixels, so the two documented scale factors agree
        // exactly instead of inventing a downsample ratio.
        for scale in [1.0, 2.0, 3.0] {
            let metrics = ScreenMetrics::new((375.0, 667.0), scale).unwrap();
            assert_eq!(metrics.native_scale(), metrics.scale());
            assert_eq!(metrics.native_bounds()[2], 375.0 * scale);
        }
    }

    #[test]
    fn unusable_metrics_are_refused() {
        assert!(ScreenMetrics::new((390.0, 844.0), 0.0).is_none());
        assert!(ScreenMetrics::new((390.0, 844.0), -2.0).is_none());
        assert!(ScreenMetrics::new((390.0, 844.0), f64::NAN).is_none());
        assert!(ScreenMetrics::new((0.0, 844.0), 2.0).is_none());
        assert!(ScreenMetrics::new((390.0, f64::INFINITY), 2.0).is_none());
        assert!(ScreenMetrics::new((390.0, 844.0), 2.0).is_some());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Arc;

    fn args(call_site: u64, on_main_thread: bool) -> StubArgs<'static> {
        let names: Arc<HashMap<u64, String>> = Arc::new(HashMap::new());
        StubArgs {
            name: "objc_msgSend",
            args: [0; 8],
            fp: [0; 8],
            call_site,
            guest_pc: 0,
            on_main_thread,
            sp: 0,
            all_regs: [0; 31],
            addr_names: names,
        }
    }

    fn float_of(outcome: Option<StubOutcome>) -> f64 {
        match outcome {
            Some(StubOutcome::ReturnFloat(bits)) => f64::from_bits(bits),
            other => panic!("expected a float, got {other:?}"),
        }
    }

    fn rect_of(outcome: Option<StubOutcome>) -> [f64; 4] {
        match outcome {
            Some(StubOutcome::ReturnRect(bits)) => [
                f64::from_bits(bits[0]),
                f64::from_bits(bits[1]),
                f64::from_bits(bits[2]),
                f64::from_bits(bits[3]),
            ],
            other => panic!("expected a rect, got {other:?}"),
        }
    }

    #[test]
    fn main_screen_is_one_stable_object() {
        let mut g = FrameworkState::new();
        let mut mem = GuestMemory::new();
        let first = match class_message(&mut g, CLASS, "mainScreen", &args(0x1000, true), &mut mem)
        {
            Some(StubOutcome::Return(handle)) => handle,
            other => panic!("expected a screen object, got {other:?}"),
        };
        assert_ne!(first, 0);
        assert_eq!(g.objc.object_class(first), Some(CLASS));
        for _ in 0..1000 {
            let again =
                match class_message(&mut g, CLASS, "mainScreen", &args(0x1000, true), &mut mem) {
                    Some(StubOutcome::Return(handle)) => handle,
                    other => panic!("expected a screen object, got {other:?}"),
                };
            assert_eq!(
                again, first,
                "mainScreen must not mint a new object per call"
            );
        }
    }

    #[test]
    fn scale_matches_the_display_density_model() {
        let mut g = FrameworkState::new();
        let screen = g.objc.alloc_object(CLASS);
        let mut mem = GuestMemory::new();
        let scale = float_of(instance_message(
            &mut g,
            screen,
            "scale",
            &args(0x2000, true),
            &mut mem,
        ));
        assert_eq!(scale, g.display_scale());
        assert!(
            scale == 1.0 || scale == 2.0 || scale == 3.0,
            "unexpected scale {scale}"
        );
    }

    #[test]
    fn native_scale_matches_scale_and_sizes_the_native_grid() {
        let mut g = FrameworkState::new();
        let screen = g.objc.alloc_object(CLASS);
        let mut mem = GuestMemory::new();
        let scale = float_of(instance_message(
            &mut g,
            screen,
            "scale",
            &args(0x2000, true),
            &mut mem,
        ));
        let native_scale = float_of(instance_message(
            &mut g,
            screen,
            "nativeScale",
            &args(0x2004, true),
            &mut mem,
        ));
        assert_eq!(native_scale, scale);
        let native = rect_of(instance_message(
            &mut g,
            screen,
            "nativeBounds",
            &args(0x2008, true),
            &mut mem,
        ));
        assert_eq!(native[0], 0.0);
        assert_eq!(native[1], 0.0);
        let native_pixels = native[2] * native[3];
        let points = ScreenMetrics::new(
            (
                f64::from(g.display_profile.dimensions(false).0),
                f64::from(g.display_profile.dimensions(false).1),
            ),
            native_scale,
        )
        .unwrap();
        assert_eq!(native, points.native_bounds());
        assert!(native_pixels > 0.0);
    }

    #[test]
    fn bounds_follow_orientation_but_native_bounds_do_not() {
        let mut g = FrameworkState::new();
        let screen = g.objc.alloc_object(CLASS);
        let mut mem = GuestMemory::new();
        let portrait_native = rect_of(instance_message(
            &mut g,
            screen,
            "nativeBounds",
            &args(0x2008, true),
            &mut mem,
        ));
        g.landscape = false;
        let portrait = rect_of(instance_message(
            &mut g,
            screen,
            "bounds",
            &args(0x200c, true),
            &mut mem,
        ));
        g.landscape = true;
        let landscape = rect_of(instance_message(
            &mut g,
            screen,
            "bounds",
            &args(0x2010, true),
            &mut mem,
        ));
        assert_eq!(portrait[2], landscape[3], "bounds must swap on rotation");
        assert_eq!(portrait[3], landscape[2], "bounds must swap on rotation");
        let native_after = rect_of(instance_message(
            &mut g,
            screen,
            "nativeBounds",
            &args(0x2014, true),
            &mut mem,
        ));
        assert_eq!(
            native_after, portrait_native,
            "nativeBounds is documented as portrait-up and must not rotate"
        );
    }

    #[test]
    fn bounds_match_the_shared_dispatch_value() {
        // The shared arm answers UIScreen bounds from `FrameworkState::screen()`; this module must
        // agree bit for bit so routing through the hook cannot change an app's layout.
        let mut g = FrameworkState::new();
        let screen = g.objc.alloc_object(CLASS);
        let mut mem = GuestMemory::new();
        for landscape in [false, true] {
            g.landscape = landscape;
            let (width, height) = g.screen();
            let rect = rect_of(instance_message(
                &mut g,
                screen,
                "bounds",
                &args(0x2018, true),
                &mut mem,
            ));
            assert_eq!(rect, [0.0, 0.0, f64::from(width), f64::from(height)]);
        }
    }

    #[test]
    fn other_classes_are_untouched() {
        let mut g = FrameworkState::new();
        let view = g.objc.alloc_object("UIView");
        let mut mem = GuestMemory::new();
        assert!(instance_message(&mut g, view, "bounds", &args(0x2020, true), &mut mem).is_none());
        assert!(class_message(
            &mut g,
            "UIView",
            "mainScreen",
            &args(0x2024, true),
            &mut mem
        )
        .is_none());
    }

    #[test]
    fn unsupported_selectors_are_ranked_not_faked() {
        let mut g = FrameworkState::new();
        let screen = g.objc.alloc_object(CLASS);
        let mut mem = GuestMemory::new();
        assert!(
            instance_message(&mut g, screen, "captured", &args(0x2028, true), &mut mem).is_none()
        );
        let summary = missing_log()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .summary(MISSING_SUMMARY_TOP);
        assert!(summary.contains("UIScreen captured"), "{summary}");
        assert!(
            summary.contains("impact="),
            "ranked summary missing impact: {summary}"
        );
        // Generic object machinery must not fill the log with noise.
        let full = missing_log()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .summary(usize::MAX);
        assert!(!full.contains("UIScreen retain"), "{full}");
    }
}
