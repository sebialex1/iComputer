//! Android host: activity lifecycle, Vulkan surface lifecycle, touch input and
//! the per-frame egui paint loop shared by the launcher and the guest view.
//!
//! There is no winit here. Android hands us the native window directly, so the
//! swapchain is created on `InitWindow`, resized on `WindowResized`, dropped on
//! `TerminateWindow` and rebuilt after a resume. That covers rotation and
//! surface recreation without ever presenting a stale surface.

use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant};

use android_activity::input::{InputEvent, KeyAction, Keycode, MotionAction};
use android_activity::{AndroidApp, InputStatus, MainEvent, PollEvent};
use egui::{Event, PointerButton, Pos2, RawInput, Rect, Vec2};
use wineglass_graphics::{EmbeddedShell, FrameMailbox};

use crate::appdata::Data;
use crate::guest::{GuestExit, GuestSession, GuestStart};
use crate::launcher_ui::{Action, LauncherUi};
use crate::logfile::Log;
use crate::renderer::Gpu;
use crate::wlog;

/// Work decoded from an activity event, applied after polling so the app handle
/// is not borrowed twice.
enum Lifecycle {
    WindowCreated,
    WindowResized(u32, u32),
    WindowDestroyed,
    Redraw,
    Resume,
    Pause,
    Destroy,
    Input,
}

/// A finger both taps and scrolls, so the press is arbitrated before egui sees
/// it; see `touch.rs` for why egui's own drag-to-scroll cannot do this.
type TouchState = crate::touch::Gesture;

pub struct Host {
    app: AndroidApp,
    data: Data,
    log: Log,
    gpu: Option<Gpu>,
    pixels_per_point: f32,
    touch: TouchState,
    pending: Vec<Event>,
    launcher: LauncherUi,
    guest: Option<GuestView>,
    dirty: bool,
    destroyed: bool,
}

struct GuestView {
    shell: EmbeddedShell,
    session: GuestSession,
}

pub fn run(app: AndroidApp) {
    let wake = Arc::new(AtomicBool::new(false));
    let data = Data::new(&app, wake);
    let log = data.log.clone();
    wlog!(
        log,
        "wineglass android {} starting (sdk {}, files {})",
        env!("CARGO_PKG_VERSION"),
        AndroidApp::sdk_version(),
        data.paths.files.display()
    );
    let launcher = LauncherUi::new(data.clone());
    let mut host = Host {
        log,
        data,
        gpu: None,
        pixels_per_point: 1.0,
        touch: TouchState::default(),
        pending: Vec::new(),
        launcher,
        guest: None,
        dirty: true,
        destroyed: false,
        app,
    };
    host.pump();
    wlog!(host.log, "activity finished");
}

impl Host {
    fn pump(&mut self) {
        while !self.destroyed {
            let mut work = Vec::new();
            {
                let app = &self.app;
                app.poll_events(Some(Duration::from_millis(16)), |event| {
                    if let PollEvent::Main(event) = event {
                        match event {
                            MainEvent::InitWindow { .. } => work.push(Lifecycle::WindowCreated),
                            MainEvent::TerminateWindow { .. } => {
                                work.push(Lifecycle::WindowDestroyed)
                            }
                            MainEvent::WindowResized { .. } => {
                                let size = app
                                    .native_window()
                                    .map(|w| (w.width() as u32, w.height() as u32))
                                    .unwrap_or((0, 0));
                                work.push(Lifecycle::WindowResized(size.0, size.1));
                            }
                            MainEvent::RedrawNeeded { .. } => work.push(Lifecycle::Redraw),
                            MainEvent::Resume { .. } => work.push(Lifecycle::Resume),
                            MainEvent::Pause => work.push(Lifecycle::Pause),
                            MainEvent::Destroy => work.push(Lifecycle::Destroy),
                            MainEvent::InputAvailable => work.push(Lifecycle::Input),
                            _ => {}
                        }
                    }
                });
            }
            for item in work {
                self.handle(item);
            }
            // The guest produces frames on its own thread, so keep presenting
            // while one is running instead of waiting for an Android redraw.
            if self.guest.is_some() {
                self.dirty = true;
            }
            // The document picker answers asynchronously from a Java thread, so
            // the outcome is picked up here rather than at the call site.
            if let Some(outcome) = crate::intent::take_pick() {
                self.launcher.pick_finished(outcome);
                self.dirty = true;
            }
            if self.dirty {
                self.dirty = false;
                self.frame();
            }
        }
    }

