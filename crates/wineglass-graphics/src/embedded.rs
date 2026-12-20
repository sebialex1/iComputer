//! Embedded shell for hosts that own their own event loop.
//!
//! The desktop window drives `ShellApp` from a winit loop. Android has no winit
//! loop: the activity hands us a native window and input events directly. This
//! wrapper exposes exactly the per-frame pieces that loop uses, so the guest
//! screen, status bar, touch routing and texture upload are the same code on
//! both platforms instead of a second renderer that could drift.

use egui::{Context, FullOutput, RawInput};

use crate::shell::{PointerEventTimes, ShellApp, ShellConfig, ShellMode, SurfacePointerSink};
use crate::{FrameMailbox, GuestFrameUpdate};

pub struct EmbeddedShell {
    app: ShellApp,
    frames: Option<FrameMailbox>,
}

impl EmbeddedShell {
    pub fn new(config: ShellConfig) -> Self {
        Self {
            app: ShellApp::with_window_preferences(
                config,
                crate::window_preferences::WindowPreferences::from_env(),
            ),
            frames: None,
        }
    }

    /// Guest display updates arrive through the same mailbox the desktop shell
    /// uses, so a slow host never queues obsolete frames.
    pub fn set_frames(&mut self, frames: FrameMailbox) {
        self.frames = Some(frames);
    }

    pub fn set_pointer(&mut self, sink: SurfacePointerSink) {
        self.app.surface_pointer = Some(sink);
    }

    /// Replaces the presented scene with the newest guest frame, if any.
    pub fn apply_latest_frame(&mut self) -> Option<GuestFrameUpdate> {
        let frame = self
            .frames
            .as_ref()
            .and_then(FrameMailbox::take_for_redraw)?;
        if let ShellMode::GuestScene { scene, .. } = &mut self.app.config.mode {
            *scene = frame.scene.clone();
        }
        Some(frame)
    }

    /// Draws one frame and returns what the host should present.
    pub fn frame(
        &mut self,
        raw: RawInput,
        device: &std::sync::Arc<wgpu::Device>,
        queue: &wgpu::Queue,
        renderer: &mut egui_wgpu::Renderer,
    ) -> (Context, FullOutput) {
        self.apply_latest_frame();
        self.app
            .prepare_guest_sampler_textures(device, queue, renderer);
        let ctx = self.app.egui_ctx.clone();
        ctx.begin_frame(raw);
        self.app.ui(&ctx, false, &PointerEventTimes::default());
        let output = ctx.end_frame();
        (ctx, output)
    }
}
