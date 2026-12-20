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
