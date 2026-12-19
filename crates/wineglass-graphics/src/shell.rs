//! Desktop app shell: native window (winit) + Vulkan surface (wgpu Vulkan
//! backend) + egui UI. Presents ONLY the phone-sized iOS app surface
//! (390x844 logical points, resizable with aspect preserved), maps mouse to
//! logged touch events, routes keyboard input to the app, and supports a
//! toggleable debug overlay (`F2`: FPS, guest state, missing imports, last
//! stub call).
//!
//! Linux first; the same code builds for Windows (winit/wgpu/egui are
//! cross-platform, Vulkan backend is requested explicitly).

use crate::scene::{CalcCore, CalcKey, ColorRgba, Rect, SceneNode, TextAlign};
use crate::{PHONE_HEIGHT, PHONE_WIDTH};
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::Instant;

const BOOT_DURATION_MS: u128 = 600;

/// Callback invoked when the user taps a button inside a guest-driven UIKit scene.
/// Returns the updated `SceneNode` tree produced by the guest after executing its callback.
pub type SceneActionCb = Arc<Mutex<dyn FnMut(&str) -> Option<SceneNode> + Send>>;

/// Optional callback invoked for text/key input inside a guest-driven UIKit scene.
pub type SceneTextCb = Arc<Mutex<dyn FnMut(char) -> Option<SceneNode> + Send>>;

#[derive(Clone)]
pub enum ShellMode {
    /// A real guest binary ran and produced console output (no UIKit window).
    Guest {
        output: String,
        exit_code: Option<i64>,
        error: Option<String>,
        missing_imports: Vec<String>,
        last_stub: Option<String>,
    },
    /// A real guest binary built a live UIKit view hierarchy via `objc_msgSend`
    /// and `UIApplicationMain`. Every tap invokes the guest ARM64 callback IMP!
    GuestScene {
        hide_status: bool,
        scene: SceneNode,
        on_action: SceneActionCb,
        on_text: Option<SceneTextCb>,
        missing_imports: Vec<String>,
        last_stub: Option<String>,
    },
    /// Native calculator *preview* proving the rendering/input path toward
    /// Compatibility Target 001. This is NOT guest Swift code running —
    /// use `wineglass run fixtures/calc_guest.macho` for the real guest app!
    CalculatorPreview,
}

impl ShellMode {
    fn dimensions(&self) -> (f32, f32) {
        if let Self::GuestScene { scene, .. } = self {
            if scene.frame().width > scene.frame().height {
                return (PHONE_HEIGHT, PHONE_WIDTH);
            }
        }
        (PHONE_WIDTH, PHONE_HEIGHT)
    }
}

