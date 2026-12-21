use crate::ui::Launcher;
use anyhow::{Context, Result};
use std::{fs, path::Path, sync::Arc};
use wgpu::{Color, CommandEncoder, Device, Queue, TextureView};
use winit::{
    dpi::LogicalSize,
    event::{Event, WindowEvent},
    event_loop::EventLoopBuilder,
    window::{Theme, WindowBuilder},
};

const WIDTH: u32 = 580;
const HEIGHT: u32 = 315;
const STARTUP: [u32; 2] = [880, 478];

fn fitted_startup(available: [f64; 2]) -> LogicalSize<u32> {
    let factor = (available[0] / STARTUP[0] as f64)
        .min(available[1] / STARTUP[1] as f64)
        .min(1.)
        .max(0.4);
    LogicalSize::new(
        (STARTUP[0] as f64 * factor) as u32,
        (STARTUP[1] as f64 * factor) as u32,
    )
}

fn launcher_zoom(width: f64, height: f64) -> f32 {
    (width / WIDTH as f64)
        .min(height / HEIGHT as f64)
        .clamp(0.78, 1.8) as f32
}

fn adjust_zoom(ctx: &egui::Context, window: &winit::window::Window) {
    let logical = window.inner_size().to_logical::<f64>(window.scale_factor());
    ctx.set_zoom_factor(launcher_zoom(logical.width, logical.height));
}

