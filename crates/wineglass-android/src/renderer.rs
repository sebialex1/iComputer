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

pub struct Gpu {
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
        let width = width.clamp(1, max);
        let height = height.clamp(1, max);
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
            instance,
            adapter,
            surface: Some(surface),
            device,
            queue,
            config,
            renderer,
        })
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
        self.config.width = width.clamp(1, max);
        self.config.height = height.clamp(1, max);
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
        let width = width.clamp(1, max);
        let height = height.clamp(1, max);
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
        let Some(surface) = self.surface.as_ref() else {
            // No window to present to; the guest keeps running and the next
            // window presents whatever frame is current by then.
            return Ok(());
        };
        let frame = match surface.get_current_texture() {
            Ok(frame) => frame,
            Err(SurfaceError::Lost | SurfaceError::Outdated) => {
                surface.configure(&self.device, &self.config);
                return Err("surface reconfigured".into());
            }
            Err(SurfaceError::Timeout) => return Err("surface timeout".into()),
            Err(e) => return Err(format!("surface error: {e}")),
        };
        let view = frame.texture.create_view(&TextureViewDescriptor::default());
        for (id, delta) in &output.textures_delta.set {
            self.renderer
                .update_texture(&self.device, &self.queue, *id, delta);
        }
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