    fn handle(&mut self, item: Lifecycle) {
        match item {
            Lifecycle::WindowCreated => self.create_surface(),
            Lifecycle::WindowResized(width, height) => {
                if width > 0 && height > 0 {
                    if let Some(gpu) = self.gpu.as_mut() {
                        gpu.resize(width, height);
                    }
                    self.dirty = true;
                }
            }
            Lifecycle::WindowDestroyed => self.drop_surface("window destroyed"),
            Lifecycle::Redraw => self.dirty = true,
            Lifecycle::Resume => {
                if self.gpu.is_none() {
                    self.create_surface();
                }
                self.dirty = true;
            }
            Lifecycle::Pause => wlog!(self.log, "activity paused"),
            Lifecycle::Destroy => {
                self.shutdown();
                self.destroyed = true;
            }
            Lifecycle::Input => self.read_input(),
        }
    }

    fn create_surface(&mut self) {
        let Some(window) = self.app.native_window() else {
            wlog!(self.log, "window created without a native window");
            return;
        };
        let width = window.width().max(1) as u32;
        let height = window.height().max(1) as u32;
        self.pixels_per_point = self.density();
        match Gpu::new(window.ptr().as_ptr().cast(), width, height) {
            Ok(gpu) => {
                wlog!(
                    self.log,
                    "vulkan surface ready {width}x{height} {:?}",
                    gpu.config.format
                );
                self.gpu = Some(gpu);
                self.dirty = true;
            }
            Err(error) => wlog!(self.log, "vulkan surface failed: {error}"),
        }
    }

    fn drop_surface(&mut self, why: &str) {
        if self.gpu.take().is_some() {
            wlog!(self.log, "vulkan surface released ({why})");
        }
    }

    fn density(&self) -> f32 {
        self.app
            .config()
            .density()
            .map(|dpi| dpi as f32 / 160.0)
            .unwrap_or(2.0)
            .clamp(0.75, 4.0)
    }

    fn read_input(&mut self) {
        let mut samples: Vec<(TouchPhase, (f32, f32))> = Vec::new();
        let mut back = false;
        {
            let Ok(mut events) = self.app.input_events_iter() else {
                return;
            };
            loop {
                let mut batch: Vec<(TouchPhase, (f32, f32))> = Vec::new();
                let mut pressed_back = false;
                let handled = events.next(|event| match event {
                    InputEvent::MotionEvent(motion) => {
                        let action = motion.action();
                        let index = motion.pointer_index();
                        let Some(pointer) = motion.pointers().find(|p| p.pointer_index() == index)
                        else {
                            return InputStatus::Unhandled;
                        };
                        let sample = (pointer.x(), pointer.y());
                        match action {
                            MotionAction::Down | MotionAction::PointerDown => {
                                batch.push((TouchPhase::Down, sample))
                            }
                            MotionAction::Move | MotionAction::HoverMove => {
                                batch.push((TouchPhase::Move, sample))
                            }
                            MotionAction::Up | MotionAction::PointerUp | MotionAction::Cancel => {
                                batch.push((TouchPhase::Up, sample))
                            }
                            _ => return InputStatus::Unhandled,
                        }
                        InputStatus::Handled
                    }
                    InputEvent::KeyEvent(key) => {
                        if key.key_code() == Keycode::Back && key.action() == KeyAction::Down {
                            pressed_back = true;
                            return InputStatus::Handled;
                        }
                        InputStatus::Unhandled
                    }
                    _ => InputStatus::Unhandled,
                });
                samples.append(&mut batch);
                back |= pressed_back;
                if !handled {
                    break;
                }
            }
        }
        for (phase, (x, y)) in samples {
            self.apply_touch(phase, x, y);
        }
        if back {
            self.go_back();
        }
    }