struct Painter {
    device: Device,
    queue: Queue,
    renderer: egui_wgpu::Renderer,
}
impl Painter {
    fn new(adapter: &wgpu::Adapter, format: wgpu::TextureFormat) -> Result<Self> {
        let (device, queue) = pollster::block_on(adapter.request_device(
            &wgpu::DeviceDescriptor {
                label: Some("wineglass-launcher"),
                required_features: wgpu::Features::empty(),
                required_limits: wgpu::Limits::downlevel_defaults(),
            },
            None,
        ))?;
        let renderer = egui_wgpu::Renderer::new(&device, format, None, 1);
        Ok(Self {
            device,
            queue,
            renderer,
        })
    }
    fn frame(
        &mut self,
        ctx: &egui::Context,
        output: egui::FullOutput,
        view: &TextureView,
        size: [u32; 2],
    ) -> CommandEncoder {
        for (id, tex) in &output.textures_delta.set {
            self.renderer
                .update_texture(&self.device, &self.queue, *id, tex);
        }
        let shapes = ctx.tessellate(output.shapes, output.pixels_per_point);
        let desc = egui_wgpu::ScreenDescriptor {
            size_in_pixels: size,
            pixels_per_point: output.pixels_per_point,
        };
        let mut enc = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        let upload =
            self.renderer
                .update_buffers(&self.device, &self.queue, &mut enc, &shapes, &desc);
        self.queue.submit(upload);
        {
            let mut pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("launcher-ui"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(Color {
                            r: 0.02,
                            g: 0.026,
                            b: 0.03,
                            a: 1.,
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            self.renderer.render(&mut pass, &shapes, &desc);
        }
        for id in output.textures_delta.free {
            self.renderer.free_texture(&id);
        }
        enc
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum WindowKind {
    Library,
    #[cfg(target_os = "linux")]
    GameLog,
}

pub fn run(mut app: Launcher) -> Result<()> {
    run_window(WindowKind::Library, move |ctx, light| {
        app.set_system_light(light);
        app.paint(ctx)
    })
}

pub(crate) fn run_window(
    kind: WindowKind,
    mut paint: impl FnMut(&egui::Context, bool) -> crate::ui::WindowAction + 'static,
) -> Result<()> {
    let library = kind == WindowKind::Library;
    let events = EventLoopBuilder::<std::time::Instant>::with_user_event().build()?;
    let window = Arc::new(
        WindowBuilder::new()
            .with_title(if library {
                wineglass_launcher::BUILD_TITLE
            } else {
                "Wineglass Game Log"
            })
            .with_inner_size(LogicalSize::new(STARTUP[0], STARTUP[1]))
            .with_min_inner_size(LogicalSize::new(400., 235.))
            .with_decorations(!library)
            .with_visible(false)
            .build(&events)?,
    );
    if let Some(monitor) = window
        .current_monitor()
        .or_else(|| window.primary_monitor())
    {
        let logical = monitor.size().to_logical::<f64>(monitor.scale_factor());
        let target = fitted_startup([
            (logical.width - 42.).max(400.),
            (logical.height - 76.).max(235.),
        ]);
        let _ = window.request_inner_size(target);
    }
    let ctx = launcher_context();
    if library {
        adjust_zoom(&ctx, &window);
        #[cfg(windows)]
        round_windows_corner(&window, true);
    }
    let mut egui = egui_winit::State::new(
        ctx.clone(),
        egui::ViewportId::ROOT,
        &*window,
        Some(window.scale_factor() as f32),
        None,
    );
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
        backends: wgpu::Backends::PRIMARY,
        ..Default::default()
    });
    let surface = instance.create_surface(window.clone())?;
    let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        compatible_surface: Some(&surface),
        ..Default::default()
    }))
    .context("No supported graphics adapter for the Wineglass launcher")?;
    let size = window.inner_size();
    let mut config = surface
        .get_default_config(&adapter, size.width.max(1), size.height.max(1))
        .context("No supported launcher window format")?;
    let caps = surface.get_capabilities(&adapter);
    config.format = caps
        .formats
        .iter()
        .copied()
        .find(wgpu::TextureFormat::is_srgb)
        .unwrap_or(config.format);
    let mut painter = Painter::new(&adapter, config.format)?;
    surface.configure(&painter.device, &config);
    let proxy = events.create_proxy();
    ctx.set_request_repaint_callback(move |info| {
        if let Some(at) = std::time::Instant::now().checked_add(info.delay) {
            let _ = proxy.send_event(at);
        }
    });
    let mut system_light = window.theme() == Some(Theme::Light);
    window.set_visible(true);
    window.request_redraw();
    let mut next = Some(std::time::Instant::now());
    events.run(move |event, elwt| match event {
        Event::UserEvent(at) => {
            next = Some(next.map_or(at, |prev| prev.min(at)));
        }
        Event::AboutToWait => {
            if let Some(at) = next {
                if std::time::Instant::now() >= at {
                    window.request_redraw();
                    next = None;
                    elwt.set_control_flow(winit::event_loop::ControlFlow::Wait);
                } else {
                    elwt.set_control_flow(winit::event_loop::ControlFlow::WaitUntil(at));
                }
            } else {
                elwt.set_control_flow(winit::event_loop::ControlFlow::Wait);
            }
        }
        Event::WindowEvent { event, window_id } if window_id == window.id() => {
            // egui-winit also flags RedrawRequested for repaint. This event
            // already paints below; requesting it again keeps the GPU busy
            // even when the launcher is idle behind the game.
            if egui.on_window_event(&window, &event).repaint
                && !matches!(event, WindowEvent::RedrawRequested)
            {
                window.request_redraw();
            }
            match event {
                WindowEvent::CloseRequested => elwt.exit(),
                WindowEvent::ThemeChanged(theme) => {
                    system_light = theme == Theme::Light;
                    window.request_redraw();
                }
                WindowEvent::Resized(sz) if sz.width > 0 && sz.height > 0 => {
                    if library {
                        adjust_zoom(&ctx, &window);
                        #[cfg(windows)]
                        round_windows_corner(&window, false);
                    }
                    config.width = sz.width;
                    config.height = sz.height;
                    surface.configure(&painter.device, &config);
                    window.request_redraw();
                }
                WindowEvent::RedrawRequested => {
                    let mut a = Default::default();
                    let out = ctx.run(egui.take_egui_input(&window), |ctx| {
                        a = paint(ctx, system_light);
                    });
                    if a.close {
                        elwt.exit();
                        return;
                    }
                    if a.minimize {
                        window.set_minimized(true);
                    }
                    if a.toggle_max {
                        window.set_maximized(!window.is_maximized());
                    }
                    if a.drag {
                        let _ = window.drag_window();
                    }
                    let delay = out
                        .viewport_output
                        .get(&egui::ViewportId::ROOT)
                        .map(|p| p.repaint_delay)
                        .unwrap_or(std::time::Duration::MAX);
                    let delay = if library {
                        delay.min(std::time::Duration::from_secs(2))
                    } else {
                        delay
                    };
                    next = std::time::Instant::now().checked_add(delay);
                    egui.handle_platform_output(&window, out.platform_output.clone());
                    let tex = match surface.get_current_texture() {
                        Ok(tex) => tex,
                        Err(wgpu::SurfaceError::Lost | wgpu::SurfaceError::Outdated) => {
                            surface.configure(&painter.device, &config);
                            window.request_redraw();
                            return;
                        }
                        Err(wgpu::SurfaceError::OutOfMemory) => {
                            crate::record_failure("GPU surface ran out of memory");
                            elwt.exit();
                            return;
                        }
                        Err(wgpu::SurfaceError::Timeout) => return,
                    };
                    let view = tex.texture.create_view(&Default::default());
                    let enc = painter.frame(&ctx, out, &view, [config.width, config.height]);
                    painter.queue.submit(Some(enc.finish()));
                    window.pre_present_notify();
                    tex.present();
                }
                _ => {}
            }
        }
        _ => {}
    })?;
    Ok(())
}

