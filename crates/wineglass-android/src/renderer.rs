//! Vulkan surface and egui painting for the Android activity window.
//!
//! The surface is rebuilt whenever Android reports a new native window
//! (resume, rotation, or surface recreation) and dropped when the window goes
//! away, which is the whole swapchain lifecycle on Android.

use std::ffi::c_void;
use std::ptr::NonNull;

use egui_wgpu::ScreenDescriptor;
use raw_window_handle::{
    AndroidDisplayHandle, AndroidNdkWindowHandle, RawDisplayHandle, RawWindowHandle,
};
use wgpu::{
    Backends, Color, CommandEncoderDescriptor, Device, DeviceDescriptor, Instance,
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
    pub surface: Surface<'static>,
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
                // is smaller than a phone screen in portrait (1080x2259 on an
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
            surface,
            device,
            queue,
            config,
            renderer,
        })
    }

    /// Split borrows for hosts that paint guest textures before the UI pass.
    pub fn parts(&mut self) -> (&std::sync::Arc<Device>, &Queue, &mut egui_wgpu::Renderer) {
        (&self.device, &self.queue, &mut self.renderer)
    }

    pub fn size(&self) -> [u32; 2] {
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
        self.surface.configure(&self.device, &self.config);
    }

    pub fn paint(&mut self, ctx: &egui::Context, output: egui::FullOutput) -> Result<(), String> {
        let frame = match self.surface.get_current_texture() {
            Ok(frame) => frame,
            Err(SurfaceError::Lost | SurfaceError::Outdated) => {
                self.surface.configure(&self.device, &self.config);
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
