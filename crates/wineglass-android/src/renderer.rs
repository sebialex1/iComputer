//! Vulkan surface and egui painting for the Android activity window.
//!
//! The native window is not stable: going home destroys it and returning hands
//! back a new one. Only the swapchain belongs to that window, so this holds the
//! instance, adapter, device and egui renderer across the whole activity and
//! rebuilds just the surface when the window changes. Every texture egui and
//! the guest have uploaded lives on the device, and egui only sends a texture
//! once, so recreating the device would leave every mesh skipped and the screen
//! black until the app was relaunched.

use std::ffi::c_void;
use std::ptr::NonNull;

use egui_wgpu::ScreenDescriptor;
use raw_window_handle::{
    AndroidDisplayHandle, AndroidNdkWindowHandle, RawDisplayHandle, RawWindowHandle,
};
use wgpu::{
    Adapter, Backends, Color, CommandEncoderDescriptor, Device, DeviceDescriptor, Instance,
    InstanceDescriptor, LoadOp, Operations, PresentMode, Queue, RenderPassColorAttachment,
    RenderPassDescriptor, StoreOp, Surface, SurfaceConfiguration, SurfaceError,
    SurfaceTargetUnsafe, TextureFormat, TextureViewDescriptor,
};

pub const CLEAR: Color = Color {
    r: 0.024,
    g: 0.027,
    b: 0.035,
    a: 1.0,
};

/// Clears to the app background colour. Used until the UI draws.
pub fn clear_color() -> Color {
    CLEAR
}

/// What to do about a failed swapchain acquire. Kept separate from wgpu types'
/// side effects so the policy can be unit tested on the desktop.
#[derive(Debug, PartialEq, Eq)]
pub enum AcquireAction {
    /// Swapchain is stale (rotation, window replaced): reconfigure, retry next frame.
    Reconfigure,
    /// Transient; skip this frame.
    Skip,
    /// Device cannot continue; the host must rebuild the GPU.
    Rebuild,
}

pub fn classify_acquire_error(error: &SurfaceError) -> AcquireAction {
    match error {
        SurfaceError::Lost | SurfaceError::Outdated => AcquireAction::Reconfigure,
        SurfaceError::Timeout => AcquireAction::Skip,
        SurfaceError::OutOfMemory => AcquireAction::Rebuild,
    }
}

/// Clamps a window size to what the device can allocate; never zero.
pub fn clamp_extent(width: u32, height: u32, max: u32) -> (u32, u32) {
    (width.clamp(1, max.max(1)), height.clamp(1, max.max(1)))
}

pub struct Gpu {
    /// Set by the driver callback when the device is lost; every texture on it
    /// is gone, so the host must build a new `Gpu`.
    lost: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Kept so a new window can get a surface without a new device: a surface
    /// can only be created from the instance that made it, and its swapchain
    /// only configured with the adapter it was matched against.
    instance: Instance,
    adapter: Adapter,
    /// The swapchain for the current native window, or `None` while the
    /// activity has no window at all (paused, or between windows).
    surface: Option<Surface<'static>>,
    /// Shared so guest-texture uploads can hold the same handle the graphics
    /// shell needs; `Arc` derefs to `Device` for every plain wgpu call.
    pub device: std::sync::Arc<Device>,
    pub queue: Queue,
    pub config: SurfaceConfiguration,
    renderer: egui_wgpu::Renderer,
}