pub fn capture(app: &mut Launcher, dir: &Path, large: bool) -> Result<()> {
    let [width, height] = if large { STARTUP } else { [WIDTH, HEIGHT] };
    let zoom = launcher_zoom(f64::from(width), f64::from(height));
    fs::create_dir_all(dir)?;
    let instance = wgpu::Instance::default();
    let adapter =
        pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions::default()))
            .context("No GPU for offscreen launcher verification")?;
    let format = wgpu::TextureFormat::Rgba8UnormSrgb;
    let mut painter = Painter::new(&adapter, format)?;
    let ctx = launcher_context();
    ctx.set_zoom_factor(zoom);
    app.capture_ready(&ctx);
    let size = wgpu::Extent3d {
        width: width,
        height: height,
        depth_or_array_layers: 1,
    };
    let texture = painter.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("launcher-capture"),
        size,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let row = (width * 4).div_ceil(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT)
        * wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
    let buffer = painter.device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("launcher-capture-readback"),
        size: (row * height) as u64,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let view = texture.create_view(&Default::default());
    for screen in ["library", "info", "folders", "appearance"] {
        app.capture_screen(screen);
        for i in 0..3 {
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(width as f32 / zoom, height as f32 / zoom),
                )),
                ..Default::default()
            };
            let out = ctx.run(raw, |ctx| {
                app.paint(ctx);
            });
            let mut enc = painter.frame(&ctx, out, &view, [width, height]);
            if i == 2 {
                enc.copy_texture_to_buffer(
                    wgpu::ImageCopyTexture {
                        texture: &texture,
                        mip_level: 0,
                        origin: wgpu::Origin3d::ZERO,
                        aspect: wgpu::TextureAspect::All,
                    },
                    wgpu::ImageCopyBuffer {
                        buffer: &buffer,
                        layout: wgpu::ImageDataLayout {
                            offset: 0,
                            bytes_per_row: Some(row),
                            rows_per_image: Some(height),
                        },
                    },
                    size,
                );
            }
            painter.queue.submit(Some(enc.finish()));
        }
        let slice = buffer.slice(..);
        let (tx, rx) = std::sync::mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |r| {
            let _ = tx.send(r);
        });
        painter.device.poll(wgpu::Maintain::Wait);
        rx.recv()??;
        let data = slice.get_mapped_range();
        let pixels: Vec<_> = data
            .chunks_exact(row as usize)
            .flat_map(|r| r[..(width * 4) as usize].iter().copied())
            .collect();
        drop(data);
        buffer.unmap();
        let file = fs::File::create(dir.join(format!("{screen}.png")))?;
        let mut enc = png::Encoder::new(file, width, height);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        enc.write_header()?.write_image_data(&pixels)?;
    }
    Ok(())
}
fn launcher_context() -> egui::Context {
    let ctx = egui::Context::default();
    #[cfg(windows)]
    if let Some(windows) = std::env::var_os("WINDIR") {
        let fonts = std::path::PathBuf::from(windows).join("Fonts");
        let mut defs = egui::FontDefinitions::default();
        for (index, name, file) in [
            (0, "segoe-ui", "segoeui.ttf"),
            (1, "segoe-symbol", "seguisym.ttf"),
        ] {
            if let Ok(data) = std::fs::read(fonts.join(file)) {
                defs.font_data
                    .insert(name.into(), egui::FontData::from_owned(data).into());
                let family = defs
                    .families
                    .entry(egui::FontFamily::Proportional)
                    .or_default();
                family.insert(index.min(family.len()), name.into());
            }
        }
        ctx.set_fonts(defs);
    }
    ctx
}
#[cfg(windows)]
fn round_windows_corner(window: &winit::window::Window, request_dwm: bool) {
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let Ok(handle) = window.window_handle() else {
        return;
    };
    let RawWindowHandle::Win32(handle) = handle.as_raw() else {
        return;
    };
    let hwnd = handle.hwnd.get();
    #[link(name = "dwmapi")]
    extern "system" {
        fn DwmSetWindowAttribute(hwnd: isize, attr: u32, value: *const u32, len: u32) -> i32;
    }
    #[link(name = "gdi32")]
    extern "system" {
        fn CreateRoundRectRgn(
            left: i32,
            top: i32,
            right: i32,
            bottom: i32,
            w: i32,
            h: i32,
        ) -> isize;
        fn DeleteObject(object: isize) -> i32;
    }
    #[link(name = "user32")]
    extern "system" {
        fn SetWindowRgn(hwnd: isize, region: isize, redraw: i32) -> i32;
    }
    if request_dwm {
        const WINDOW_CORNER_PREFERENCE: u32 = 33;
        const ROUND: u32 = 2;
        // Invalid/unsupported on older Windows; it never prevents the window from opening.
        unsafe {
            DwmSetWindowAttribute(hwnd, WINDOW_CORNER_PREFERENCE, &ROUND, 4);
        }
    }
    let sz = window.outer_size();
    if sz.width < 2 || sz.height < 2 || window.is_minimized().unwrap_or(false) {
        return;
    }
    // A client-drawn borderless surface is not guaranteed to be clipped by DWM.
    // Set a real window region when restored; let maximized windows fill the screen.
    if window.is_maximized() {
        unsafe {
            SetWindowRgn(hwnd, 0, 1);
        }
        return;
    }
    let diameter = (24. * window.scale_factor()).round().clamp(14., 56.) as i32;
    let clip = unsafe {
        CreateRoundRectRgn(
            0,
            0,
            sz.width as i32 + 1,
            sz.height as i32 + 1,
            diameter,
            diameter,
        )
    };
    if clip != 0 && unsafe { SetWindowRgn(hwnd, clip, 1) } == 0 {
        // Windows owns the region only after SetWindowRgn succeeds.
        unsafe {
            DeleteObject(clip);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn startup_is_larger_and_scales_to_available_monitor_area() {
        assert_eq!(fitted_startup([1920., 1080.]), LogicalSize::new(880, 478));
        let compact = fitted_startup([630., 410.]);
        assert!(compact.width <= 630 && compact.height <= 410);
        assert!(compact.width > WIDTH);
        assert_eq!(launcher_zoom(580., 315.), 1.);
        assert!(launcher_zoom(880., 478.) > 1.5);
    }
}
