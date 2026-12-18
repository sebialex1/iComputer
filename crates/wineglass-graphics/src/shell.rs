//! Desktop app shell: native window (winit) + Vulkan surface (wgpu Vulkan
//! backend) + egui UI. Presents a phone-sized iOS app surface
//! (390x844 logical points, resizable with aspect handling), maps mouse to
//! logged touch events, routes keyboard input to the app, and supports a
//! debug overlay (FPS, guest state, missing imports, last stub call).
//!
//! Linux first; the same code builds for Windows (winit/wgpu/egui are
//! cross-platform, Vulkan backend is requested explicitly).

use crate::scene::{CalcCore, CalcKey, CALC_BUTTONS};
use crate::{PHONE_HEIGHT, PHONE_WIDTH};
use std::fmt;
use std::time::Instant;

#[derive(Debug, Clone)]
pub enum ShellMode {
    /// A real guest binary was executed; show its captured output / error.
    Guest {
        output: String,
        exit_code: Option<i64>,
        error: Option<String>,
        missing_imports: Vec<String>,
        last_stub: Option<String>,
    },
    /// Native calculator *preview* proving the rendering/input path toward
    /// Compatibility Target 001. This is NOT guest Swift code running —
    /// see docs/ARCHITECTURE.md. The guest StandardCalculator app drives
    /// this same button layout once the ObjC/UIKit runtime lands (phase 3-4).
    CalculatorPreview,
}

#[derive(Debug, Clone)]
pub struct ShellConfig {
    pub title: String,
    pub subtitle: String,
    pub mode: ShellMode,
}

#[derive(Debug, Default, Clone)]
pub struct DebugInfo {
    pub fps: f32,
    pub guest_state: String,
    pub missing_imports: Vec<String>,
    pub last_stub: Option<String>,
    pub last_touch: Option<String>,
    pub last_key: Option<String>,
}

#[derive(Debug)]
pub enum ShellError {
    VulkanUnavailable(String),
    Window(String),
    Surface(String),
}
impl fmt::Display for ShellError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::VulkanUnavailable(m) => write!(f, "Vulkan unavailable: {m}"),
            Self::Window(m) => write!(f, "window error: {m}"),
            Self::Surface(m) => write!(f, "surface error: {m}"),
        }
    }
}
impl std::error::Error for ShellError {}

/// Probe for a Vulkan adapter/device (used by `wineglass doctor`).
/// Returns a one-line description or None if no Vulkan device is available.
pub fn probe_vulkan() -> Option<String> {
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
        backends: wgpu::Backends::VULKAN,
        ..Default::default()
    });
    let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: wgpu::PowerPreference::HighPerformance,
        compatible_surface: None,
        force_fallback_adapter: false,
    }))?;
    let info = adapter.get_info();
    Some(format!(
        "{} (backend={:?}, device_type={:?}, driver={})",
        info.name, info.backend, info.device_type, info.driver
    ))
}

struct ShellApp {
    config: ShellConfig,
    egui_ctx: egui::Context,
    started: Instant,
    taps: u64,
    calc: CalcCore,
    show_debug: bool,
    fps_ema: f32,
    last_frame: Instant,
    debug: DebugInfo,
    phone_rect: Option<egui::Rect>,
    phone_scale: f32,
}

impl ShellApp {
    fn new(config: ShellConfig) -> Self {
        let guest_state = match &config.mode {
            ShellMode::Guest {
                exit_code: Some(c),
                error: None,
                ..
            } => format!("exited ({c})"),
            ShellMode::Guest { error: Some(_), .. } => "load/execute failed".to_string(),
            ShellMode::Guest { .. } => "loaded".to_string(),
            ShellMode::CalculatorPreview => "calculator preview (native shell)".to_string(),
        };
        let (missing, last_stub) = match &config.mode {
            ShellMode::Guest {
                missing_imports,
                last_stub,
                ..
            } => (missing_imports.clone(), last_stub.clone()),
            _ => (Vec::new(), None),
        };
        Self {
            config,
            egui_ctx: egui::Context::default(),
            started: Instant::now(),
            taps: 0,
            calc: CalcCore::new(),
            show_debug: true,
            fps_ema: 0.0,
            last_frame: Instant::now(),
            debug: DebugInfo {
                guest_state,
                missing_imports: missing,
                last_stub,
                ..Default::default()
            },
            phone_rect: None,
            phone_scale: 1.0,
        }
    }

