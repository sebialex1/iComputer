//! Window-level display control: immersive full screen and per-app orientation.
//!
//! A NativeActivity hands Rust the window but not a view hierarchy, so both of
//! these are plain Java calls on the activity through JNI. Every call reports
//! failure as a string, and the host logs it: an orientation that could not be
//! locked is a cosmetic problem, never a reason to stop the app.
//!
//! `setRequestedOrientation` is the same switch iOS uses when a bundle declares
//! only landscape or only portrait in `UISupportedInterfaceOrientations`, which
//! is what [`crate::launcher::library::LaunchOrientation`] is read from.

use android_activity::AndroidApp;
use jni::objects::JValue;

use crate::intent::with_activity;
use crate::launcher_ui::library::LaunchOrientation;

/// `ActivityInfo.SCREEN_ORIENTATION_*` values used here. The sensor variants
/// keep both landscape directions usable instead of pinning one of them.
const UNSPECIFIED: i32 = -1;
const SENSOR_LANDSCAPE: i32 = 6;
const SENSOR_PORTRAIT: i32 = 7;

/// `SYSTEM_UI_FLAG_*`: fullscreen, hidden navigation, layout stable, and
/// immersive sticky so a swipe brings the bars back only briefly.
const IMMERSIVE_STICKY: i32 = 0x1000;
const HIDE_NAVIGATION: i32 = 0x2;
const FULLSCREEN: i32 = 0x4;
const LAYOUT_STABLE: i32 = 0x100;
const LAYOUT_HIDE_NAVIGATION: i32 = 0x200;
const LAYOUT_FULLSCREEN: i32 = 0x400;

/// `WindowManager.LayoutParams.LAYOUT_IN_DISPLAY_CUTOUT_MODE_SHORT_EDGES`.
///
/// The phone's camera hole is a display cutout, and a window that does not
/// opt into laying out through it is inset by it. On this device that is an
/// 81 px strip, which in landscape comes off one side: the window ends up
/// 2259x1080 instead of 2340x1080, so every frame is both narrower than the
/// screen and pushed off centre. Extending through the cutout on the short
/// edges is what a fullscreen game does, and it is what gives the window the
/// screen's own size and aspect ratio.
const LAYOUT_IN_DISPLAY_CUTOUT_MODE_SHORT_EDGES: i32 = 1;

/// Hides the status and navigation bars and lays the window out into the
/// display cutout, for the whole activity.
///
/// The surface is resized as a result, which the host already handles through
/// its `WindowResized` path. Re-applying it after the window is recreated is
/// harmless and keeps the mode after a resume.
pub fn enter_fullscreen(app: &AndroidApp) -> Result<(), String> {
    let flags = IMMERSIVE_STICKY
        | HIDE_NAVIGATION
        | FULLSCREEN
        | LAYOUT_STABLE
        | LAYOUT_HIDE_NAVIGATION
        | LAYOUT_FULLSCREEN;
    with_activity(app, "fullscreen", |env, activity| {
        let window = env
            .call_method(activity, "getWindow", "()Landroid/view/Window;", &[])?
            .l()?;
        let decor = env
            .call_method(&window, "getDecorView", "()Landroid/view/View;", &[])?
            .l()?;
        env.call_method(
            &decor,
            "setSystemUiVisibility",
            "(I)V",
            &[JValue::Int(flags)],
        )?;
        // Opt the window into the display cutout, so its frame is the whole
        // screen instead of the screen minus the camera hole.
        let attributes = env
            .call_method(
                &window,
                "getAttributes",
                "()Landroid/view/WindowManager$LayoutParams;",
                &[],
            )?
            .l()?;
        env.set_field(
            &attributes,
            "layoutInDisplayCutoutMode",
            "I",
            JValue::Int(LAYOUT_IN_DISPLAY_CUTOUT_MODE_SHORT_EDGES),
        )?;
        env.call_method(
            &window,
            "setAttributes",
            "(Landroid/view/WindowManager$LayoutParams;)V",
            &[JValue::Object(&attributes)],
        )?;
        Ok(())
    })
}