impl fmt::Debug for ShellMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Guest {
                exit_code, error, ..
            } => f
                .debug_struct("Guest")
                .field("exit_code", exit_code)
                .field("error", error)
                .finish(),
            Self::GuestScene { .. } => f.debug_struct("GuestScene").finish(),
            Self::CalculatorPreview => write!(f, "CalculatorPreview"),
        }
    }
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
    textures: std::cell::RefCell<
        std::collections::HashMap<
            usize,
            (std::sync::Weak<crate::scene::Texture>, egui::TextureHandle),
        >,
    >,
    config: ShellConfig,
    egui_ctx: egui::Context,
    started: Instant,
    skip_boot: bool,
    taps: u64,
    calc: CalcCore,
    show_debug: bool,
    fps_ema: f32,
    last_frame: Instant,
    last_time_poll: Option<Instant>,
    last_battery_poll: Option<Instant>,
    last_link_poll: Option<Instant>,
    cached_time_str: String,
    cached_battery: wineglass_host::BatteryInfo,
    cached_link: Option<wineglass_host::LinkInfo>,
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
            ShellMode::GuestScene { .. } => "running (live UIKit guest)".to_string(),
            ShellMode::CalculatorPreview => "calculator preview (native shell)".to_string(),
        };
        let (missing, last_stub) = match &config.mode {
            ShellMode::Guest {
                missing_imports,
                last_stub,
                ..
            }
            | ShellMode::GuestScene {
                missing_imports,
                last_stub,
                ..
            } => (missing_imports.clone(), last_stub.clone()),
            _ => (Vec::new(), None),
        };
        Self {
            config,
            textures: Default::default(),
            egui_ctx: egui::Context::default(),
            started: Instant::now(),
            skip_boot: false,
            taps: 0,
            calc: CalcCore::new(),
            show_debug: false,
            fps_ema: 0.0,
            last_frame: Instant::now(),
            last_time_poll: Some(Instant::now()),
            last_battery_poll: Some(Instant::now()),
            last_link_poll: Some(Instant::now()),
            cached_time_str: wineglass_host::local_time().format_status_bar(),
            cached_battery: wineglass_host::read_battery(),
            cached_link: wineglass_host::primary_link(),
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

    fn is_booting(&self) -> bool {
        !self.skip_boot && self.started.elapsed().as_millis() < BOOT_DURATION_MS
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
                                let msg = format!("touch ({lx:.0}, {ly:.0}) in guest surface");
                                eprintln!("[wineglass:touch] {msg}");
                                self.debug.last_touch = Some(msg);
                            }
                        }
                    }
                }
                egui::Event::Text(text) => match &mut self.config.mode {
                    ShellMode::CalculatorPreview => {
                        for ch in text.chars() {
                            if let Some(k) = char_to_calc_key(ch) {
                                self.calc.press(k);
                                self.debug.last_key = Some(format!("'{ch}'"));
                            }
                        }
                    }
                    ShellMode::GuestScene { scene, on_text, .. } => {
                        if let Some(cb) = on_text.clone() {
                            for ch in text.chars() {
                                if let Some(next_scene) = cb.lock().unwrap()(ch) {
                                    *scene = next_scene;
                                }
                                self.debug.last_key = Some(format!("'{ch}'"));
                            }
                        }
                    }
                    _ => {}
                },
                egui::Event::Key {
                    key,
                    pressed,
                    modifiers,
                    ..
                } => {
                    if *pressed {
                        self.debug.last_key = Some(format!("{key:?}"));
                        eprintln!("[wineglass:input] key {key:?} routed to app shell");
                        if *key == egui::Key::F3 {
                            if let ShellMode::GuestScene {
                                scene, on_action, ..
                            } = &mut self.config.mode
                            {
                                if let Some(next) = on_action.lock().unwrap()("shell:rotate") {
                                    *scene = next;
                                }
                            }
                        }
                        if *key == egui::Key::F2 {
                            self.show_debug = !self.show_debug;
                        }
                        match &mut self.config.mode {
                            ShellMode::CalculatorPreview => {
                                let ck = match key {
                                    egui::Key::Enter => Some(CalcKey::Equals),
                                    egui::Key::Equals if !modifiers.shift => Some(CalcKey::Equals),
                                    egui::Key::Escape | egui::Key::Backspace => {
                                        Some(CalcKey::Clear)
                                    }
                                    _ => None,
                                };
                                if let Some(k) = ck {
                                    self.calc.press(k);
                                }
                            }
                            ShellMode::GuestScene { scene, on_text, .. } => {
                                if let Some(cb) = on_text.clone() {
                                    let ch = match key {
                                        egui::Key::Enter => Some('='),
                                        // Printable equals arrives through Event::Text.
                                        egui::Key::Escape | egui::Key::Backspace => Some('c'),
                                        _ => None,
                                    };
                                    if let Some(c) = ch {
                                        if let Some(next_scene) = cb.lock().unwrap()(c) {
                                            *scene = next_scene;
                                        }
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn ui(&mut self, ctx: &egui::Context) {
        self.handle_pointer_and_keys();
        self.refresh_host_status();

        // Full-window pure black canvas — no desktop toolbar, no outer bezel.
        egui::CentralPanel::default()
            .frame(egui::Frame::none().fill(egui::Color32::BLACK))
            .show(ctx, |ui| {
                let avail = ui.max_rect();
                let (width, height) = self.config.mode.dimensions();
                let scale = (avail.width() / width)
                    .min(avail.height() / height)
                    .max(0.1);
                self.phone_scale = scale;
                let pw = width * scale;
                let ph = height * scale;
                let min = egui::pos2(
                    avail.min.x + (avail.width() - pw) * 0.5,
                    avail.min.y + (avail.height() - ph) * 0.5,
                );
                let rect = egui::Rect::from_min_size(min, egui::vec2(pw, ph));
                self.phone_rect = Some(rect);

                // Clip all phone content strictly to the 390x844 logical viewport.
                let mut child = ui.child_ui(rect, egui::Layout::top_down(egui::Align::Min), None);
                child.set_clip_rect(rect);
                child.painter().rect_filled(rect, 0.0, egui::Color32::BLACK);

                let booting = self.is_booting();
                if booting {
                    self.boot_screen(&mut child, rect, scale);
                } else {
                    match self.config.mode.clone() {
                        ShellMode::Guest { .. } => self.guest_screen(&mut child, rect, scale),
                        ShellMode::GuestScene {
                            scene, on_action, ..
                        } => {
                            let updated =
                                self.scene_screen(&mut child, rect, scale, &scene, &on_action);
                            if let Some(new_scene) = updated {
                                if let ShellMode::GuestScene { scene: dst, .. } =
                                    &mut self.config.mode
                                {
                                    *dst = new_scene;
                                }
                            }
                        }
                        ShellMode::CalculatorPreview => {
                            self.calculator_screen(&mut child, rect, scale)
                        }
                    }
                }

                // Subtle iOS-style home indicator bar at the bottom of the screen.
                self.draw_home_indicator(child.painter(), rect, scale);

                if self.show_debug && !booting {
                    self.debug_overlay(ctx, rect, scale);
                }
            });
    }

    fn draw_home_indicator(&self, painter: &egui::Painter, rect: egui::Rect, scale: f32) {
        let w = 134.0 * scale;
        let h = 5.0 * scale;
        let cx = rect.center().x;
        let y = rect.max.y - 8.0 * scale - h;
        let bar = egui::Rect::from_min_size(egui::pos2(cx - w * 0.5, y), egui::vec2(w, h));
        painter.rect_filled(
            bar,
            egui::Rounding::same(h * 0.5),
            egui::Color32::from_rgba_unmultiplied(255, 255, 255, 160),
        );
    }

    fn refresh_host_status(&mut self) {
        let now = Instant::now();
        let need_time = self
            .last_time_poll
            .map(|t| now.duration_since(t).as_secs() >= 10)
            .unwrap_or(true);
        if need_time {
            self.cached_time_str = wineglass_host::local_time().format_status_bar();
            self.last_time_poll = Some(now);
        }
        let need_bat = self
            .last_battery_poll
            .map(|t| now.duration_since(t).as_secs() >= 30)
            .unwrap_or(true);
        if need_bat {
            self.cached_battery = wineglass_host::read_battery();
            self.last_battery_poll = Some(now);
        }
        let need_link = self
            .last_link_poll
            .map(|t| now.duration_since(t).as_secs() >= 10)
            .unwrap_or(true);
        if need_link {
            self.cached_link = wineglass_host::primary_link();
            self.last_link_poll = Some(now);
        }
    }

    /// Wi-Fi fan glyph (clean-room vector drawing, iOS proportions):
    /// dot plus three arcs spanning ~96 degrees above it.
    fn draw_wifi_fan(
        painter: &egui::Painter,
        cx: f32,
        cy: f32,
        scale: f32,
        col: egui::Color32,
        slash: bool,
    ) {
        let dot = egui::pos2(cx, cy + 5.0 * scale);
        let stroke = egui::Stroke::new(2.2 * scale, col);
        for radius in [4.8_f32, 8.6, 12.4] {
            let mut pts = Vec::new();
            for i in 0..=16 {
                let deg = -138.0 + (i as f32) * (96.0 / 16.0);
                let a = deg.to_radians();
                pts.push(egui::pos2(
                    dot.x + (radius * scale) * a.cos(),
                    dot.y + (radius * scale) * a.sin(),
                ));
            }
            painter.add(egui::epaint::PathShape::line(pts, stroke));
        }
        painter.circle_filled(dot, 2.0 * scale, col);
        if slash {
            let slash_col = egui::Color32::from_rgba_unmultiplied(255, 255, 255, 170);
            painter.line_segment(
                [
                    egui::pos2(cx - 8.0 * scale, cy + 7.0 * scale),
                    egui::pos2(cx + 8.0 * scale, cy - 7.0 * scale),
                ],
                egui::Stroke::new(1.6 * scale, slash_col),
            );
        }
    }

    /// Draw the connectivity glyph reflecting the real primary host link,
    /// iOS-style: a Wi-Fi fan only when Wi-Fi is the associated link.
    /// Ethernet-primary, offline, loopback, or no link draw *nothing* —
    /// a real iPhone status bar shows no ethernet plug and no slashed
    /// Wi-Fi; it simply omits the icon (cellular would appear here only
    /// with a real modem, which hosts do not expose, so none is faked).
    fn draw_link_icon(&self, painter: &egui::Painter, cx: f32, cy: f32, scale: f32) {
        let link = self.cached_link.as_ref();
        let white = |a: u8| egui::Color32::from_rgba_unmultiplied(255, 255, 255, a);
        match link.map(|l| (l.kind, l.is_connected, l.is_up)) {
            Some((wineglass_host::LinkKind::Wifi, true, _)) => {
                Self::draw_wifi_fan(painter, cx, cy, scale, white(240), false);
            }
            Some((wineglass_host::LinkKind::Wifi, false, true)) => {
                Self::draw_wifi_fan(painter, cx, cy, scale, white(160), false);
            }
            _ => {}
        }
    }

    /// Small lightning bolt polygon centered at (cx, cy).
    fn draw_bolt(painter: &egui::Painter, cx: f32, cy: f32, scale: f32, col: egui::Color32) {
        let w = 6.0 * scale;
        let h = 9.5 * scale;
        let rel = [
            (0.55, 0.0),
            (0.18, 0.52),
            (0.44, 0.52),
            (0.34, 1.0),
            (0.86, 0.40),
            (0.56, 0.40),
        ];
        let pts: Vec<egui::Pos2> = rel
            .iter()
            .map(|(x, y)| egui::pos2(cx - w * 0.5 + x * w, cy - h * 0.5 + y * h))
            .collect();
        painter.add(egui::epaint::PathShape {
            points: pts,
            closed: true,
            fill: col,
            stroke: Default::default(),
        });
    }

    fn draw_status_bar(&self, painter: &egui::Painter, rect: egui::Rect, scale: f32) {
        let cy = rect.min.y + 27.0 * scale;
        // Time, left aligned, vertically centered in the bar.
        painter.text(
            egui::pos2(rect.min.x + 26.0 * scale, cy),
            egui::Align2::LEFT_CENTER,
            &self.cached_time_str,
            egui::FontId::proportional(16.5 * scale),
            egui::Color32::WHITE,
        );

        let bat = self.cached_battery;
        let charging = bat.has_battery && bat.state == wineglass_host::BatteryState::Charging;
        let frac = if bat.has_battery && bat.level >= 0.0 {
            bat.level.clamp(0.0, 1.0)
        } else {
            1.0 // desktop / AC power: full battery, no fake percentage
        };

        // Right group, anchored at the right edge: [link] [bolt] [battery+cap]
        let right_edge = rect.max.x - 14.0 * scale;
        let cap_w = 1.6 * scale;
        let cap_h = 4.4 * scale;
        let body_w = 29.0 * scale;
        let body_h = 13.5 * scale;
        let body_right = right_edge - cap_w - 1.3 * scale;
        let body_x = body_right - body_w;
        let body = egui::Rect::from_min_size(
            egui::pos2(body_x, cy - body_h * 0.5),
            egui::vec2(body_w, body_h),
        );
        let outline_col = egui::Color32::from_rgba_unmultiplied(255, 255, 255, 110);
        painter.rect_stroke(
            body,
            egui::Rounding::same(4.0 * scale),
            egui::Stroke::new(1.0 * scale, outline_col),
        );

        let inner = body.shrink(1.3 * scale);
        if frac > 0.0 {
            let fill_color = if charging {
                egui::Color32::from_rgb(48, 209, 88)
            } else if frac <= 0.20 {
                egui::Color32::from_rgb(255, 59, 48)
            } else {
                egui::Color32::WHITE
            };
            let fill_w = if frac >= 1.0 {
                inner.width()
            } else {
                (inner.width() * frac).max(2.0 * scale)
            };
            let fill_rect =
                egui::Rect::from_min_size(inner.min, egui::vec2(fill_w, inner.height()));
            painter.rect_filled(fill_rect, egui::Rounding::same(2.8 * scale), fill_color);
        }
        // cap
        let cap = egui::Rect::from_min_size(
            egui::pos2(body_right + 1.3 * scale, cy - cap_h * 0.5),
            egui::vec2(cap_w, cap_h),
        );
        painter.rect_filled(
            cap,
            egui::Rounding::same(0.8 * scale),
            egui::Color32::from_rgba_unmultiplied(170, 170, 170, 190),
        );

        // Charging bolt inside the battery at its right end (iOS style):
        // dark when it sits on the filled portion, white when the fill
        // has not reached it yet — always inside the battery outline.
        if charging {
            let bolt_cx = inner.max.x - 5.0 * scale;
            let fill_right = inner.min.x + inner.width() * frac;
            let col = if fill_right >= bolt_cx {
                egui::Color32::from_rgba_unmultiplied(0, 0, 0, 220)
            } else {
                egui::Color32::from_rgba_unmultiplied(255, 255, 255, 240)
            };
            Self::draw_bolt(painter, bolt_cx, cy, scale, col);
        }

        // Connectivity glyph (Wi-Fi only), tightly grouped left of battery.
        let icon_w = 19.0 * scale;
        let icon_cx = body_x - 5.0 * scale - icon_w * 0.5;
        self.draw_link_icon(painter, icon_cx, cy, scale);
    }

    fn boot_screen(&self, ui: &mut egui::Ui, rect: egui::Rect, scale: f32) {
        let painter = ui.painter();
        let center = rect.center();
        painter.text(
            egui::pos2(center.x, center.y - 26.0 * scale),
            egui::Align2::CENTER_CENTER,
            "iComputer",
            egui::FontId::proportional(38.0 * scale),
            egui::Color32::WHITE,
        );
        painter.text(
            egui::pos2(center.x, center.y + 14.0 * scale),
            egui::Align2::CENTER_CENTER,
            &self.config.title,
            egui::FontId::proportional(15.0 * scale),
            egui::Color32::from_gray(150),
        );
        // Subtle animated loading bar
        let t = (self.started.elapsed().as_secs_f32() / (BOOT_DURATION_MS as f32 / 1000.0))
            .clamp(0.0, 1.0);
        let bw = 120.0 * scale;
        let bh = 3.0 * scale;
        let track = egui::Rect::from_center_size(
            egui::pos2(center.x, center.y + 44.0 * scale),
            egui::vec2(bw, bh),
        );
        painter.rect_filled(
            track,
            egui::Rounding::same(bh * 0.5),
            egui::Color32::from_gray(45),
        );
        let fill = egui::Rect::from_min_size(track.min, egui::vec2(bw * t, bh));
        painter.rect_filled(fill, egui::Rounding::same(bh * 0.5), egui::Color32::WHITE);
    }

    fn guest_screen(&mut self, ui: &mut egui::Ui, rect: egui::Rect, scale: f32) {
        let (output, error_line) = match &self.config.mode {
            ShellMode::Guest { output, error, .. } => (output.clone(), error.clone()),
            _ => (String::new(), None),
        };
        let painter = ui.painter();
        self.draw_status_bar(painter, rect, scale);

        let cx = rect.center().x;
        let mut cy = rect.min.y + 340.0 * scale;

        if let Some(err) = &error_line {
            painter.text(
                egui::pos2(cx, cy - 28.0 * scale),
                egui::Align2::CENTER_CENTER,
                "Launch Failed",
                egui::FontId::proportional(24.0 * scale),
                egui::Color32::from_rgb(255, 105, 97),
            );
            let galley = painter.layout(
                err.clone(),
                egui::FontId::proportional(14.0 * scale),
                egui::Color32::from_gray(200),
                rect.width() - 48.0 * scale,
            );
            let gpos = egui::pos2(cx - galley.size().x * 0.5, cy);
            painter.galley(gpos, galley, egui::Color32::from_gray(200));
            cy += 90.0 * scale;
        } else {
            let text = output.trim();
            let display = if text.is_empty() {
                "(no guest output)"
            } else {
                text
            };
            let font_size = if display.len() > 28 {
                20.0 * scale
            } else if display.len() > 16 {
                26.0 * scale
            } else {
                34.0 * scale
            };
            let galley = painter.layout(
                display.to_string(),
                egui::FontId::proportional(font_size),
                egui::Color32::WHITE,
                rect.width() - 48.0 * scale,
            );
            let gpos = egui::pos2(cx - galley.size().x * 0.5, cy - galley.size().y * 0.5);
            cy += galley.size().y * 0.5 + 34.0 * scale;
            painter.galley(gpos, galley, egui::Color32::WHITE);
        }

        // Clean interactive pill button (proves mouse-as-touch hit testing)
        let btn_size = egui::vec2(148.0 * scale, 48.0 * scale);
        let btn_rect = egui::Rect::from_center_size(egui::pos2(cx, cy + 28.0 * scale), btn_size);
        let resp = ui.allocate_rect(btn_rect, egui::Sense::click());
        let bg = if resp.is_pointer_button_down_on() {
            egui::Color32::from_rgb(70, 140, 255)
        } else if resp.hovered() {
            egui::Color32::from_rgb(30, 145, 255)
        } else {
            egui::Color32::from_rgb(10, 132, 255)
        };
        let painter = ui.painter();
        painter.rect_filled(btn_rect, egui::Rounding::same(btn_size.y * 0.5), bg);
        painter.text(
            btn_rect.center(),
            egui::Align2::CENTER_CENTER,
            "Tap me",
            egui::FontId::proportional(17.0 * scale),
            egui::Color32::WHITE,
        );
        if resp.clicked() {
            self.taps += 1;
            eprintln!("[wineglass:touch] tap button count={}", self.taps);
        }

        painter.text(
            egui::pos2(cx, btn_rect.max.y + 24.0 * scale),
            egui::Align2::CENTER_TOP,
            format!("taps: {}", self.taps),
            egui::FontId::proportional(15.0 * scale),
            egui::Color32::from_gray(160),
        );
    }

    fn calculator_screen(&mut self, ui: &mut egui::Ui, rect: egui::Rect, scale: f32) {
        // Exact iOS Calculator layout inside 390x844 logical coordinates.
        let side_pad = 16.0 * scale;
        let gap = 12.0 * scale;
        let btn_d = (rect.width() - side_pad * 2.0 - gap * 3.0) / 4.0;
        let keypad_h = btn_d * 5.0 + gap * 4.0;
        let bottom_pad = 40.0 * scale;
        let keypad_top = rect.max.y - bottom_pad - keypad_h;

        self.draw_status_bar(ui.painter(), rect, scale);

        // Right-aligned display value above the keypad, auto-shrinking to fit.
        let display = self.calc.display().to_string();
        let max_text_w = rect.width() - side_pad * 2.0 - 8.0 * scale;
        let mut font_size = 80.0 * scale;
        let galley = loop {
            let g = ui.painter().layout_no_wrap(
                display.clone(),
                egui::FontId::proportional(font_size),
                egui::Color32::WHITE,
            );
            if g.size().x <= max_text_w || font_size <= 32.0 * scale {
                break g;
            }
            font_size *= 0.9;
        };
        let display_pos = egui::pos2(
            rect.max.x - side_pad - 6.0 * scale - galley.size().x,
            keypad_top - 18.0 * scale - galley.size().y,
        );
        ui.painter()
            .galley(display_pos, galley, egui::Color32::WHITE);

        // 5x4 keypad grid with exact circular/pill buttons.
        let rows: [[Option<(&str, CalcKey)>; 4]; 5] = [
            [
                Some(("AC", CalcKey::Clear)),
                Some(("±", CalcKey::Sign)),
                Some(("%", CalcKey::Percent)),
                Some(("÷", CalcKey::Divide)),
            ],
            [
                Some(("7", CalcKey::Digit(7))),
                Some(("8", CalcKey::Digit(8))),
                Some(("9", CalcKey::Digit(9))),
                Some(("×", CalcKey::Multiply)),
            ],
            [
                Some(("4", CalcKey::Digit(4))),
                Some(("5", CalcKey::Digit(5))),
                Some(("6", CalcKey::Digit(6))),
                Some(("−", CalcKey::Subtract)),
            ],
            [
                Some(("1", CalcKey::Digit(1))),
                Some(("2", CalcKey::Digit(2))),
                Some(("3", CalcKey::Digit(3))),
                Some(("+", CalcKey::Add)),
            ],
            [
                Some(("0", CalcKey::Digit(0))),
                None, // spanned by 0
                Some((".", CalcKey::Decimal)),
                Some(("=", CalcKey::Equals)),
            ],
        ];

        let active_op = if !self.calc.is_entering() {
            self.calc.pending_op()
        } else {
            None
        };

        for (r, row) in rows.iter().enumerate() {
            for (c, cell) in row.iter().enumerate() {
                let Some((title, key)) = *cell else {
                    continue;
                };
                let is_zero = r == 4 && c == 0;
                let w = if is_zero { btn_d * 2.0 + gap } else { btn_d };
                let x = rect.min.x + side_pad + (c as f32) * (btn_d + gap);
                let y = keypad_top + (r as f32) * (btn_d + gap);
                let brect = egui::Rect::from_min_size(egui::pos2(x, y), egui::vec2(w, btn_d));

                let resp = ui.allocate_rect(brect, egui::Sense::click());
                let is_op_col = c == 3;
                let is_top_fn = r == 0 && c < 3;
                let is_active_op = matches!(
                    key,
                    CalcKey::Add | CalcKey::Subtract | CalcKey::Multiply | CalcKey::Divide
                ) && active_op == Some(key);

                let (fill, text_color) = if is_active_op {
                    (egui::Color32::WHITE, egui::Color32::from_rgb(255, 159, 10))
                } else if is_op_col {
                    let base = if resp.is_pointer_button_down_on() {
                        egui::Color32::from_rgb(251, 199, 141)
                    } else if resp.hovered() {
                        egui::Color32::from_rgb(255, 179, 64)
                    } else {
                        egui::Color32::from_rgb(255, 159, 10)
                    };
                    (base, egui::Color32::WHITE)
                } else if is_top_fn {
                    let base = if resp.is_pointer_button_down_on() {
                        egui::Color32::from_rgb(217, 217, 217)
                    } else if resp.hovered() {
                        egui::Color32::from_rgb(196, 196, 196)
                    } else {
                        egui::Color32::from_rgb(165, 165, 165)
                    };
                    (base, egui::Color32::BLACK)
                } else {
                    let base = if resp.is_pointer_button_down_on() {
                        egui::Color32::from_rgb(115, 115, 115)
                    } else if resp.hovered() {
                        egui::Color32::from_rgb(76, 76, 76)
                    } else {
                        egui::Color32::from_rgb(51, 51, 51)
                    };
                    (base, egui::Color32::WHITE)
                };

                let painter = ui.painter();
                painter.rect_filled(brect, egui::Rounding::same(btn_d * 0.5), fill);
                let text_size = if is_op_col {
                    38.0 * scale
                } else if is_top_fn && title == "AC" {
                    28.0 * scale
                } else {
                    34.0 * scale
                };
                let text_pos = if is_zero {
                    egui::pos2(brect.min.x + btn_d * 0.5, brect.center().y)
                } else {
                    brect.center()
                };
                painter.text(
                    text_pos,
                    egui::Align2::CENTER_CENTER,
                    title,
                    egui::FontId::proportional(text_size),
                    text_color,
                );

                if resp.clicked() {
                    self.calc.press(key);
                }
            }
        }
    }

    fn scene_screen(
        &mut self,
        ui: &mut egui::Ui,
        origin_rect: egui::Rect,
        scale: f32,
        root: &SceneNode,
        on_action: &SceneActionCb,
    ) -> Option<SceneNode> {
        let mut clicked_action: Option<String> = None;
        self.render_scene_node(ui, origin_rect.min, scale, root, &mut clicked_action);
        if !matches!(
            self.config.mode,
            ShellMode::GuestScene {
                hide_status: true,
                ..
            }
        ) {
            self.draw_status_bar(ui.painter(), origin_rect, scale);
        }
        if let Some(action_id) = clicked_action {
            self.taps += 1;
            self.debug.last_stub = Some(format!("action {action_id}"));
            return on_action.lock().unwrap()(&action_id);
        }
        None
    }

    fn render_scene_node(
        &self,
        ui: &mut egui::Ui,
        parent_origin: egui::Pos2,
        scale: f32,
        node: &SceneNode,
        clicked_action: &mut Option<String>,
    ) {
        let to_color = |c: ColorRgba| -> egui::Color32 {
            egui::Color32::from_rgba_unmultiplied(
                (c.0.clamp(0.0, 1.0) * 255.0) as u8,
                (c.1.clamp(0.0, 1.0) * 255.0) as u8,
                (c.2.clamp(0.0, 1.0) * 255.0) as u8,
                (c.3.clamp(0.0, 1.0) * 255.0) as u8,
            )
        };
        let to_rect = |f: &Rect| -> egui::Rect {
            egui::Rect::from_min_size(
                egui::pos2(parent_origin.x + f.x * scale, parent_origin.y + f.y * scale),
                egui::vec2(f.width * scale, f.height * scale),
            )
        };

        match node {
            SceneNode::View {
                frame,
                background,
                corner_radius,
                children,
            } => {
                let r = to_rect(frame);
                let bg = to_color(*background);
                if background.3 > 0.0 {
                    ui.painter()
                        .rect_filled(r, egui::Rounding::same(*corner_radius * scale), bg);
                }
                for child in children {
                    self.render_scene_node(ui, r.min, scale, child, clicked_action);
                }
            }
            SceneNode::Label {
                frame,
                text,
                font_size,
                color,
                align,
            } => {
                let r = to_rect(frame);
                let col = to_color(*color);
                let mut fs = (*font_size) * scale;
                let max_w = (r.width() - 4.0 * scale).max(16.0);
                let galley = loop {
                    let g = ui.painter().layout_no_wrap(
                        text.clone(),
                        egui::FontId::proportional(fs),
                        col,
                    );
                    if g.size().x <= max_w || fs <= 24.0 * scale {
                        break g;
                    }
                    fs *= 0.9;
                };
                let gx = match align {
                    TextAlign::Left => r.min.x,
                    TextAlign::Center => r.center().x - galley.size().x * 0.5,
                    TextAlign::Right => r.max.x - galley.size().x,
                };
                let gy = r.center().y - galley.size().y * 0.5;
                ui.painter().galley(egui::pos2(gx, gy), galley, col);
            }
            SceneNode::Button {
                frame,
                title,
                font_size,
                corner_radius,
                background,
                text_color,
                align_left_circle,
                action,
            } => {
                let r = to_rect(frame);
                let resp = ui.allocate_rect(r, egui::Sense::click());
                let mut bg = to_color(*background);
                if resp.is_pointer_button_down_on() {
                    bg = brighten(bg, 45);
                } else if resp.hovered() {
                    bg = brighten(bg, 22);
                }
                let rounding = if *corner_radius > 0.0 {
                    *corner_radius * scale
                } else {
                    0.0
                };
                let painter = ui.painter();
                painter.rect_filled(r, egui::Rounding::same(rounding), bg);
                let text_pos = if *align_left_circle {
                    egui::pos2(r.min.x + r.height() * 0.5, r.center().y)
                } else {
                    r.center()
                };
                let col = to_color(*text_color);
                let pt = |x, y| text_pos + egui::vec2(x, y) * scale;
                let stroke = egui::Stroke::new(2.0 * scale, col);
                match title.as_str() {
                    "≡" => {
                        for y in [-5., 0., 5.] {
                            painter.circle_filled(pt(-8., y), 1.3 * scale, col);
                            painter.line_segment([pt(-4., y), pt(9., y)], stroke);
                        }
                    }
                    "▦" => {
                        painter.rect_stroke(
                            egui::Rect::from_two_pos(pt(-7., -10.), pt(7., 10.)),
                            3. * scale,
                            stroke,
                        );
                        painter.line_segment([pt(-4., -5.), pt(4., -5.)], stroke);
                        for y in [0., 5.] {
                            for x in [-4., 0., 4.] {
                                painter.circle_filled(pt(x, y), 1.2 * scale, col);
                            }
                        }
                    }
                    "⌫" => {
                        painter.add(egui::Shape::closed_line(
                            vec![
                                pt(-16., 0.),
                                pt(-7., -10.),
                                pt(14., -10.),
                                pt(14., 10.),
                                pt(-7., 10.),
                            ],
                            stroke,
                        ));
                        for y in [-4., 4.] {
                            painter.line_segment([pt(-2., y), pt(6., -y)], stroke);
                        }
                    }
                    _ => {
                        painter.text(
                            text_pos,
                            egui::Align2::CENTER_CENTER,
                            title,
                            egui::FontId::proportional((*font_size) * scale),
                            col,
                        );
                    }
                }
                if resp.clicked() {
                    *clicked_action = Some(action.clone());
                }
            }
            SceneNode::Surface {
                frame,
                clear,
                draws,
            } => {
                let r = to_rect(frame);
                let painter = ui.painter().with_clip_rect(r.intersect(ui.clip_rect()));
                painter.rect_filled(
                    r,
                    0.,
                    to_color(ColorRgba(clear[0], clear[1], clear[2], clear[3])),
                );
                let mut textures = self.textures.borrow_mut();
                textures.retain(|_, (weak, _)| weak.strong_count() > 0);
                for draw in draws.iter() {
                    let mut mesh = egui::Mesh::default();
                    if let Some(texture) = &draw.texture {
                        let key = Arc::as_ptr(texture) as usize;
                        let handle = &textures
                            .entry(key)
                            .or_insert_with(|| {
                                let pixels = egui::ColorImage::from_rgba_unmultiplied(
                                    texture.size,
                                    &texture.rgba,
                                );
                                (
                                    Arc::downgrade(texture),
                                    ui.ctx().load_texture(
                                        format!("guest-{key}"),
                                        pixels,
                                        egui::TextureOptions::LINEAR,
                                    ),
                                )
                            })
                            .1;
                        mesh.texture_id = handle.id();
                    }
                    for v in &draw.vertices {
                        let pos = r.min + egui::vec2(v.pos[0] * r.width(), v.pos[1] * r.height());
                        let [r, g, b, a] = v.color;
                        mesh.vertices.push(egui::epaint::Vertex {
                            pos,
                            uv: if draw.texture.is_some() {
                                v.uv.into()
                            } else {
                                egui::epaint::WHITE_UV
                            },
                            color: egui::Color32::from_rgba_unmultiplied(r, g, b, a),
                        });
                    }
                    mesh.indices.extend(0..mesh.vertices.len() as u32);
                    painter.add(mesh);
                }
            }
            SceneNode::Image { frame, name } => {
                let r = to_rect(frame);
                ui.painter()
                    .rect_stroke(r, 0.0, egui::Stroke::new(1.0_f32, egui::Color32::GRAY));
                ui.painter().text(
                    r.center(),
                    egui::Align2::CENTER_CENTER,
                    name,
                    egui::FontId::proportional(12.0 * scale),
                    egui::Color32::LIGHT_GRAY,
                );
            }
        }
    }

    fn debug_overlay(&self, ctx: &egui::Context, phone: egui::Rect, scale: f32) {
        egui::Area::new(egui::Id::new("debug_overlay"))
            .fixed_pos(phone.min + egui::vec2(10.0 * scale, 42.0 * scale))
            .show(ctx, |ui| {
                egui::Frame::none()
                    .fill(egui::Color32::from_rgba_unmultiplied(10, 10, 14, 215))
                    .rounding(egui::Rounding::same(10.0))
                    .inner_margin(egui::Margin::same(10.0))
                    .show(ui, |ui| {
                        ui.set_width(240.0 * scale);
                        ui.label(
                            egui::RichText::new("DEBUG (F2 to hide)")
                                .strong()
                                .color(egui::Color32::YELLOW)
                                .size(13.0 * scale),
                        );
                        ui.label(format!("fps: {:.0}", self.fps_ema));
                        ui.label(format!("guest: {}", self.debug.guest_state));
                        match &self.cached_link {
                            Some(l) => {
                                ui.label(format!("host link: {}", l.describe()));
                            }
                            None => {
                                ui.label("host link: none detected");
                            }
                        }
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

fn brighten(c: egui::Color32, delta: u8) -> egui::Color32 {
    egui::Color32::from_rgba_unmultiplied(
        c.r().saturating_add(delta),
        c.g().saturating_add(delta),
        c.b().saturating_add(delta),
        c.a(),
    )
}

fn char_to_calc_key(ch: char) -> Option<CalcKey> {
    match ch {
        '0'..='9' => Some(CalcKey::Digit(ch as u8 - b'0')),
        '.' => Some(CalcKey::Decimal),
        '+' => Some(CalcKey::Add),
        '-' => Some(CalcKey::Subtract),
        '*' | 'x' | 'X' => Some(CalcKey::Multiply),
        '/' => Some(CalcKey::Divide),
        '%' => Some(CalcKey::Percent),
        '=' => Some(CalcKey::Equals),
        'c' | 'C' => Some(CalcKey::Clear),
        _ => None,
    }
}

/// Render a single frame of the phone shell headlessly via Vulkan to RGBA bytes
/// (`width * height * 4`). Used by offscreen preview verification tests/tools.
/// Test/preview override for the status-bar host state (link + battery),
/// so every icon state can be rendered and screenshot-verified.
pub struct MockHostStatus {
    pub link: Option<wineglass_host::LinkInfo>,
    pub battery: wineglass_host::BatteryInfo,
}

pub fn render_offscreen_rgba(
    config: ShellConfig,
    width: u32,
    height: u32,
    skip_boot: bool,
) -> Result<Vec<u8>, ShellError> {
    render_offscreen_rgba_inner(config, width, height, skip_boot, None)
}

pub fn render_offscreen_rgba_with_mock_status(
    config: ShellConfig,
    width: u32,
    height: u32,
    skip_boot: bool,
    mock: MockHostStatus,
) -> Result<Vec<u8>, ShellError> {
    render_offscreen_rgba_inner(config, width, height, skip_boot, Some(mock))
}

fn render_offscreen_rgba_inner(
    config: ShellConfig,
    width: u32,
    height: u32,
    skip_boot: bool,
    mock: Option<MockHostStatus>,
) -> Result<Vec<u8>, ShellError> {
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
        backends: wgpu::Backends::VULKAN,
        ..Default::default()
    });
    let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: wgpu::PowerPreference::HighPerformance,
        compatible_surface: None,
        force_fallback_adapter: false,
    }))
    .ok_or_else(|| ShellError::VulkanUnavailable("no Vulkan adapter found".into()))?;
    let (device, queue) = pollster::block_on(adapter.request_device(
        &wgpu::DeviceDescriptor {
            required_features: wgpu::Features::empty(),
            required_limits: wgpu::Limits::default(),
            label: Some("icomputer-offscreen"),
        },
        None,
    ))
    .map_err(|e| ShellError::VulkanUnavailable(e.to_string()))?;

    let format = wgpu::TextureFormat::Rgba8UnormSrgb;
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("offscreen-target"),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());

    let mut renderer = egui_wgpu::Renderer::new(&device, format, None, 1);
    let mut app = ShellApp::new(config);
    if let Some(m) = mock {
        app.cached_link = m.link;
        app.cached_battery = m.battery;
    }
    app.skip_boot = skip_boot;
    app.fps_ema = 60.0;

    app.egui_ctx.set_pixels_per_point(1.0);
    let raw_input = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(width as f32, height as f32),
        )),
        ..Default::default()
    };
    // Run 2 frames so egui layout settles, uploading texture deltas on EVERY frame
    // (frame 0 carries the font atlas containing the white pixel used by solid shapes).
    let mut final_output = None;
    for _ in 0..2 {
        app.egui_ctx.begin_frame(raw_input.clone());
        app.ui(&app.egui_ctx.clone());
        let out = app.egui_ctx.end_frame();
        for (id, delta) in &out.textures_delta.set {
            renderer.update_texture(&device, &queue, *id, delta);
        }
        final_output = Some(out);
    }
    let full_output = final_output.unwrap();
    let clipped = app
        .egui_ctx
        .tessellate(full_output.shapes, full_output.pixels_per_point);
    let screen_descriptor = egui_wgpu::ScreenDescriptor {
        size_in_pixels: [width, height],
        pixels_per_point: 1.0,
    };
    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
        label: Some("icomputer-offscreen"),
    });
    renderer.update_buffers(&device, &queue, &mut encoder, &clipped, &screen_descriptor);
    {
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("egui-offscreen"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &view,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
        });
        renderer.render(&mut pass, &clipped, &screen_descriptor);
    }

    let bytes_per_pixel = 4u32;
    let unpadded_bpr = width * bytes_per_pixel;
    let align = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
    let padded_bpr = unpadded_bpr.div_ceil(align) * align;
    let buffer = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("offscreen-readback"),
        size: (padded_bpr * height) as u64,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    encoder.copy_texture_to_buffer(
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
                bytes_per_row: Some(padded_bpr),
                rows_per_image: Some(height),
            },
        },
        wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
    );
    queue.submit(std::iter::once(encoder.finish()));

    let slice = buffer.slice(..);
    let (tx, rx) = std::sync::mpsc::channel();
    slice.map_async(wgpu::MapMode::Read, move |r| {
        let _ = tx.send(r);
    });
    device.poll(wgpu::Maintain::Wait);
    rx.recv()
        .map_err(|e| ShellError::Surface(e.to_string()))?
        .map_err(|e| ShellError::Surface(e.to_string()))?;

    let mapped = slice.get_mapped_range();
    let mut out = Vec::with_capacity((unpadded_bpr * height) as usize);
    for row in 0..height {
        let start = (row * padded_bpr) as usize;
        let end = start + unpadded_bpr as usize;
        out.extend_from_slice(&mapped[start..end]);
    }
    drop(mapped);
    buffer.unmap();
    Ok(out)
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
    event_loop.set_control_flow(ControlFlow::Wait);
    let mut dimensions = config.mode.dimensions();
    let window = WindowBuilder::new()
        .with_title(format!("iComputer — {}", config.title))
        .with_inner_size(winit::dpi::LogicalSize::new(
            dimensions.0 as f64,
            dimensions.1 as f64,
        ))
        .with_min_inner_size(winit::dpi::LogicalSize::new(260.0, 260.0))
        .build(&event_loop)
        .map_err(|e| ShellError::Window(e.to_string()))?;
    // Leak the window so the wgpu surface can be 'static for the event loop.
    let window: &'static winit::window::Window = Box::leak(Box::new(window));

    let mut app = ShellApp::new(config);
    let mut gpu: Option<InnerGpu> = None;
    let mut egui_state: Option<egui_winit::State> = None;

    event_loop
        .run(move |event, elwt| match event {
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
                    let present = wgpu::PresentMode::Fifo;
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
                    gpu = Some(InnerGpu {
                        surface,
                        device,
                        queue,
                        config,
                        renderer,
                    });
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
                        let now = Instant::now();
                        let dt = now.duration_since(app.last_frame).as_secs_f32();
                        if dt > 0.0 && dt < 1.0 {
                            let inst_fps = 1.0 / dt;
                            app.fps_ema = if app.fps_ema == 0.0 {
                                inst_fps
                            } else {
                                app.fps_ema * 0.9 + inst_fps * 0.1
                            };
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
                        if dimensions!=app.config.mode.dimensions(){
                            dimensions=app.config.mode.dimensions();
                            let _=window.request_inner_size(winit::dpi::LogicalSize::new(dimensions.0,dimensions.1));
                        }
                        let full_output = app.egui_ctx.end_frame();
                        let clipped = app
                            .egui_ctx
                            .tessellate(full_output.shapes, full_output.pixels_per_point);
                        if let Some(g) = gpu.as_mut() {
                            for (id, image_delta) in &full_output.textures_delta.set {
                                g.renderer
                                    .update_texture(&g.device, &g.queue, *id, image_delta);
                            }
                            for id in &full_output.textures_delta.free {
                                g.renderer.free_texture(id);
                            }
                            let screen_descriptor = egui_wgpu::ScreenDescriptor {
                                size_in_pixels: [w, h],
                                pixels_per_point: ppp,
                            };
                            let mut encoder = g.device.create_command_encoder(
                                &wgpu::CommandEncoderDescriptor {
                                    label: Some("icomputer-shell"),
                                },
                            );
                            g.renderer.update_buffers(
                                &g.device,
                                &g.queue,
                                &mut encoder,
                                &clipped,
                                &screen_descriptor,
                            );
                            let frame = match g.surface.get_current_texture() {
                                Ok(f) => f,
                                Err(wgpu::SurfaceError::Lost)
                                | Err(wgpu::SurfaceError::Outdated) => {
                                    g.surface.configure(&g.device, &g.config);
                                    return;
                                }
                                Err(e) => {
                                    eprintln!("[wineglass] surface error: {e:?}");
                                    return;
                                }
                            };
                            let view = frame
                                .texture
                                .create_view(&wgpu::TextureViewDescriptor::default());
                            {
                                let mut pass =
                                    encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                                        label: Some("egui"),
                                        color_attachments: &[Some(
                                            wgpu::RenderPassColorAttachment {
                                                view: &view,
                                                resolve_target: None,
                                                ops: wgpu::Operations {
                                                    load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                                                    store: wgpu::StoreOp::Store,
                                                },
                                            },
                                        )],
                                        depth_stencil_attachment: None,
                                        timestamp_writes: None,
                                        occlusion_query_set: None,
                                    });
                                g.renderer
                                    .render(&mut pass, &clipped, &screen_descriptor);
                            }
                            g.queue.submit(std::iter::once(encoder.finish()));
                            frame.present();
                        }
                        if app.is_booting() || app.show_debug {
                            window.request_redraw();
                        }
                    }
                    _ => {
                        window.request_redraw();
                    }
                }
            }
            Event::AboutToWait => {
                if app.is_booting() {
                    window.request_redraw();
                }
            }
            _ => {}
        })
        .map_err(|e| ShellError::Window(e.to_string()))?;
    Ok(())
}