    fn handle_pointer_and_keys(&mut self) {
        let events: Vec<egui::Event> = self.egui_ctx.input(|i| i.events.clone());
        for ev in &events {
            match ev {
                egui::Event::PointerButton {
                    pos,
                    pressed,
                    button,
                    ..
                } => {
                    if *pressed && *button == egui::PointerButton::Primary {
                        if let Some(rect) = self.phone_rect {
                            if rect.contains(*pos) {
                                let lx = (*pos - rect.min).x / self.phone_scale.max(0.01);
                                let ly = (*pos - rect.min).y / self.phone_scale.max(0.01);
                                let msg = format!("touch ({lx:.0}, {ly:.0}) in 390x844 surface");
                                eprintln!("[wineglass:touch] {msg}");
                                self.debug.last_touch = Some(msg);
                            }
                        }
                    }
                }
                egui::Event::MouseMoved(pos) => {
                    let _ = pos;
                }
                egui::Event::Key { key, pressed, .. } => {
                    if *pressed {
                        self.debug.last_key = Some(format!("{key:?}"));
                        eprintln!("[wineglass:input] key {key:?} routed to app shell");
                        if *key == egui::Key::F2 {
                            self.show_debug = !self.show_debug;
                        }
                        if matches!(self.config.mode, ShellMode::CalculatorPreview) {
                            use CalcKey as K;
                            let ck = match key {
                                egui::Key::Num0 => Some(K::Digit(0)),
                                egui::Key::Num1 => Some(K::Digit(1)),
                                egui::Key::Num2 => Some(K::Digit(2)),
                                egui::Key::Num3 => Some(K::Digit(3)),
                                egui::Key::Num4 => Some(K::Digit(4)),
                                egui::Key::Num5 => Some(K::Digit(5)),
                                egui::Key::Num6 => Some(K::Digit(6)),
                                egui::Key::Num7 => Some(K::Digit(7)),
                                egui::Key::Num8 => Some(K::Digit(8)),
                                egui::Key::Num9 => Some(K::Digit(9)),
                                egui::Key::Period => Some(K::Decimal),
                                egui::Key::Plus => Some(K::Add),
                                egui::Key::Minus => Some(K::Subtract),
                                egui::Key::X => Some(K::Multiply),
                                egui::Key::Slash => Some(K::Divide),
                                egui::Key::Enter | egui::Key::Equals => Some(K::Equals),
                                egui::Key::Escape | egui::Key::Backspace => Some(K::Clear),
                                _ => None,
                            };
                            if let Some(k) = ck {
                                self.calc.press(k);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn ui(&mut self, ctx: &egui::Context) {
        self.handle_pointer_and_keys();

        egui::TopBottomPanel::top("desktop_chrome").show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new(format!("iComputer  ·  {}", self.config.title)).strong(),
                );
                ui.separator();
                ui.label(&self.config.subtitle);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.checkbox(&mut self.show_debug, "Debug overlay (F2)");
                    ui.label(format!("{:.0} fps", self.fps_ema));
                });
            });
        });

        egui::CentralPanel::default()
            .frame(egui::Frame::none().fill(egui::Color32::from_rgb(24, 24, 28)))
            .show(ctx, |ui| {
                let avail = ui.available_rect_before_wrap();
                let scale = ((avail.height() - 24.0) / PHONE_HEIGHT)
                    .min((avail.width() - 24.0) / PHONE_WIDTH)
                    .clamp(0.2, 1.4);
                self.phone_scale = scale;
                let pw = PHONE_WIDTH * scale;
                let ph = PHONE_HEIGHT * scale;
                let min = egui::pos2(
                    avail.min.x + (avail.width() - pw) / 2.0,
                    avail.min.y + (avail.height() - ph) / 2.0,
                );
                let rect = egui::Rect::from_min_size(min, egui::vec2(pw, ph));
                self.phone_rect = Some(rect);

                let booting = self.started.elapsed().as_millis() < 900;
                egui::Area::new(egui::Id::new("phone"))
                    .fixed_pos(min)
                    .show(ctx, |ui| {
                        egui::Frame::none()
                            .fill(egui::Color32::BLACK)
                            .rounding(egui::Rounding::same(36.0 * scale))
                            .inner_margin(egui::Margin::same(18.0 * scale))
                            .stroke(egui::Stroke::new(2.0_f32, egui::Color32::from_gray(70)))
                            .show(ui, |ui| {
                                ui.set_width(pw - 36.0 * scale);
                                ui.set_height(ph - 36.0 * scale);
                                if booting {
                                    self.boot_screen(ui, scale);
                                } else {
                                    match &self.config.mode.clone() {
                                        ShellMode::Guest { .. } => self.guest_screen(ui, scale),
                                        ShellMode::CalculatorPreview => {
                                            self.calculator_screen(ui, scale)
                                        }
                                    }
                                }
                            });
                    });

                if self.show_debug && !booting {
                    self.debug_overlay(ctx, rect, scale);
                }
            });
    }