/// Requests the orientation a bundle asks for, or releases the lock when the
/// bundle supports both.
pub fn set_orientation(app: &AndroidApp, orientation: LaunchOrientation) -> Result<(), String> {
    let code = match orientation {
        LaunchOrientation::Any => UNSPECIFIED,
        LaunchOrientation::Landscape => SENSOR_LANDSCAPE,
        LaunchOrientation::Portrait => SENSOR_PORTRAIT,
    };
    with_activity(app, "orientation", |env, activity| {
        env.call_method(
            activity,
            "setRequestedOrientation",
            "(I)V",
            &[JValue::Int(code)],
        )?;
        Ok(())
    })
}

/// Integer pixel rectangle inside a surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FitRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// Aspect-fits a `content` sized picture into a `surface`, centred, with the
/// remaining space left as bars. `inset` is the (left, top, right, bottom)
/// unsafe margin in surface pixels (for example a display cutout the window
/// was not allowed to extend into); the picture is fitted into the area
/// inside it. Degenerate sizes give an empty rectangle instead of dividing by
/// zero.
pub fn fit_viewport(surface: (u32, u32), content: (u32, u32), inset: (u32, u32, u32, u32)) -> FitRect {
    let (sw, sh) = surface;
    let (l, t, r, b) = inset;
    let aw = sw.saturating_sub(l.saturating_add(r));
    let ah = sh.saturating_sub(t.saturating_add(b));
    let (cw, ch) = content;
    if aw == 0 || ah == 0 || cw == 0 || ch == 0 {
        return FitRect { x: l.min(sw), y: t.min(sh), width: 0, height: 0 };
    }
    // Compare cw/ch against aw/ah in integers: wider content is width-bound.
    let (w, h) = if (cw as u64) * (ah as u64) >= (ch as u64) * (aw as u64) {
        let h = ((aw as u64) * (ch as u64) / (cw as u64)) as u32;
        (aw, h.max(1))
    } else {
        let w = ((ah as u64) * (cw as u64) / (ch as u64)) as u32;
        (w.max(1), ah)
    };
    FitRect { x: l + (aw - w) / 2, y: t + (ah - h) / 2, width: w, height: h }
}

