//! Graphics: retained scene-graph types (the future UIView/CALayer model),
//! pure calculator-core logic for the StandardCalculator target, and the
//! Vulkan-rendered desktop app shell (wgpu Vulkan backend + egui, no
//! Electron, no webview).
//!
//! The shell presents the guest app as a real desktop window with a
//! phone-sized surface (390x844 logical points by default). Console output
//! is debug-only; the window is the product surface.

mod embedded;
mod guest_texture;
#[cfg(any(windows, test))]
mod log_close_event;
pub mod scene;
pub mod shell;
pub mod vulkan_rgba_batch;
pub(crate) mod window_preferences;

pub use embedded::EmbeddedShell;
pub use scene::{CalcCore, CalcKey, ColorRgba, Rect, SceneNode, TextAlign};
pub use shell::{
    probe_vulkan, render_offscreen_rgba, render_offscreen_rgba_with_mock_status, run_shell,
    run_shell_with_frames, run_shell_with_guest_lifecycle, run_shell_with_input,
    run_shell_with_input_and_foreground, DebugInfo, ForegroundSink, FrameMailbox, GuestFrameUpdate,
    MockHostStatus, SceneActionCb, SceneTextCb, ShellConfig, ShellMode, SurfacePointer,
    SurfacePointerPhase, SurfacePointerSink, WindowCloseSink,
};

/// Default logical phone surface size in points.
pub const PHONE_WIDTH: f32 = 390.0;
pub const PHONE_HEIGHT: f32 = 844.0;
pub mod resident_present;
