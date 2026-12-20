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
use crate::window_preferences::WindowPreferences;
use crate::{PHONE_HEIGHT, PHONE_WIDTH};
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const BOOT_DURATION_MS: u128 = 600;

#[derive(Default)]
struct StatusPollTiming {
    clock: Option<Duration>,
    battery: Option<Duration>,
    link: Option<Duration>,
}

#[derive(Default)]
pub(crate) struct UiTiming {
    input: Duration,
    status: Duration,
    status_polls: StatusPollTiming,
    pointer: Duration,
    content: Duration,
}

fn trace_start(enabled: bool) -> Option<Instant> {
    enabled.then(Instant::now)
}

fn trace_elapsed(start: Option<Instant>) -> Duration {
    start.map_or(Duration::ZERO, |start| start.elapsed())
}

fn millis(time: Duration) -> f64 {
    time.as_secs_f64() * 1000.0
}

fn poll_millis(time: Option<Duration>) -> String {
    time.map_or_else(|| "-".into(), |time| format!("{:.1}", millis(time)))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SurfacePointerPhase {
    Down,
    Move,
    Up,
    Cancel,
}

#[derive(Clone, Copy, Debug)]
pub struct SurfacePointer {
    pub phase: SurfacePointerPhase,
    pub x: f32,
    pub y: f32,
    /// When winit delivered the event that egui translated into this sample.
    pub received_at: Option<Instant>,
}

// Keep clocks alongside egui-winit's events, not a second input route.
// Movement floods cannot consume the separately bounded button-edge budget.
#[derive(Default)]
pub(crate) struct PointerEventTimes {
    times: Vec<(usize, Instant)>,
    moves: usize,
    edges: usize,
}

impl PointerEventTimes {
    const PER_KIND: usize = 2048;

    fn append(&mut self, before: usize, events: &[egui::Event], at: Instant) {
        for (index, event) in events.iter().enumerate().skip(before) {
            let count = match event {
                egui::Event::PointerMoved(_) => &mut self.moves,
                egui::Event::PointerButton { .. } => &mut self.edges,
                _ => continue,
            };
            if *count < Self::PER_KIND {
                self.times.push((index, at));
                *count += 1;
            }
        }
    }

    fn at(&self, index: usize, cooked: &egui::Event, raw: &[egui::Event]) -> Option<Instant> {
        // If a consumer removed or changed an event, never borrow a
        // timestamp from a different event. The existing dispatch still runs.
        if raw.get(index) != Some(cooked) {
            return None;
        }
        let entry = self.times.binary_search_by_key(&index, |(i, _)| *i).ok()?;
        Some(self.times[entry].1)
    }

    fn clear(&mut self) {
        self.times.clear();
        self.moves = 0;
        self.edges = 0;
    }
}

pub type SurfacePointerSink = Arc<dyn Fn(SurfacePointer) + Send + Sync>;

/// One notification after this native window is both focused and has presented.
pub type ForegroundSink = Arc<dyn Fn() + Send + Sync>;
/// One-shot notification for a real user window-close event.
pub type WindowCloseSink = Box<dyn FnOnce() + Send>;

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
    fn shows_status_bar(&self) -> bool {
        !matches!(
            self,
            Self::GuestScene {
                hide_status: true,
                ..
            }
        )
    }

    fn dimensions(&self) -> (f32, f32) {
        if let Self::GuestScene { scene, .. } = self {
            if let SceneNode::Surface { frame, .. } = scene {
                if frame.width.is_finite()
                    && frame.height.is_finite()
                    && frame.width > 0.0
                    && frame.height > 0.0
                {
                    return (frame.width, frame.height);
                }
            }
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

pub(crate) struct ShellApp {
    window_preferences: WindowPreferences,
    native_guest_textures: crate::guest_texture::GuestTextures,
    textures: std::cell::RefCell<
        std::collections::HashMap<
            usize,
            (std::sync::Weak<crate::scene::Texture>, egui::TextureHandle),
        >,
    >,
    pub(crate) config: ShellConfig,
    pub(crate) egui_ctx: egui::Context,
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
    pub(crate) surface_pointer: Option<SurfacePointerSink>,
    captured_pointer: Option<SurfacePointer>,
}

impl ShellApp {
    fn new(config: ShellConfig) -> Self {
        Self::with_window_preferences(config, WindowPreferences::default())
    }

    pub(crate) fn with_window_preferences(
        config: ShellConfig,
        window_preferences: WindowPreferences,
    ) -> Self {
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
        let status_visible = window_preferences.shows_status(config.mode.shows_status_bar());
        Self {
            config,
            window_preferences,
            native_guest_textures: Default::default(),
            textures: Default::default(),
            egui_ctx: egui::Context::default(),
            started: Instant::now(),
            skip_boot: false,
            taps: 0,
            calc: CalcCore::new(),
            show_debug: false,
            fps_ema: 0.0,
            last_frame: Instant::now(),
            last_time_poll: status_visible.then(Instant::now),
            last_battery_poll: status_visible.then(Instant::now),
            last_link_poll: status_visible.then(Instant::now),
            cached_time_str: if status_visible {
                window_preferences.format_clock(wineglass_host::local_time())
            } else {
                String::new()
            },
            cached_battery: if status_visible {
                wineglass_host::read_battery()
            } else {
                wineglass_host::BatteryInfo::unknown_desktop()
            },
            cached_link: if status_visible {
                wineglass_host::primary_link()
            } else {
                None
            },
            debug: DebugInfo {
                guest_state,
                missing_imports: missing,
                last_stub,
                ..Default::default()
            },
            phone_rect: None,
            phone_scale: 1.0,
            surface_pointer: None,
            captured_pointer: None,
        }
    }

    pub(crate) fn prepare_guest_sampler_textures(
        &mut self,
        device: &Arc<wgpu::Device>,
        queue: &wgpu::Queue,
        renderer: &mut egui_wgpu::Renderer,
    ) {
        let scene = match &self.config.mode {
            ShellMode::GuestScene { scene, .. } => Some(scene),
            _ => None,
        };
        self.native_guest_textures
            .prepare(scene, device, queue, renderer);
    }

    fn shows_game_surface(&self) -> bool {
        matches!(
            &self.config.mode,
            ShellMode::GuestScene {
                scene: SceneNode::Surface { .. },
                ..
            }
        )
    }

    fn is_booting(&self) -> bool {
        !self.shows_game_surface()
            && !self.skip_boot
            && self.started.elapsed().as_millis() < BOOT_DURATION_MS
    }

    fn cancel_surface_pointer(&mut self, received_at: Instant) {
        if let (Some(sink), Some(mut sample)) =
            (&self.surface_pointer, self.captured_pointer.take())
        {
            sample.phase = SurfacePointerPhase::Cancel;
            sample.received_at = Some(received_at);
            sink(sample);
        }
    }

    fn request_guest_window_close(
        &mut self,
        received_at: Instant,
        close: &mut Option<WindowCloseSink>,
    ) {
        self.cancel_surface_pointer(received_at);
        if let Some(notify) = close.take() {
            notify();
        }
    }

    fn send_surface_pointer(&mut self, rect: egui::Rect, scale: f32, times: &PointerEventTimes) {
        let Some(sink) = &self.surface_pointer else {
            return;
        };
        let events = self.egui_ctx.input(|input| {
            input
                .events
                .iter()
                .enumerate()
                .filter(|(_, event)| {
                    matches!(
                        event,
                        egui::Event::PointerMoved(_) | egui::Event::PointerButton { .. }
                    )
                })
                .map(|(index, event)| (event.clone(), times.at(index, event, &input.raw.events)))
                .collect::<Vec<_>>()
        });
        let mut pending = None;
        for (event, received_at) in events {
            let (phase, pos) = match event {
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    ..
                } if rect.contains(pos) && self.captured_pointer.is_none() => {
                    (SurfacePointerPhase::Down, pos)
                }
                egui::Event::PointerMoved(pos) if self.captured_pointer.is_some() => {
                    (SurfacePointerPhase::Move, pos)
                }
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    ..
                } if self.captured_pointer.is_some() => (SurfacePointerPhase::Up, pos),
                _ => continue,
            };
            let point = (pos - rect.min) / scale;
            let sample = SurfacePointer {
                phase,
                x: point.x,
                y: point.y,
                received_at,
            };
            match phase {
                SurfacePointerPhase::Move => {
                    self.captured_pointer = Some(sample);
                    pending = Some(sample);
                }
                SurfacePointerPhase::Down => {
                    self.captured_pointer = Some(sample);
                    sink(sample);
                }
                SurfacePointerPhase::Up => {
                    if let Some(sample) = pending.take() {
                        sink(sample);
                    }
                    self.captured_pointer = None;
                    sink(sample);
                }
                SurfacePointerPhase::Cancel => unreachable!(),
            }
        }
        if let Some(sample) = pending {
            sink(sample);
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
                    if self.surface_pointer.is_none()
                        && *pressed
                        && *button == egui::PointerButton::Primary
                    {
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

    pub(crate) fn ui(
        &mut self,
        ctx: &egui::Context,
        trace: bool,
        times: &PointerEventTimes,
    ) -> UiTiming {
        let start = trace_start(trace);
        self.handle_pointer_and_keys();
        let input = trace_elapsed(start);
        let start = trace_start(trace);
        let status_polls = self.refresh_host_status(trace);
        let status = trace_elapsed(start);
        let mut pointer = Duration::ZERO;
        let start = trace_start(trace);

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
                if self.shows_game_surface() {
                    let before_pointer = trace_start(trace);
                    self.send_surface_pointer(rect, scale, times);
                    pointer = trace_elapsed(before_pointer);
                }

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
                if !self.shows_game_surface() {
                    self.draw_home_indicator(child.painter(), rect, scale);
                }

                if self.show_debug && !booting {
                    self.debug_overlay(ctx, rect, scale);
                }
            });
        UiTiming {
            input,
            status,
            status_polls,
            pointer,
            content: trace_elapsed(start),
        }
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

    fn shows_status_bar(&self) -> bool {
        self.window_preferences
            .shows_status(self.config.mode.shows_status_bar())
    }

    fn refresh_host_status(&mut self, trace: bool) -> StatusPollTiming {
        let mut timing = StatusPollTiming::default();
        if !self.shows_status_bar() {
            return timing;
        }
        let now = Instant::now();
        let need_time = self
            .last_time_poll
            .map(|t| now.duration_since(t).as_secs() >= 10)
            .unwrap_or(true);
        if need_time {
            let start = trace_start(trace);
            self.cached_time_str = self
                .window_preferences
                .format_clock(wineglass_host::local_time());
            timing.clock = start.map(|start| start.elapsed());
            self.last_time_poll = Some(now);
        }
        let need_bat = self
            .last_battery_poll
            .map(|t| now.duration_since(t).as_secs() >= 30)
            .unwrap_or(true);
        if need_bat {
            let start = trace_start(trace);
            self.cached_battery = wineglass_host::read_battery();
            timing.battery = start.map(|start| start.elapsed());
            self.last_battery_poll = Some(now);
        }
        let need_link = self
            .last_link_poll
            .map(|t| now.duration_since(t).as_secs() >= 10)
            .unwrap_or(true);
        if need_link {
            let start = trace_start(trace);
            self.cached_link = wineglass_host::primary_link();
            timing.link = start.map(|start| start.elapsed());
            self.last_link_poll = Some(now);
        }
        timing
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
        if !self.shows_status_bar() {
            return;
        }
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
        if self.shows_status_bar() {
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
                    if let Some(id) = self
                        .native_guest_textures
                        .resident_id(draw.resident.as_ref(), draw.sampler)
                    {
                        mesh.texture_id = id;
                    } else if let Some(texture) = draw.cpu_texture() {
                        if let Some(id) = self.native_guest_textures.id(texture, draw.sampler) {
                            mesh.texture_id = id;
                        } else {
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
                    } else if draw.resident.is_some() {
                        // Never turn a failed image into an opaque white mesh.
                        continue;
                    }
                    for v in &draw.vertices {
                        let pos = r.min + egui::vec2(v.pos[0] * r.width(), v.pos[1] * r.height());
                        mesh.vertices.push(egui::epaint::Vertex {
                            pos,
                            uv: if draw.texture.is_some() || draw.resident.is_some() {
                                v.uv.into()
                            } else {
                                egui::epaint::WHITE_UV
                            },
                            color: retained_vertex_color(v.color, draw.additive),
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

fn retained_vertex_color([r, g, b, a]: [u8; 4], additive: bool) -> egui::Color32 {
    let source = egui::Color32::from_rgba_unmultiplied(r, g, b, a);
    // Preserve the library's premultiplied RGB but leave the destination
    // untouched: egui's color blend is ONE, ONE_MINUS_SRC_ALPHA.
    if additive {
        source.additive()
    } else {
        source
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

    let device = Arc::new(device);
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
    app.prepare_guest_sampler_textures(&device, &queue, &mut renderer);
    for _ in 0..2 {
        app.egui_ctx.begin_frame(raw_input.clone());
        app.ui(&app.egui_ctx.clone(), false, &PointerEventTimes::default());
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
    device: Arc<wgpu::Device>,
    queue: Arc<wgpu::Queue>,
    config: wgpu::SurfaceConfiguration,
    renderer: egui_wgpu::Renderer,
}

/// One completed guest surface and its production timing, not a host redraw.
#[derive(Clone, Debug)]
pub struct GuestFrameUpdate {
    pub scene: SceneNode,
    pub sequence: u64,
    pub produced_at: Instant,
    pub callback_time: Duration,
}

#[path = "frame_profile.rs"]
#[doc(hidden)]
pub mod frame_profile;

/// Latest-only guest display updates, independent of input responses.
///
/// At most one wake belongs to a pending redraw. A faster producer replaces
/// the frame in place instead of queueing obsolete frames or extra wakes.
#[derive(Clone, Default)]
pub struct FrameMailbox {
    state: Arc<Mutex<FrameMailboxState>>,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum FrameSignal {
    #[default]
    Idle,
    WakeQueued,
    RedrawRequested,
}

type FrameWake = Arc<dyn Fn() + Send + Sync>;

#[derive(Default)]
struct FrameMailboxState {
    latest: Option<GuestFrameUpdate>,
    wake: Option<FrameWake>,
    signal: FrameSignal,
    present_gpu: Option<Arc<crate::resident_present::SharedPresentGpu>>,
}

impl FrameMailboxState {
    fn queue_wake(&mut self) -> Option<FrameWake> {
        if self.latest.is_none() || self.signal != FrameSignal::Idle {
            return None;
        }
        let wake = self.wake.clone()?;
        self.signal = FrameSignal::WakeQueued;
        Some(wake)
    }
}

impl FrameMailbox {
    /// The latest window-device generation, or None before readiness and on shutdown.
    pub fn present_gpu(&self) -> Option<Arc<crate::resident_present::SharedPresentGpu>> {
        self.state.lock().unwrap().present_gpu.clone()
    }

    pub(crate) fn set_present_gpu(
        &self,
        gpu: Option<Arc<crate::resident_present::SharedPresentGpu>>,
    ) {
        self.state.lock().unwrap().present_gpu = gpu;
    }

    pub fn publish(&self, frame: GuestFrameUpdate) {
        let wake = {
            let mut state = self.state.lock().unwrap();
            state.latest = Some(frame);
            state.queue_wake()
        };
        // Do not call into platform/event-loop code under the mailbox lock.
        if let Some(wake) = wake {
            wake();
        }
    }

    fn set_waker(&self, wake: impl Fn() + Send + Sync + 'static) {
        let wake = {
            let mut state = self.state.lock().unwrap();
            state.wake = Some(Arc::new(wake));
            // Covers a guest frame produced before Winit was ready.
            state.queue_wake()
        };
        if let Some(wake) = wake {
            wake();
        }
    }

    fn request_redraw_on_wake(&self) -> bool {
        let mut state = self.state.lock().unwrap();
        if state.signal != FrameSignal::WakeQueued {
            return false;
        }
        if state.latest.is_some() {
            state.signal = FrameSignal::RedrawRequested;
            true
        } else {
            // An input/OS redraw may already have consumed the frame.
            state.signal = FrameSignal::Idle;
            false
        }
    }

    pub(crate) fn take_for_redraw(&self) -> Option<GuestFrameUpdate> {
        let mut state = self.state.lock().unwrap();
        if state.signal == FrameSignal::RedrawRequested {
            state.signal = FrameSignal::Idle;
        }
        // If a Winit wake is still queued, it already covers any publish
        // racing this input/OS redraw. Leave that wake in charge.
        state.latest.take()
    }
}

const GUEST_TITLE_PERIOD: Duration = Duration::from_millis(250);
const GUEST_STALL_AFTER: Duration = Duration::from_secs(1);

#[derive(Clone, Copy)]
struct GuestFrameSample {
    sequence: u64,
    produced_at: Instant,
    callback_time: Duration,
    batches: usize,
}

#[derive(Default)]
struct GuestFrameStats {
    latest: Option<GuestFrameSample>,
    seconds_per_frame: Option<f64>,
}

impl GuestFrameStats {
    fn observe(&mut self, frame: &GuestFrameUpdate) -> bool {
        let SceneNode::Surface { draws, .. } = &frame.scene else {
            return false;
        };
        if let Some(last) = self.latest {
            if frame.sequence <= last.sequence || frame.produced_at < last.produced_at {
                return false;
            }
            // The latest-only mailbox may skip guest frames. Sequence deltas
            // recover the producer rate instead of counting host observations.
            let elapsed = frame.produced_at.duration_since(last.produced_at);
            self.seconds_per_frame = (!elapsed.is_zero())
                .then(|| elapsed.as_secs_f64() / (frame.sequence - last.sequence) as f64);
        }
        self.latest = Some(GuestFrameSample {
            sequence: frame.sequence,
            produced_at: frame.produced_at,
            callback_time: frame.callback_time,
            batches: draws.len(),
        });
        true
    }

    fn caption(
        &self,
        base: &str,
        now: Instant,
        seed_submitted_at: Option<Instant>,
        seed_batches: usize,
    ) -> String {
        if let Some(latest) = self.latest {
            let age = now.saturating_duration_since(latest.produced_at);
            let batches = latest.batches;
            if age >= GUEST_STALL_AFTER {
                return format!(
                    "{base} | 0 guest FPS | last frame {:.1}s ago | {batches} batches/frame",
                    age.as_secs_f64()
                );
            }
            let callback_ms = latest.callback_time.as_secs_f64() * 1_000.0;
            if let Some(period) = self.seconds_per_frame {
                return format!(
                    "{base} | {:.1} guest FPS | {:.1} ms/frame | {batches} batches/frame | {callback_ms:.1} ms callback",
                    1.0 / period,
                    period * 1_000.0
                );
            }
            return format!("{base} | sampling guest FPS | {batches} batches/frame | {callback_ms:.1} ms callback");
        }
        if let Some(at) = seed_submitted_at {
            let age = now.saturating_duration_since(at);
            if age >= GUEST_STALL_AFTER {
                return format!(
                    "{base} | 0 guest FPS | last frame {:.1}s ago | {seed_batches} batches/frame",
                    age.as_secs_f64()
                );
            }
        }
        format!("{base} | waiting for guest frame timing | {seed_batches} batches/frame")
    }
}

#[cfg(test)]
mod guest_close_tests {
    use super::*;

    #[test]
    fn native_and_log_close_share_one_callback_after_pointer_cancel() {
        let mut app = ShellApp::new(ShellConfig {
            title: "fixture".into(),
            subtitle: String::new(),
            mode: ShellMode::CalculatorPreview,
        });
        let (events, seen) = std::sync::mpsc::channel();
        let pointer = events.clone();
        let when = Instant::now();
        app.surface_pointer = Some(Arc::new(move |sample| {
            assert_eq!(sample.phase, SurfacePointerPhase::Cancel);
            assert_eq!(sample.received_at, Some(when));
            pointer.send("cancel").unwrap();
        }));
        app.captured_pointer = Some(SurfacePointer {
            phase: SurfacePointerPhase::Down,
            x: 1.0,
            y: 1.0,
            received_at: None,
        });
        let mut close: Option<WindowCloseSink> = Some(Box::new(move || {
            events.send("close").unwrap();
        }));
        // Both event branches use this method. A second request is idempotent.
        app.request_guest_window_close(when, &mut close);
        app.request_guest_window_close(when, &mut close);
        assert!(close.is_none());
        assert_eq!(seen.try_iter().collect::<Vec<_>>(), ["cancel", "close"]);
    }
}

#[cfg(test)]
mod guest_title_tests {
    use super::*;
    use crate::scene::Draw;

    fn frame(sequence: u64, produced_at: Instant, batches: usize) -> GuestFrameUpdate {
        GuestFrameUpdate {
            scene: SceneNode::Surface {
                frame: Rect {
                    x: 0.0,
                    y: 0.0,
                    width: 720.0,
                    height: 405.0,
                },
                clear: [0.0, 0.0, 0.0, 1.0],
                draws: Arc::new(vec![
                    Draw {
                        vertices: Vec::new(),
                        texture: None,
                        resident: None,
                        additive: false,
                        sampler: None,
                    };
                    batches
                ]),
            },
            sequence,
            produced_at,
            callback_time: Duration::from_millis(7),
        }
    }

    #[test]
    fn mailbox_wakes_for_frame_published_before_winit_and_coalesces_until_redraw() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let mailbox = FrameMailbox::default();
        let now = Instant::now();
        mailbox.publish(frame(1, now, 1));
        mailbox.publish(frame(2, now, 1));

        let count = Arc::new(AtomicUsize::new(0));
        let wake_count = count.clone();
        let state = Arc::downgrade(&mailbox.state);
        mailbox.set_waker(move || {
            // Notify outside the lock, so event processing can immediately acquire it.
            assert!(state.upgrade().unwrap().try_lock().is_ok());
            wake_count.fetch_add(1, Ordering::SeqCst);
        });
        mailbox.publish(frame(3, now, 1));
        assert_eq!(count.load(Ordering::SeqCst), 1);
        assert!(mailbox.request_redraw_on_wake());
        mailbox.publish(frame(4, now, 1));
        assert_eq!(count.load(Ordering::SeqCst), 1);
        assert!(!mailbox.request_redraw_on_wake());
        assert_eq!(mailbox.take_for_redraw().unwrap().sequence, 4);
        assert!(mailbox.take_for_redraw().is_none());

        mailbox.publish(frame(5, now, 1));
        assert_eq!(count.load(Ordering::SeqCst), 2);
        assert!(mailbox.request_redraw_on_wake());
        assert_eq!(mailbox.take_for_redraw().unwrap().sequence, 5);
    }

    #[test]
    fn mailbox_os_redraw_and_stale_wake_cannot_drop_the_next_publication() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let mailbox = FrameMailbox::default();
        let now = Instant::now();
        let count = Arc::new(AtomicUsize::new(0));
        let wake_count = count.clone();
        mailbox.set_waker(move || {
            wake_count.fetch_add(1, Ordering::SeqCst);
        });

        mailbox.publish(frame(1, now, 1));
        assert_eq!(mailbox.take_for_redraw().unwrap().sequence, 1);
        mailbox.publish(frame(2, now, 1));
        assert_eq!(count.load(Ordering::SeqCst), 1);
        assert!(mailbox.request_redraw_on_wake());
        assert_eq!(mailbox.take_for_redraw().unwrap().sequence, 2);

        mailbox.publish(frame(3, now, 1));
        assert_eq!(mailbox.take_for_redraw().unwrap().sequence, 3);
        assert!(!mailbox.request_redraw_on_wake());
        mailbox.publish(frame(4, now, 1));
        assert_eq!(count.load(Ordering::SeqCst), 3);
        assert!(mailbox.request_redraw_on_wake());
        assert_eq!(mailbox.take_for_redraw().unwrap().sequence, 4);
    }

    #[test]
    fn additive_lines_keep_premultiplied_rgb_without_attenuating_destination() {
        let color = [220, 100, 40, 128];
        let normal = retained_vertex_color(color, false);
        let additive = retained_vertex_color(color, true);
        assert!(normal.r() < color[0] && normal.r() > 0);
        assert_eq!(additive.to_array()[..3], normal.to_array()[..3]);
        assert_eq!(normal.a(), 128);
        assert_eq!(additive.a(), 0);
        assert_eq!(
            retained_vertex_color([250, 50, 25, 0], true).to_array(),
            [0; 4]
        );
    }

    #[test]
    fn hidden_guest_status_never_initializes_host_status_polls() {
        let config = ShellConfig {
            title: "Hidden status test".into(),
            subtitle: String::new(),
            mode: ShellMode::GuestScene {
                hide_status: true,
                scene: frame(1, Instant::now(), 1).scene,
                on_action: Arc::new(Mutex::new(|_: &str| None)),
                on_text: None,
                missing_imports: Vec::new(),
                last_stub: None,
            },
        };
        let mut app = ShellApp::new(config);
        assert!(app.last_time_poll.is_none());
        assert!(app.last_battery_poll.is_none());
        assert!(app.last_link_poll.is_none());
        assert!(app.cached_time_str.is_empty());
        assert!(app.cached_link.is_none());
        let timing = app.refresh_host_status(true);
        assert!(timing.clock.is_none() && timing.battery.is_none() && timing.link.is_none());
        assert!(
            app.last_time_poll.is_none()
                && app.last_battery_poll.is_none()
                && app.last_link_poll.is_none()
        );
        assert!(ShellMode::CalculatorPreview.shows_status_bar());
        if let ShellMode::GuestScene { hide_status, .. } = &mut app.config.mode {
            *hide_status = false;
        }
        assert!(app.config.mode.shows_status_bar());
    }

    #[test]
    fn native_window_status_off_suppresses_host_polls_without_changing_guest_letterbox() {
        let mut app = ShellApp::with_window_preferences(
            ShellConfig {
                title: "Native preferences test".into(),
                subtitle: String::new(),
                mode: ShellMode::GuestScene {
                    hide_status: false,
                    scene: frame(1, Instant::now(), 1).scene,
                    on_action: Arc::new(Mutex::new(|_: &str| None)),
                    on_text: None,
                    missing_imports: Vec::new(),
                    last_stub: None,
                },
            },
            WindowPreferences {
                scale_percent: 150,
                status_bar: false,
                ..Default::default()
            },
        );
        assert!(app.config.mode.shows_status_bar());
        assert!(!app.shows_status_bar());
        assert!(app.cached_time_str.is_empty());
        assert!(app.cached_link.is_none());
        assert!(
            app.last_time_poll.is_none()
                && app.last_battery_poll.is_none()
                && app.last_link_poll.is_none()
        );
        assert_eq!(app.config.mode.dimensions(), (720., 405.));
        assert_eq!(
            app.window_preferences
                .scaled_size(app.config.mode.dimensions()),
            (1080., 607.5)
        );

        let egui = app.egui_ctx.clone();
        app.skip_boot = true;
        egui.begin_frame(egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1080., 800.),
            )),
            ..Default::default()
        });
        let timing = app.ui(&egui, true, &PointerEventTimes::default());
        let _ = egui.end_frame();
        let frame = app.phone_rect.unwrap();
        assert_eq!(
            (frame.width(), frame.height(), frame.min.y),
            (1080., 607.5, 96.25)
        );
        assert_eq!(app.config.mode.dimensions(), (720., 405.));
        assert!(
            timing.status_polls.clock.is_none()
                && timing.status_polls.battery.is_none()
                && timing.status_polls.link.is_none()
        );
    }

    #[test]
    fn guest_rate_uses_production_clock_and_counts_frames_skipped_by_mailbox() {
        let mut stats = GuestFrameStats::default();
        let start = Instant::now();
        assert!(stats.observe(&frame(10, start, 8)));
        let first = stats.caption("Game", start, None, 0);
        assert!(first.contains("sampling guest FPS") && first.contains("8 batches/frame"));
        let next = start + Duration::from_millis(100);
        assert!(stats.observe(&frame(14, next, 11)));
        let live = stats.caption("Game", next, None, 0);
        assert!(live.contains("40.0 guest FPS"));
        assert!(live.contains("25.0 ms/frame"));
        assert!(live.contains("11 batches/frame") && live.contains("7.0 ms callback"));
        assert!(!stats.observe(&frame(13, next, 4)));
        assert!(!stats.observe(&frame(15, start, 4)));
        assert_eq!(stats.caption("Game", next, None, 0), live);
    }

    #[test]
    fn stalled_guest_uses_age_and_never_advertises_stale_rate() {
        let mut stats = GuestFrameStats::default();
        let start = Instant::now();
        assert!(stats.observe(&frame(1, start, 9)));
        let next = start + Duration::from_millis(20);
        assert!(stats.observe(&frame(2, next, 12)));
        let stale = stats.caption("Game", next + Duration::from_millis(1200), None, 0);
        assert!(stale.contains("0 guest FPS") && stale.contains("1.2s ago"));
        assert!(stale.contains("12 batches/frame") && !stale.contains("ms/frame"));
        let seed_only = GuestFrameStats::default().caption(
            "Game",
            start + Duration::from_secs(2),
            Some(start),
            9,
        );
        assert!(seed_only.contains("0 guest FPS") && seed_only.contains("9 batches/frame"));
    }
}

pub fn run_shell(config: ShellConfig) -> Result<(), ShellError> {
    run_shell_with_frames(config, None)
}

pub fn run_shell_with_frames(
    config: ShellConfig,
    frames: Option<FrameMailbox>,
) -> Result<(), ShellError> {
    run_shell_with_input(config, frames, None)
}

pub fn run_shell_with_input(
    config: ShellConfig,
    frames: Option<FrameMailbox>,
    pointer: Option<SurfacePointerSink>,
) -> Result<(), ShellError> {
    run_shell_with_input_and_foreground(config, frames, pointer, None)
}

pub fn run_shell_with_input_and_foreground(
    config: ShellConfig,
    frames: Option<FrameMailbox>,
    pointer: Option<SurfacePointerSink>,
    foreground: Option<ForegroundSink>,
) -> Result<(), ShellError> {
    run_shell_with_guest_lifecycle(config, frames, pointer, foreground, None)
}

pub fn run_shell_with_guest_lifecycle(
    config: ShellConfig,
    frames: Option<FrameMailbox>,
    pointer: Option<SurfacePointerSink>,
    foreground: Option<ForegroundSink>,
    close: Option<WindowCloseSink>,
) -> Result<(), ShellError> {
    use winit::event::{Event, WindowEvent};
    use winit::event_loop::{ControlFlow, EventLoopBuilder};
    use winit::window::WindowBuilder;

    enum ShellEvent {
        GuestFrameReady,
        #[cfg(windows)]
        LogConsoleClosed,
    }
    let event_loop = EventLoopBuilder::<ShellEvent>::with_user_event()
        .build()
        .map_err(|e| ShellError::Window(e.to_string()))?;
    event_loop.set_control_flow(ControlFlow::Wait);
    let window_preferences = WindowPreferences::from_env();
    let mut dimensions = config.mode.dimensions();
    let (window_width, window_height) = window_preferences.scaled_size(dimensions);
    let (minimum_width, minimum_height) = window_preferences.minimum_size(dimensions);
    let base_title = format!("iComputer — {}", config.title);
    let window = WindowBuilder::new()
        .with_maximized(std::env::var_os("WINEGLASS_WINDOW_MAXIMIZED").is_some())
        .with_title(&base_title)
        .with_inner_size(winit::dpi::LogicalSize::new(window_width, window_height))
        .with_min_inner_size(winit::dpi::LogicalSize::new(minimum_width, minimum_height))
        .build(&event_loop)
        .map_err(|e| ShellError::Window(e.to_string()))?;
    // Leak the window so the wgpu surface can be 'static for the event loop.
    let window: &'static winit::window::Window = Box::leak(Box::new(window));
    if let Some(frames) = &frames {
        // Winit proxies are Send everywhere, but not Sync on Windows.
        let proxy = Mutex::new(event_loop.create_proxy());
        frames.set_waker(move || {
            let _ = proxy
                .lock()
                .unwrap()
                .send_event(ShellEvent::GuestFrameReady);
        });
    }

    // Only the live guest shell has a graceful-close hook. Never mount this
    // launcher-supplied signal on previews, startup-error, or other shells.
    #[cfg(windows)]
    let _log_close_waiter = close.as_ref().and_then(|_| {
        let proxy = event_loop.create_proxy();
        crate::log_close_event::subscribe_from_env(move || {
            let _ = proxy.send_event(ShellEvent::LogConsoleClosed);
        })
    });

    let mut app = ShellApp::with_window_preferences(config, window_preferences);
    app.surface_pointer = pointer;
    let mut gpu: Option<InnerGpu> = None;
    let mut pointer_event_times = PointerEventTimes::default();
    let mut egui_state: Option<egui_winit::State> = None;
    let mut reported_guest_present = false;
    let mut presented_native_frame = false;
    let mut foreground = foreground;
    let mut close = close;
    let trace_host_timing = std::env::var_os("WINEGLASS_HOST_FRAME_TRACE").is_some();
    let mut host_report_due = Instant::now();
    let mut seed_submitted_at = None;
    let mut guest_stats = GuestFrameStats::default();
    let mut frame_profiler = frames
        .as_ref()
        .and_then(|_| frame_profile::HostProfiler::from_env(Instant::now()));
    let mut title_update_due = Instant::now();
    let mut shown_title = base_title.clone();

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
                    let present = window_preferences.present_mode(&caps.present_modes);
                    if !window_preferences.vsync && present != wgpu::PresentMode::Immediate {
                        eprintln!("[wineglass:settings] this surface does not support VSync off; using FIFO");
                    }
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
                    eprintln!(
                        "[wineglass:graphics] surface present_mode={:?} max_frame_latency={} available={:?}",
                        config.present_mode, config.desired_maximum_frame_latency, caps.present_modes
                    );
                    let renderer = egui_wgpu::Renderer::new(&device, format, None, 1);
                    let device=Arc::new(device);
                    let queue=Arc::new(queue);
                    if let Some(frames) = &frames {
                        if std::env::var_os("WINEGLASS_EXPERIMENTAL_RESIDENT_PRESENT")
                            .is_some_and(|value|value=="1")
                        {
                            frames.set_present_gpu(Some(Arc::new(crate::resident_present::SharedPresentGpu::new(
                                device.clone(),queue.clone()
                            ))));
                        }
                    }
                    app.native_guest_textures = Default::default();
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
            Event::UserEvent(ShellEvent::GuestFrameReady) => {
                if frames.as_ref().is_some_and(FrameMailbox::request_redraw_on_wake) {
                    window.request_redraw();
                }
            }
            #[cfg(windows)]
            Event::UserEvent(ShellEvent::LogConsoleClosed) if !elwt.exiting() => {
                app.request_guest_window_close(Instant::now(), &mut close);
                elwt.exit();
            }
            Event::WindowEvent { event, .. } => {
                let received_at = Instant::now();
                let _consumed = if let Some(st) = egui_state.as_mut() {
                    let before = st.egui_input().events.len();
                    let out = st.on_window_event(window, &event);
                    if app.surface_pointer.is_some() {
                        pointer_event_times.append(before, &st.egui_input().events, received_at);
                    }
                    out.consumed
                } else {
                    false
                };
                match event {
                    WindowEvent::CloseRequested => {
                        app.request_guest_window_close(received_at, &mut close);
                        elwt.exit();
                    },
                    WindowEvent::Focused(false) => { app.cancel_surface_pointer(received_at); window.request_redraw(); },
                    WindowEvent::Focused(true) => {
                        if presented_native_frame && window.has_focus() {
                            if let Some(notify) = foreground.take() {
                                notify();
                            }
                        }
                        window.request_redraw();
                    }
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
                        // Consume the newest frame at the actual redraw, not
                        // when its wake is merely queued. This lets several
                        // publications coalesce while the GPU/OS is busy.
                        if let Some(frame) = frames.as_ref().and_then(FrameMailbox::take_for_redraw) {
                            if let ShellMode::GuestScene { scene, .. } = &mut app.config.mode {
                                if guest_stats.observe(&frame) {
                                    *scene = frame.scene;
                                }
                            }
                        }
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
                        if let Some(g) = gpu.as_mut() {
                            app.prepare_guest_sampler_textures(&g.device, &g.queue, &mut g.renderer);
                        }
                        let phase_start = trace_start(trace_host_timing);
                        let raw_input = egui_state
                            .as_mut()
                            .map(|st| st.take_egui_input(window))
                            .unwrap_or_default();
                        app.egui_ctx.begin_frame(raw_input);
                        let input_setup = trace_elapsed(phase_start);
                        let ui_timing = app.ui(&app.egui_ctx.clone(), trace_host_timing, &pointer_event_times);
                        pointer_event_times.clear();
                        let phase_start = trace_start(trace_host_timing);
                        if dimensions!=app.config.mode.dimensions(){
                            dimensions=app.config.mode.dimensions();
                            if let Some((width, height)) = window_preferences.size_after_guest_resize(
                                dimensions, window.is_maximized(), window.fullscreen().is_some(),
                            ) {
                                let (min_w, min_h) = window_preferences.minimum_size(dimensions);
                                window.set_min_inner_size(Some(winit::dpi::LogicalSize::new(min_w, min_h)));
                                let _ = window.request_inner_size(winit::dpi::LogicalSize::new(width, height));
                            }
                        }
                        let full_output = app.egui_ctx.end_frame();
                        let end_frame = trace_elapsed(phase_start);
                        let phase_start = trace_start(trace_host_timing);
                        let clipped = app
                            .egui_ctx
                            .tessellate(full_output.shapes, full_output.pixels_per_point);
                        let tessellate = trace_elapsed(phase_start);
                        if let Some(g) = gpu.as_mut() {
                            let phase_start = trace_start(trace_host_timing);
                            for (id, image_delta) in &full_output.textures_delta.set {
                                g.renderer
                                    .update_texture(&g.device, &g.queue, *id, image_delta);
                            }
                            for id in &full_output.textures_delta.free {
                                g.renderer.free_texture(id);
                            }
                            let textures = trace_elapsed(phase_start);
                            let phase_start = trace_start(trace_host_timing);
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
                            let buffers = trace_elapsed(phase_start);
                            let acquire_started = Instant::now();
                            let frame_result = g.surface.get_current_texture();
                            if let Some(profiler) = &mut frame_profiler {
                                profiler.acquired(acquire_started.elapsed());
                            }
                            let frame = match frame_result {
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
                            let acquired = trace_start(trace_host_timing);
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
                            let present_started = Instant::now();
                            g.queue.submit(std::iter::once(encoder.finish()));
                            frame.present();
                            if let Some(profiler) = &mut frame_profiler {
                                profiler.present_call(present_started.elapsed());
                            }
                            let presented = trace_start(trace_host_timing);
                            if let (Some(profiler), Some(sample)) =
                                (&mut frame_profiler, guest_stats.latest)
                            {
                                profiler.submitted(
                                    Instant::now(),
                                    sample.sequence,
                                    sample.produced_at,
                                );
                            }
                            presented_native_frame = true;
                            if window.has_focus() {
                                if let Some(notify) = foreground.take() {
                                    notify();
                                }
                            }
                            if trace_host_timing {
                                let after = Instant::now();
                                let redraw_ms = after.duration_since(now).as_secs_f64()*1000.0;
                                if after >= host_report_due && (dt > 0.1 || redraw_ms > 40.0) {
                                    let acquired = acquired.unwrap_or(after);
                                    let presented = presented.unwrap_or(after);
                                    eprintln!(
                                        concat!(
                                            "[wineglass:timing] host redraw={redraw_ms:.1} ms, interval={:.1} ms, acquire+submit={:.1} ms, texture updates={}; ",
                                            "ms: input_setup={:.1} input_ui={:.1} status={:.1} (clock={} battery={} link={}) ",
                                            "content={:.1} (pointer={:.1}) end_frame={:.1} tessellate={:.1} textures={:.1} buffers={:.1} ",
                                            "acquire={:.1} render_submit_present={:.1} after_present={:.1}; clipped_meshes={}"
                                        ),
                                        f64::from(dt) * 1000.0,
                                        millis(presented.duration_since(acquire_started)),
                                        full_output.textures_delta.set.len(),
                                        millis(input_setup),
                                        millis(ui_timing.input),
                                        millis(ui_timing.status),
                                        poll_millis(ui_timing.status_polls.clock),
                                        poll_millis(ui_timing.status_polls.battery),
                                        poll_millis(ui_timing.status_polls.link),
                                        millis(ui_timing.content),
                                        millis(ui_timing.pointer),
                                        millis(end_frame),
                                        millis(tessellate),
                                        millis(textures),
                                        millis(buffers),
                                        millis(acquired.duration_since(acquire_started)),
                                        millis(presented.duration_since(acquired)),
                                        millis(after.duration_since(presented)),
                                        clipped.len(),
                                        redraw_ms = redraw_ms,
                                    );
                                    host_report_due = after + std::time::Duration::from_secs(2);
                                }
                            }
                            if !reported_guest_present && app.shows_game_surface() {
                                eprintln!("[wineglass:graphics] native guest surface presented (frame={}x{}, window={w}x{h})", dimensions.0, dimensions.1);
                                reported_guest_present = true;
                                seed_submitted_at = Some(Instant::now());
                            }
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
            Event::LoopExiting => {
                if let Some(frames) = &frames {
                    frames.set_present_gpu(None);
                }
            }
            Event::AboutToWait => {
                if frames.is_some() {
                    let now = Instant::now();
                    if let Some(profiler) = &mut frame_profiler {
                        profiler.report_if_due(now);
                    }
                    if now >= title_update_due && app.shows_game_surface() {
                        let seed_batches = match &app.config.mode {
                            ShellMode::GuestScene { scene: SceneNode::Surface { draws, .. }, .. } => draws.len(),
                            _ => 0,
                        };
                        let title = guest_stats.caption(&base_title, now, seed_submitted_at, seed_batches);
                        if title != shown_title {
                            window.set_title(&title);
                            shown_title = title;
                        }
                        title_update_due = now + GUEST_TITLE_PERIOD;
                    }
                    // Frames provide their own wakes; only a low-frequency
                    // title update needs a timer (e.g. to report a stall).
                    let flow = if app.shows_game_surface() {
                        ControlFlow::WaitUntil(title_update_due)
                    } else {
                        ControlFlow::Wait
                    };
                    elwt.set_control_flow(flow);
                }
                if app.is_booting() {
                    window.request_redraw();
                }
            }
            _ => {}
        })
        .map_err(|e| ShellError::Window(e.to_string()))?;
    Ok(())
}