    fn apply_touch(&mut self, phase: TouchPhase, x: f32, y: f32) {
        use crate::touch::{Effect, Sample};

        let scale = self.pixels_per_point;
        let at = Pos2::new(x / scale, y / scale);
        // Always report the position first: egui routes wheel deltas to whatever
        // sits under the pointer.
        self.pending.push(Event::PointerMoved(at));
        let sample = match phase {
            TouchPhase::Down => Sample::Down(at.x, at.y),
            TouchPhase::Move => Sample::Move(at.x, at.y),
            TouchPhase::Up => Sample::Up(at.x, at.y),
        };
        for effect in self.touch.feed(sample).into_iter().flatten() {
            match effect {
                Effect::Press => self.pending.push(Event::PointerButton {
                    pos: at,
                    button: PointerButton::Primary,
                    pressed: true,
                    modifiers: Default::default(),
                }),
                Effect::Release => self.pending.push(Event::PointerButton {
                    pos: at,
                    button: PointerButton::Primary,
                    pressed: false,
                    modifiers: Default::default(),
                }),
                // Drops the press without a click, so the widget under the
                // finger is not activated by the end of a scroll.
                Effect::Cancel => self.pending.push(Event::PointerGone),
                Effect::Scroll { dy } => self.pending.push(Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: Vec2::new(0.0, dy),
                    modifiers: Default::default(),
                }),
            }
        }
        self.dirty = true;
    }

    fn go_back(&mut self) {
        if self.guest.is_some() {
            self.leave_guest("back gesture");
        } else {
            wlog!(self.log, "back pressed in launcher");
        }
    }

    fn frame(&mut self) {
        let Some(gpu) = self.gpu.as_mut() else {
            return;
        };
        let size = gpu.size();
        if size[0] == 0 || size[1] == 0 {
            return;
        }
        let ppp = self.pixels_per_point;
        let events = std::mem::take(&mut self.pending);
        // egui reads the device pixel ratio from the viewport, not from the raw
        // input, so a 3x phone screen still lays out in density-independent
        // points instead of rendering everything at one third size.
        let mut viewports = egui::ViewportIdMap::default();
        viewports.insert(
            egui::ViewportId::ROOT,
            egui::ViewportInfo {
                native_pixels_per_point: Some(ppp),
                monitor_size: Some(Vec2::new(size[0] as f32 / ppp, size[1] as f32 / ppp)),
                ..Default::default()
            },
        );
        let raw = RawInput {
            screen_rect: Some(Rect::from_min_size(
                Pos2::ZERO,
                Vec2::new(size[0] as f32 / ppp, size[1] as f32 / ppp),
            )),
            events,
            time: Some(unix_seconds()),
            viewports,
            ..Default::default()
        };
        let started = Instant::now();
        let (ctx, output, action) = if self.guest.is_some() {
            let painted = {
                let guest = self.guest.as_mut().expect("guest present");
                let (device, queue, renderer) = gpu.parts();
                guest.shell.frame(raw, device, queue, renderer)
            };
            (painted.0, painted.1, None)
        } else {
            self.launcher.frame(raw, size, ppp)
        };
        // egui asks for another frame when an animation or transition is
        // running; without this the liquid-glass motion would freeze between
        // touches.
        let repaint = output
            .viewport_output
            .values()
            .any(|viewport| viewport.repaint_delay.is_zero());
        if let Err(error) = gpu.paint(&ctx, output) {
            wlog!(self.log, "present failed: {error}");
        }
        if let Some(action) = action {
            match action {
                Action::Launch(bundle) => self.enter_guest(bundle),
                Action::ImportIpa => {
                    wlog!(self.log, "opening the system document picker for an IPA");
                    if let Err(error) = crate::intent::pick_ipa(&self.app) {
                        wlog!(self.log, "import could not start: {error}");
                        self.launcher
                            .pick_finished(crate::intent::PickOutcome::Failed(error));
                    }
                }
                Action::CopyText(text) => {
                    let bytes = text.len();
                    match crate::intent::copy_text(&self.app, &text) {
                        Ok(()) => {
                            wlog!(self.log, "copied {bytes} bytes of text to the clipboard")
                        }
                        Err(error) => wlog!(self.log, "clipboard copy failed: {error}"),
                    }
                }
                Action::ShareText(text) => {
                    let bytes = text.len();
                    match crate::intent::share_text(&self.app, &text) {
                        Ok(()) => wlog!(self.log, "share sheet requested with {bytes} bytes"),
                        Err(error) => wlog!(self.log, "share sheet failed: {error}"),
                    }
                }
            }
        }
        if let Some(guest) = self.guest.as_mut() {
            if let Some(exit) = guest.session.poll() {
                let reason = match exit {
                    GuestExit::Closed => "guest closed".to_string(),
                    GuestExit::Failed(error) => error,
                };
                self.leave_guest(&reason);
            }
        }
        if repaint {
            self.dirty = true;
        }
        let elapsed = started.elapsed();
        if elapsed > Duration::from_millis(40) {
            wlog!(self.log, "slow frame {elapsed:?}");
        }
    }

    fn enter_guest(&mut self, bundle: std::path::PathBuf) {
        let name = bundle
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "app".into());
        wlog!(self.log, "launching {name} ({})", bundle.display());
        let frames = FrameMailbox::default();
        match GuestSession::start(
            GuestStart {
                bundle,
                name: name.clone(),
            },
            frames.clone(),
            &self.data,
        ) {
            Ok((session, config)) => {
                let mut shell = EmbeddedShell::new(config);
                shell.set_frames(frames);
                if let Some(sink) = session.pointer_sink() {
                    shell.set_pointer(sink);
                }
                self.guest = Some(GuestView { shell, session });
                self.dirty = true;
            }
            Err(error) => {
                wlog!(self.log, "launch failed: {error}");
                let reason = launch_failure_reason(&error);
                self.launcher
                    .failed(format!("Could not launch {name}: {reason}"));
                self.dirty = true;
            }
        }
    }

    fn leave_guest(&mut self, why: &str) {
        if let Some(mut guest) = self.guest.take() {
            wlog!(self.log, "leaving guest ({why})");
            guest.session.shutdown();
        }
        self.launcher.reloaded();
        self.dirty = true;
    }

    fn shutdown(&mut self) {
        if let Some(mut guest) = self.guest.take() {
            guest.session.shutdown();
        }
        self.drop_surface("shutdown");
    }
}

enum TouchPhase {
    Down,
    Move,
    Up,
}

fn unix_seconds() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

/// Turns a bundle error into one sentence a player can act on.
///
/// The underlying errors are precise but long, and the most common one is a
/// truncated or corrupt IPA, where "re-download the file" is the only advice
/// that helps.
fn launch_failure_reason(error: &str) -> String {
    let lower = error.to_ascii_lowercase();
    if lower.contains("deflate")
        || lower.contains("crc")
        || lower.contains("zip")
        || lower.contains("invalid ipa")
        || lower.contains("not a readable ipa")
    {
        return "the IPA is damaged, so its files cannot be read. Download a fresh copy and import it again.".into();
    }
    if lower.contains("expected exactly one app") {
        return "the IPA holds more than one app.".into();
    }
    // Keep the last clause of chained context: it names the actual failure.
    error.rsplit(": ").next().unwrap_or(error).to_string()
}