    fn boot_screen(&self, ui: &mut egui::Ui, scale: f32) {
        ui.vertical_centered(|ui| {
            ui.add_space(300.0 * scale);
            ui.label(
                egui::RichText::new("iComputer")
                    .size(42.0 * scale)
                    .strong()
                    .color(egui::Color32::WHITE),
            );
            ui.add_space(10.0 * scale);
            ui.label(
                egui::RichText::new("Wineglass translation layer")
                    .size(17.0 * scale)
                    .color(egui::Color32::from_gray(170)),
            );
            ui.add_space(28.0 * scale);
            ui.spinner();
            ui.add_space(10.0 * scale);
            ui.label(
                egui::RichText::new(format!("loading {} …", self.config.title))
                    .size(15.0 * scale)
                    .color(egui::Color32::from_gray(140)),
            );
        });
    }

    fn guest_screen(&mut self, ui: &mut egui::Ui, scale: f32) {
        let (output, error_line) = match &self.config.mode {
            ShellMode::Guest { output, error, .. } => (output.clone(), error.clone()),
            _ => (String::new(), None),
        };
        ui.vertical_centered(|ui| {
            ui.add_space(46.0 * scale);
            ui.label(egui::RichText::new("9:41").size(15.0 * scale).strong().color(egui::Color32::WHITE));
            ui.add_space(120.0 * scale);
            if let Some(err) = &error_line {
                ui.label(egui::RichText::new("⚠ load/execute failed").size(22.0 * scale).color(egui::Color32::from_rgb(255, 110, 90)));
                ui.add_space(14.0 * scale);
                ui.label(egui::RichText::new(err).size(16.0 * scale).color(egui::Color32::LIGHT_GRAY));
            } else {
                let text = output.trim().to_string();
                ui.label(
                    egui::RichText::new(if text.is_empty() { "(no guest output)".to_string() } else { text })
                        .size(36.0 * scale)
                        .strong()
                        .color(egui::Color32::WHITE),
                );
            }
            ui.add_space(26.0 * scale);
            ui.label(
                egui::RichText::new(format!("taps: {}", self.taps))
                    .size(17.0 * scale)
                    .color(egui::Color32::from_gray(180)),
            );
            ui.add_space(16.0 * scale);
            let btn = egui::Button::new(egui::RichText::new("Tap me").size(18.0 * scale))
                .min_size(egui::vec2(150.0 * scale, 48.0 * scale));
            if ui.add(btn).clicked() {
                self.taps += 1;
                eprintln!("[wineglass:touch] tap button count={}", self.taps);
            }
            ui.add_space(18.0 * scale);
            ui.label(
                egui::RichText::new("Mouse clicks inside this surface are sent as touch events.\nTerminal output is debug logging only.")
                    .size(14.0 * scale)
                    .color(egui::Color32::from_gray(120)),
            );
        });
    }