/// Applies the guest's edge gesture exclusion bands to the activity's decor
/// view, so the system back gesture does not consume guest touches that start
/// at a screen edge. Returns how many rectangles were handed to the platform;
/// the bands themselves come from [`crate::gestures::exclusion_rects`], which
/// is where the dp geometry, the density conversion and the 200dp clamp live.
///
/// `View.setSystemGestureExclusionRects` is API 29 (`Build.VERSION_CODES.Q`).
/// Below that there is no system gesture to exclude, so the call is reported as
/// unavailable instead of being attempted and throwing.
pub(crate) fn apply_gesture_exclusions(
    app: &AndroidApp,
    settings: &crate::gestures::exclusion_settings::GestureExclusionSettings,
) -> Result<usize, String> {
    let sdk = AndroidApp::sdk_version();
    if sdk < 29 {
        return Err(format!(
            "gesture exclusion needs API 29, this device reports API {sdk}"
        ));
    }
    let mut applied = 0usize;
    with_activity(app, "gesture exclusion", |env, activity| {
        let window = env
            .call_method(activity, "getWindow", "()Landroid/view/Window;", &[])?
            .l()?;
        let decor = env
            .call_method(&window, "getDecorView", "()Landroid/view/View;", &[])?
            .l()?;
        // The rects are in the view's own pixels, so the view's size and its
        // density are the ones to convert the dp geometry with.
        let width = env.call_method(&decor, "getWidth", "()I", &[])?.i()?;
        let height = env.call_method(&decor, "getHeight", "()I", &[])?.i()?;
        let resources = env
            .call_method(
                &decor,
                "getResources",
                "()Landroid/content/res/Resources;",
                &[],
            )?
            .l()?;
        let metrics = env
            .call_method(
                &resources,
                "getDisplayMetrics",
                "()Landroid/util/DisplayMetrics;",
                &[],
            )?
            .l()?;
        let density = env.get_field(&metrics, "density", "F")?.f()?;
        let rects = crate::gestures::exclusion_rects(settings, width, height, density);
        let list = env.new_object(
            "java/util/ArrayList",
            "(I)V",
            &[JValue::Int(rects.len() as i32)],
        )?;
        for (left, top, right, bottom) in &rects {
            let rect = env.new_object(
                "android/graphics/Rect",
                "(IIII)V",
                &[
                    JValue::Int(*left),
                    JValue::Int(*top),
                    JValue::Int(*right),
                    JValue::Int(*bottom),
                ],
            )?;
            env.call_method(
                &list,
                "add",
                "(Ljava/lang/Object;)Z",
                &[JValue::Object(&rect)],
            )?;
        }
        env.call_method(
            &decor,
            "setSystemGestureExclusionRects",
            "(Ljava/util/List;)V",
            &[JValue::Object(&list)],
        )?;
        applied = rects.len();
        Ok(())
    })?;
    Ok(applied)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NONE: (u32, u32, u32, u32) = (0, 0, 0, 0);

    #[test]
    fn same_aspect_fills_surface() {
        let r = fit_viewport((2340, 1080), (2340, 1080), NONE);
        assert_eq!(r, FitRect { x: 0, y: 0, width: 2340, height: 1080 });
    }

    #[test]
    fn landscape_4_3_in_wide_screen_is_pillarboxed_and_centred() {
        let r = fit_viewport((2340, 1080), (1024, 768), NONE);
        assert_eq!((r.width, r.height, r.y), (1440, 1080, 0));
        assert_eq!(r.x, (2340 - 1440) / 2);
    }

    #[test]
    fn portrait_content_in_landscape_surface() {
        let r = fit_viewport((2340, 1080), (750, 1334), NONE);
        assert_eq!(r.height, 1080);
        assert_eq!(r.width, 607);
        assert_eq!(r.x, (2340 - 607) / 2);
    }

    #[test]
    fn portrait_surface_letterboxes_landscape_content() {
        let r = fit_viewport((1080, 2340), (1334, 750), NONE);
        assert_eq!(r.width, 1080);
        assert_eq!(r.height, 607);
        assert_eq!(r.y, (2340 - 607) / 2);
        assert_eq!(r.x, 0);
    }

    #[test]
    fn cutout_inset_shifts_and_shrinks_area() {
        // Window not extended through an 81px cutout on the left (2259 wide
        // area inside a 2340 surface): content must stay inside the inset.
        let r = fit_viewport((2340, 1080), (2340, 1080), (81, 0, 0, 0));
        assert!(r.x >= 81 && r.x + r.width <= 2340);
        assert_eq!((r.x, r.width, r.height, r.y), (81, 2259, 1042, 19));
        // Full-bleed (SHORT_EDGES) means no inset and exact fill.
        assert_eq!(fit_viewport((2340, 1080), (2340, 1080), NONE).x, 0);
    }

    #[test]
    fn symmetric_bars_never_differ_by_more_than_one_pixel() {
        for (sw, sh, cw, ch) in [(2340, 1080, 4, 3), (2259, 1080, 16, 9), (1081, 2340, 3, 2)] {
            let r = fit_viewport((sw, sh), (cw, ch), NONE);
            let left = r.x as i64;
            let right = (sw - r.x - r.width) as i64;
            let top = r.y as i64;
            let bottom = (sh - r.y - r.height) as i64;
            assert!((left - right).abs() <= 1 && (top - bottom).abs() <= 1);
        }
    }

    #[test]
    fn rotation_swaps_axes_consistently() {
        let a = fit_viewport((2340, 1080), (1024, 768), NONE);
        let b = fit_viewport((1080, 2340), (768, 1024), NONE);
        assert_eq!((a.width, a.height), (1440, 1080));
        assert_eq!((b.width, b.height), (1080, 1440));
    }

    #[test]
    fn degenerate_sizes_are_empty_not_panics() {
        assert_eq!(fit_viewport((0, 0), (10, 10), NONE).width, 0);
        assert_eq!(fit_viewport((100, 100), (0, 10), NONE).height, 0);
        assert_eq!(fit_viewport((100, 100), (10, 10), (60, 0, 60, 0)).width, 0);
    }
}

/// The display's refresh rate: asked of the platform and converted to the whole
/// frames per second the guest is given. Its own module because the conversion
/// has its own rules and tests; [`crate::platform`] publishes the answer at
/// startup and on every resume, since the guest launch path never sees the
/// activity the query needs.
#[path = "input_display_refresh_rate_query.rs"]
pub(crate) mod refresh_rate;
