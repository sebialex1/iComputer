//! Wineglass for Android: the launcher, the guest host and the Vulkan surface,
//! packaged as a NativeActivity shared library.
//!
//! Android runs the same interpreter and framework stubs as the desktop build.
//! Nothing here emulates an iPhone, boots iOS, or decrypts app binaries.

mod appdata;
mod audio;
mod display;
#[allow(dead_code)]
mod gestures;
mod guest;
mod intent;
mod launcher_ui;
mod logfile;
mod platform;
mod renderer;
mod touch;

use android_activity::AndroidApp;

#[no_mangle]
pub fn android_main(app: AndroidApp) {
    platform::run(app);
}