    fn calculator_screen(&mut self, ui: &mut egui::Ui, scale: f32) {
        ui.vertical(|ui| {
            ui.add_space(10.0 * scale);
            ui.label(egui::RichText::new("Calculator preview").size(14.0 * scale).color(egui::Color32::from_gray(150)));
            ui.add_space(60.0 * scale);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(
                    egui::RichText::new(self.calc.display())
                        .size(76.0 * scale)
                        .strong()
                        .color(egui::Color32::WHITE),
                );
            });
            ui.add_space(40.0 * scale);
            let bw = 74.0 * scale;
            let bh = 74.0 * scale;
            let gap = 12.0 * scale;
            for (r, row) in CALC_BUTTONS.iter().enumerate() {
                ui.horizontal(|ui| {
                    ui.add_space(6.0 * scale);
                    if r == 4 {
                        // 0 spans two columns, then "." and "=".
                        let zero = egui::Button::new(egui::RichText::new("0").size(28.0 * scale))
                            .min_size(egui::vec2(bw * 2.0 + gap, bh))
                            .fill(egui::Color32::from_rgb(51, 51, 51))
                            .rounding(egui::Rounding::same(bh / 2.0));
                        if ui.add(zero).clicked() {
                            self.calc.press(CalcKey::Digit(0));
                        }
                        ui.add_space(gap);
                        let dot = egui::Button::new(egui::RichText::new(".").size(28.0 * scale))
                            .min_size(egui::vec2(bw, bh))
                            .fill(egui::Color32::from_rgb(51, 51, 51))
                            .rounding(egui::Rounding::same(bh / 2.0));
                        if ui.add(dot).clicked() {
                            self.calc.press(CalcKey::Decimal);
                        }
                        ui.add_space(gap);
                        let eq = egui::Button::new(egui::RichText::new("=").size(28.0 * scale).color(egui::Color32::WHITE))
                            .min_size(egui::vec2(bw, bh))
                            .fill(egui::Color32::from_rgb(255, 159, 10))
                            .rounding(egui::Rounding::same(bh / 2.0));
                        if ui.add(eq).clicked() {
                            self.calc.press(CalcKey::Equals);
                        }
                    } else {
                        for (c, (title, key)) in row.iter().enumerate() {
                            let (fill, tc) = if c == 3 && r > 0 {
                                (egui::Color32::from_rgb(255, 159, 10), egui::Color32::WHITE)
                            } else if r == 0 {
                                (egui::Color32::from_rgb(165, 165, 165), egui::Color32::BLACK)
                            } else {
                                (egui::Color32::from_rgb(51, 51, 51), egui::Color32::WHITE)
                            };
                            let b = egui::Button::new(egui::RichText::new(*title).size(28.0 * scale).color(tc))
                                .min_size(egui::vec2(bw, bh))
                                .fill(fill)
                                .rounding(egui::Rounding::same(bh / 2.0));
                            if ui.add(b).clicked() {
                                self.calc.press(*key);
                            }
                            if c < 3 {
                                ui.add_space(gap);
                            }
                        }
                    }
                });
                ui.add_space(gap);
            }
            ui.add_space(10.0 * scale);
            ui.label(
                egui::RichText::new("Native shell preview of the StandardCalculator target —\nguest app execution arrives with the ObjC/UIKit runtime.")
                    .size(13.0 * scale)
                    .color(egui::Color32::from_gray(130)),
            );
        });
    }

    fn debug_overlay(&self, ctx: &egui::Context, phone: egui::Rect, scale: f32) {
        egui::Area::new(egui::Id::new("debug_overlay"))
            .fixed_pos(phone.min + egui::vec2(10.0 * scale, 10.0 * scale))
            .show(ctx, |ui| {
                egui::Frame::none()
                    .fill(egui::Color32::from_rgba_unmultiplied(10, 10, 14, 200))
                    .rounding(egui::Rounding::same(10.0))
                    .inner_margin(egui::Margin::same(10.0))
                    .show(ui, |ui| {
                        ui.set_width(240.0 * scale);
                        ui.label(
                            egui::RichText::new("DEBUG")
                                .strong()
                                .color(egui::Color32::YELLOW)
                                .size(14.0 * scale),
                        );
                        ui.label(format!("fps: {:.0}", self.fps_ema));
                        ui.label(format!("guest: {}", self.debug.guest_state));
                        if self.debug.missing_imports.is_empty() {
                            ui.label("missing imports: none");
                        } else {
                            ui.label(format!(
                                "missing imports ({}):",
                                self.debug.missing_imports.len()
                            ));
                            for m in self.debug.missing_imports.iter().take(6) {
                                ui.label(format!("  {m}"));
                            }
                        }
                        if let Some(s) = &self.debug.last_stub {
                            ui.label(format!("last stub: {s}"));
                        }
                        if let Some(t) = &self.debug.last_touch {
                            ui.label(format!("last touch: {t}"));
                        }
                        if let Some(k) = &self.debug.last_key {
                            ui.label(format!("last key: {k}"));
                        }
                        ui.label(format!("taps: {}", self.taps));
                    });
            });
    }
}