impl Gpu {
    pub fn new(window: *mut c_void, width: u32, height: u32) -> Result<Self, String> {
        if width == 0 || height == 0 {
            return Err("native window has no size yet".into());
        }
        let handle = NonNull::new(window).ok_or("native window handle is null")?;
        let instance = Instance::new(InstanceDescriptor {
            backends: Backends::VULKAN,
            ..Default::default()
        });
        let surface = unsafe {
            instance
                .create_surface_unsafe(SurfaceTargetUnsafe::RawHandle {
                    raw_display_handle: RawDisplayHandle::Android(AndroidDisplayHandle::new()),
                    raw_window_handle: RawWindowHandle::AndroidNdk(AndroidNdkWindowHandle::new(
                        handle,
                    )),
                })
                .map_err(|e| format!("Vulkan surface unavailable: {e}"))?
        };
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            force_fallback_adapter: false,
            compatible_surface: Some(&surface),
        }))
        .ok_or("no Vulkan adapter for this surface")?;
        let (device, queue) = pollster::block_on(adapter.request_device(
            &DeviceDescriptor {
                label: Some("wineglass-android"),
                required_features: wgpu::Features::empty(),
                // downlevel_defaults caps max_texture_dimension_2d at 2048, which
                // is smaller than a phone screen in portrait (1080x2340 on an
                // S22). Configuring the surface then fails validation and wgpu
                // panics, which aborts the process before anything is drawn.
                // Take the resolution-dependent limits from the adapter instead.
                required_limits:
                    wgpu::Limits::downlevel_defaults().using_resolution(adapter.limits()),
            },
            None,
        ))
        .map_err(|e| format!("Vulkan device unavailable: {e}"))?;
        let lost = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        {
            let lost = lost.clone();
            device.set_device_lost_callback(move |reason, message| {
                eprintln!("wgpu device lost ({reason:?}): {message}");
                lost.store(true, std::sync::atomic::Ordering::SeqCst);
            });
        }
        // The default handler panics, which aborts the whole app on one bad
        // validation error. Log it instead.
        device.on_uncaptured_error(Box::new(|error| eprintln!("wgpu error: {error}")));
        let caps = surface.get_capabilities(&adapter);
        let format = caps
            .formats
            .iter()
            .copied()
            .find(TextureFormat::is_srgb)
            .or_else(|| caps.formats.first().copied())
            .ok_or("surface reported no texture formats")?;
        // Configure never panics on a surface larger than the device allows.
        let max = device.limits().max_texture_dimension_2d;
        let (width, height) = clamp_extent(width, height, max);
        let present_mode = if caps.present_modes.contains(&PresentMode::Mailbox) {
            PresentMode::Mailbox
        } else {
            PresentMode::Fifo
        };
        let config = SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            width,
            height,
            present_mode,
            alpha_mode: caps.alpha_modes[0],
            view_formats: vec![],
            desired_maximum_frame_latency: 2,
        };
        surface.configure(&device, &config);
        let renderer = egui_wgpu::Renderer::new(&device, format, None, 1);
        let device = std::sync::Arc::new(device);
        Ok(Self {
            lost,
            instance,
            adapter,
            surface: Some(surface),
            device,
            queue,
            config,
            renderer,
        })
    }

    /// Whether the driver reported the device lost (or it ran out of memory).
    pub fn is_lost(&self) -> bool {
        self.lost.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Lets the driver release resources that finished work no longer needs.
    /// Called on pause and low-memory signals.
    pub fn trim(&self) {
        self.device.poll(wgpu::Maintain::Poll);
    }

    /// Whether a window surface is currently attached.
    pub fn has_surface(&self) -> bool {
        self.surface.is_some()
    }

    /// Points the existing device at a new native window.
    ///
    /// Android destroys the native window on pause and hands back a different
    /// one on resume, but the Vulkan device survives that. Reusing it keeps
    /// every uploaded texture (the egui font atlas, guest frames, launcher
    /// icons) valid, which a new device cannot: egui only sends a texture the
    /// first time it is created, so a rebuilt renderer has no atlas and skips
    /// every mesh, leaving the screen on the clear colour.
    pub fn attach(&mut self, window: *mut c_void, width: u32, height: u32) -> Result<(), String> {
        if width == 0 || height == 0 {
            return Err("native window has no size yet".into());
        }
        let handle = NonNull::new(window).ok_or("native window handle is null")?;
        let surface = unsafe {
            self.instance
                .create_surface_unsafe(SurfaceTargetUnsafe::RawHandle {
                    raw_display_handle: RawDisplayHandle::Android(AndroidDisplayHandle::new()),
                    raw_window_handle: RawWindowHandle::AndroidNdk(AndroidNdkWindowHandle::new(
                        handle,
                    )),
                })
                .map_err(|e| format!("Vulkan surface unavailable: {e}"))?
        };
        // The renderer is built for one texture format and its pipelines cannot
        // be moved to another, so a window that cannot present the format the
        // device was configured with is reported instead of configured anyway.
        let caps = surface.get_capabilities(&self.adapter);
        if !caps.formats.contains(&self.config.format) {
            return Err(format!(
                "new window does not support {:?}",
                self.config.format
            ));
        }
        if !caps.present_modes.contains(&self.config.present_mode) {
            self.config.present_mode = PresentMode::Fifo;
        }
        if !caps.alpha_modes.contains(&self.config.alpha_mode) {
            let first = *caps
                .alpha_modes
                .first()
                .ok_or("new window reported no alpha modes")?;
            self.config.alpha_mode = first;
        }
        let max = self.device.limits().max_texture_dimension_2d;
        (self.config.width, self.config.height) = clamp_extent(width, height, max);
        surface.configure(&self.device, &self.config);
        // Assigning drops the old surface, and with it the swapchain for the
        // window Android already destroyed.
        self.surface = Some(surface);
        Ok(())
    }

    /// Drops the swapchain for a window that is going away, keeping the device
    /// and everything uploaded to it. Returns whether there was a surface.
    pub fn release_window(&mut self) -> bool {
        self.surface.take().is_some()
    }

    /// Split borrows for hosts that paint guest textures before the UI pass.
    pub fn parts(&mut self) -> (&std::sync::Arc<Device>, &Queue, &mut egui_wgpu::Renderer) {
        (&self.device, &self.queue, &mut self.renderer)
    }

    /// The size to lay the UI out at. Zero while there is no window, which the
    /// host reads as "nothing to present yet".
    pub fn size(&self) -> [u32; 2] {
        if self.surface.is_none() {
            return [0, 0];
        }
        [self.config.width, self.config.height]
    }

    /// Sizes the swapchain to the current window, clamped to what the driver
    /// supports so a rotation cannot configure an impossible surface.
    pub fn resize(&mut self, width: u32, height: u32) {
        let max = self.device.limits().max_texture_dimension_2d;
        let (width, height) = clamp_extent(width, height, max);
        if width == self.config.width && height == self.config.height {
            return;
        }
        self.config.width = width;
        self.config.height = height;
        if let Some(surface) = self.surface.as_ref() {
            surface.configure(&self.device, &self.config);
        }
    }

    pub fn paint(&mut self, ctx: &egui::Context, output: egui::FullOutput) -> Result<(), String> {
        // egui sends each texture (font atlas, icons) exactly once, so the
        // upload must happen even when this frame cannot be presented;
        // otherwise a lost swapchain or a missing window drops the atlas for
        // good and every later frame is blank.
        for (id, delta) in &output.textures_delta.set {
            self.renderer
                .update_texture(&self.device, &self.queue, *id, delta);
        }
        let Some(surface) = self.surface.as_ref() else {
            for id in output.textures_delta.free {
                self.renderer.free_texture(&id);
            }
            return Ok(());
        };
        let frame = match surface.get_current_texture() {
            Ok(frame) => frame,
            Err(error) => {
                for id in &output.textures_delta.free {
                    self.renderer.free_texture(id);
                }
                return match classify_acquire_error(&error) {
                    AcquireAction::Reconfigure => {
                        surface.configure(&self.device, &self.config);
                        Err("surface reconfigured".into())
                    }
                    AcquireAction::Skip => Err("surface timeout".into()),
                    AcquireAction::Rebuild => {
                        self.lost.store(true, std::sync::atomic::Ordering::SeqCst);
                        Err(format!("surface error: {error}"))
                    }
                };
            }
        };
        let view = frame.texture.create_view(&TextureViewDescriptor::default());
        let pixels_per_point = output.pixels_per_point;
        let shapes = ctx.tessellate(output.shapes, pixels_per_point);
        let descriptor = ScreenDescriptor {
            size_in_pixels: [self.config.width, self.config.height],
            pixels_per_point,
        };
        let mut encoder = self
            .device
            .create_command_encoder(&CommandEncoderDescriptor {
                label: Some("wineglass-ui"),
            });
        let staged = self.renderer.update_buffers(
            &self.device,
            &self.queue,
            &mut encoder,
            &shapes,
            &descriptor,
        );
        self.queue.submit(staged);
        {
            let mut pass = encoder.begin_render_pass(&RenderPassDescriptor {
                label: Some("wineglass-ui-pass"),
                color_attachments: &[Some(RenderPassColorAttachment {
                    view: &view,
                    resolve_target: None,
                    ops: Operations {
                        load: LoadOp::Clear(CLEAR),
                        store: StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
            });
            self.renderer.render(&mut pass, &shapes, &descriptor);
        }
        self.queue.submit(Some(encoder.finish()));
        frame.present();
        for id in output.textures_delta.free {
            self.renderer.free_texture(&id);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_swapchain_reconfigures() {
        assert_eq!(classify_acquire_error(&SurfaceError::Lost), AcquireAction::Reconfigure);
        assert_eq!(classify_acquire_error(&SurfaceError::Outdated), AcquireAction::Reconfigure);
    }

    #[test]
    fn timeout_skips_and_oom_rebuilds() {
        assert_eq!(classify_acquire_error(&SurfaceError::Timeout), AcquireAction::Skip);
        assert_eq!(classify_acquire_error(&SurfaceError::OutOfMemory), AcquireAction::Rebuild);
    }

    #[test]
    fn extent_is_never_zero_or_over_limit() {
        assert_eq!(clamp_extent(0, 0, 4096), (1, 1));
        assert_eq!(clamp_extent(1080, 2340, 2048), (1080, 2048));
        assert_eq!(clamp_extent(5000, 10, 0), (1, 1));
    }
}