struct InnerGpu {
    surface: wgpu::Surface<'static>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    config: wgpu::SurfaceConfiguration,
    renderer: egui_wgpu::Renderer,
}

pub fn run_shell(config: ShellConfig) -> Result<(), ShellError> {
    use winit::event::{Event, WindowEvent};
    use winit::event_loop::{ControlFlow, EventLoop};
    use winit::window::WindowBuilder;

    let event_loop = EventLoop::new().map_err(|e| ShellError::Window(e.to_string()))?;
    event_loop.set_control_flow(ControlFlow::Poll);
    let window = WindowBuilder::new()
        .with_title(format!("iComputer — {}", config.title))
        .with_inner_size(winit::dpi::LogicalSize::new(640.0, 980.0))
        .build(&event_loop)
        .map_err(|e| ShellError::Window(e.to_string()))?;
    // Leak the window so the wgpu surface can be 'static for the event loop.
    let window: &'static winit::window::Window = Box::leak(Box::new(window));

    let mut app = ShellApp::new(config);
    let mut gpu: Option<InnerGpu> = None;
    let mut egui_state: Option<egui_winit::State> = None;

    event_loop
        .run(move |event, elwt| {
            match event {
                Event::Resumed => {
                    if gpu.is_none() {
                        let size = window.inner_size();
                        if size.width == 0 || size.height == 0 {
                            return;
                        }
                        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
                            backends: wgpu::Backends::VULKAN,
                            ..Default::default()
                        });
                        let surface = match instance.create_surface(window) {
                            Ok(s) => s,
                            Err(e) => {
                                eprintln!("[wineglass] failed to create Vulkan surface: {e:?}");
                                elwt.exit();
                                return;
                            }
                        };
                        let adapter = match pollster::block_on(instance.request_adapter(
                            &wgpu::RequestAdapterOptions {
                                power_preference: wgpu::PowerPreference::HighPerformance,
                                compatible_surface: Some(&surface),
                                force_fallback_adapter: false,
                            },
                        )) {
                            Some(a) => a,
                            None => {
                                eprintln!("[wineglass] no Vulkan adapter (install a Vulkan 1.3 driver / loader)");
                                elwt.exit();
                                return;
                            }
                        };
                        eprintln!("[wineglass] Vulkan adapter: {:?}", adapter.get_info());
                        let (device, queue) = match pollster::block_on(adapter.request_device(
                            &wgpu::DeviceDescriptor {
                                required_features: wgpu::Features::empty(),
                                required_limits: wgpu::Limits::default(),
                                label: Some("icomputer-shell"),
                            },
                            None,
                        )) {
                            Ok(pair) => pair,
                            Err(e) => {
                                eprintln!("[wineglass] request_device failed: {e:?}");
                                elwt.exit();
                                return;
                            }
                        };
                        let caps = surface.get_capabilities(&adapter);
                        let format = caps
                            .formats
                            .iter()
                            .copied()
                            .find(|f| f.is_srgb())
                            .unwrap_or(caps.formats[0]);
                        let present = if caps.present_modes.contains(&wgpu::PresentMode::Mailbox) {
                            wgpu::PresentMode::Mailbox
                        } else {
                            wgpu::PresentMode::Fifo
                        };
                        let config = wgpu::SurfaceConfiguration {
                            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                            format,
                            width: size.width,
                            height: size.height,
                            present_mode: present,
                            alpha_mode: caps.alpha_modes[0],
                            view_formats: vec![],
                            desired_maximum_frame_latency: 2,
                        };
                        surface.configure(&device, &config);
                        let renderer = egui_wgpu::Renderer::new(&device, format, None, 1);
                        gpu = Some(InnerGpu { surface, device, queue, config, renderer });
                        egui_state = Some(egui_winit::State::new(
                            app.egui_ctx.clone(),
                            egui::ViewportId::ROOT,
                            window,
                            None,
                            None,
                        ));
                    }
                    window.request_redraw();
                }
                Event::WindowEvent { event, .. } => {
                    let _consumed = if let Some(st) = egui_state.as_mut() {
                        let out = st.on_window_event(window, &event);
                        out.consumed
                    } else {
                        false
                    };
                    match event {
                        WindowEvent::CloseRequested => elwt.exit(),
                        WindowEvent::Resized(new_size) => {
                            if new_size.width > 0 && new_size.height > 0 {
                                if let Some(g) = gpu.as_mut() {
                                    g.config.width = new_size.width;
                                    g.config.height = new_size.height;
                                    g.surface.configure(&g.device, &g.config);
                                }
                            }
                            window.request_redraw();
                        }
                        WindowEvent::RedrawRequested => {
                            {
                                let now = Instant::now();
                                let dt = now.duration_since(app.last_frame).as_secs_f32();
                                if dt > 0.0 {
                                    let inst_fps = 1.0 / dt;
                                    app.fps_ema = if app.fps_ema == 0.0 { inst_fps } else { app.fps_ema * 0.9 + inst_fps * 0.1 };
                                }
                                app.last_frame = now;
                                app.debug.fps = app.fps_ema;

                                let (w, h) = {
                                    let s = window.inner_size();
                                    (s.width.max(1), s.height.max(1))
                                };
                                let ppp = window.scale_factor() as f32;
                                let raw_input = egui_state
                                    .as_mut()
                                    .map(|st| st.take_egui_input(window))
                                    .unwrap_or_default();
                                app.egui_ctx.begin_frame(raw_input);
                                app.ui(&app.egui_ctx.clone());
                                let full_output = app.egui_ctx.end_frame();
                                let clipped = app.egui_ctx.tessellate(full_output.shapes, full_output.pixels_per_point);
                                if let Some(g) = gpu.as_mut() {
                                    for (id, image_delta) in &full_output.textures_delta.set {
                                        g.renderer.update_texture(&g.device, &g.queue, *id, image_delta);
                                    }
                                    for id in &full_output.textures_delta.free {
                                        g.renderer.free_texture(id);
                                    }
                                    let screen_descriptor = egui_wgpu::ScreenDescriptor {
                                        size_in_pixels: [w, h],
                                        pixels_per_point: ppp,
                                    };
                                    let mut encoder = g.device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                                        label: Some("icomputer-shell"),
                                    });
                                    g.renderer.update_buffers(&g.device, &g.queue, &mut encoder, &clipped, &screen_descriptor);
                                    let frame = match g.surface.get_current_texture() {
                                        Ok(f) => f,
                                        Err(wgpu::SurfaceError::Lost) | Err(wgpu::SurfaceError::Outdated) => {
                                            g.surface.configure(&g.device, &g.config);
                                            return;
                                        }
                                        Err(e) => {
                                            eprintln!("[wineglass] surface error: {e:?}");
                                            return;
                                        }
                                    };
                                    let view = frame.texture.create_view(&wgpu::TextureViewDescriptor::default());
                                    {
                                        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                                            label: Some("egui"),
                                            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                                                view: &view,
                                                resolve_target: None,
                                                ops: wgpu::Operations {
                                                    load: wgpu::LoadOp::Clear(wgpu::Color {
                                                        r: 0.09,
                                                        g: 0.09,
                                                        b: 0.11,
                                                        a: 1.0,
                                                    }),
                                                    store: wgpu::StoreOp::Store,
                                                },
                                            })],
                                            depth_stencil_attachment: None,
                                            timestamp_writes: None,
                                            occlusion_query_set: None,
                                        });
                                        g.renderer.render(&mut pass, &clipped, &screen_descriptor);
                                    }
                                    g.queue.submit(std::iter::once(encoder.finish()));
                                    frame.present();
                                }
                                window.request_redraw();
                            }
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        })
        .map_err(|e| ShellError::Window(e.to_string()))?;
    Ok(())
}
