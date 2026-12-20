//! Android host: activity lifecycle, Vulkan surface lifecycle, touch input and
//! the per-frame egui paint loop shared by the launcher and the guest view.
//!
//! There is no winit here. Android hands us the native window directly, so the
//! swapchain is created on `InitWindow`, resized on `WindowResized` and rebuilt
//! after a resume against the device that is already running. Android destroys
//! the window when the activity pauses and hands back a different one later;
//! the device, and every texture uploaded to it, must outlive that or the guest
//! comes back to a black screen.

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
    LowMemory,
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
    /// Whether the system keyboard is currently up, so it is only asked for on
    /// the edge where a guest view gains or loses focus.
    keyboard_shown: bool,
}

struct GuestView {
    shell: EmbeddedShell,
    session: GuestSession,
}

/// How long the event loop sleeps: a frame while a window exists, a slow tick
/// while backgrounded so the thread is not woken for nothing.
pub(crate) fn idle_timeout(has_surface: bool) -> Duration {
    Duration::from_millis(if has_surface { 16 } else { 250 })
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
    // Full screen before the first frame, so the surface is created at the
    // final size instead of resizing once the bars disappear.
    if let Err(error) = crate::display::enter_fullscreen(&app) {
        wlog!(log, "fullscreen failed: {error}");
    }
    // The launcher is a portrait UI, so it asks for portrait explicitly instead
    // of leaving the phone on whatever rotation the last guest requested.
    if let Err(error) = crate::display::set_orientation(
        &app,
        crate::launcher_ui::library::LaunchOrientation::Portrait,
    ) {
        wlog!(log, "launcher orientation failed: {error}");
    }
    // The panel's refresh rate is what a guest's display link and
    // `UIScreen.maximumFramesPerSecond` are built from, and the guest launch
    // path never sees the activity the query needs. Asked here, once, and
    // published where the guest state is built.
    let refresh_hz = crate::display::refresh_rate::publish(&app);
    wlog!(
        log,
        "display: {refresh_hz} Hz refresh rate published for the guest"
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
        keyboard_shown: false,
        app,
    };
    host.pump();
    wlog!(host.log, "activity finished");
}

impl Host {
    fn pump(&mut self) {
        while !self.destroyed {
            let mut work = Vec::new();
            // Nothing can be presented without a window, so stop waking 60
            // times a second while the app is in the background.
            let poll_timeout = idle_timeout(self.gpu.as_ref().is_some_and(|g| g.has_surface()));
            {
                let app = &self.app;
                app.poll_events(Some(poll_timeout), |event| {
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
                            MainEvent::LowMemory => work.push(Lifecycle::LowMemory),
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
            Lifecycle::WindowCreated => {
                self.create_surface();
                // The exclusion rects are pixels in the window's view, so they
                // can only be set once there is a window to set them on.
                self.apply_gesture_exclusions();
            }
            Lifecycle::WindowResized(width, height) => {
                if width > 0 && height > 0 {
                    if let Some(gpu) = self.gpu.as_mut() {
                        gpu.resize(width, height);
                    }
                    // A resize is a new view size, and the bands are centred on
                    // the view's height, so they are recomputed rather than left
                    // at the old window's geometry.
                    self.apply_gesture_exclusions();
                    self.dirty = true;
                }
            }
            Lifecycle::WindowDestroyed => self.drop_surface("window destroyed"),
            Lifecycle::Redraw => self.dirty = true,
            Lifecycle::Resume => {
                // The panel's rate is not constant: adaptive panels drop from
                // 120 Hz to 60 Hz with the content, so it is asked again here
                // rather than trusted from startup.
                let refresh_hz = crate::display::refresh_rate::publish(&self.app);
                wlog!(
                    self.log,
                    "display: {refresh_hz} Hz refresh rate published for the guest"
                );
                // The device outlives a pause, but its surface does not: without
                // one there is nothing to present to until the window is back.
                if self.gpu.as_ref().map_or(true, |gpu| !gpu.has_surface()) {
                    self.create_surface();
                }
                // A folder of IPAs the user picked is checked again on every
                // return, so new files appear without re-picking anything.
                if let Some(tree) = self.launcher.folder_to_check() {
                    if let Err(error) = crate::intent::scan_folder(&self.app, &tree) {
                        wlog!(self.log, "folder check could not start: {error}");
                    }
                }
                self.dirty = true;
            }
            Lifecycle::Pause => {
                wlog!(self.log, "activity paused");
                if let Some(gpu) = self.gpu.as_ref() {
                    gpu.trim();
                }
            }
            Lifecycle::LowMemory => {
                wlog!(self.log, "low memory signal, trimming gpu resources");
                if let Some(gpu) = self.gpu.as_ref() {
                    gpu.trim();
                }
            }
            Lifecycle::Destroy => {
                self.shutdown();
                self.destroyed = true;
            }
            Lifecycle::Input => self.read_input(),
        }
    }

    /// Hands the guest's edge gesture bands to the platform, from the settings
    /// the user saved in the launcher. Called when the window appears and on
    /// every resize: the rects are the window's pixels, so a new window size is
    /// new geometry. Nothing is logged when exclusion is off, because off is the
    /// default and a line per resize would be noise.
    fn apply_gesture_exclusions(&mut self) {
        let settings = crate::gestures::load_settings(&self.data.paths.files);
        let active = settings.is_active();
        match crate::display::apply_gesture_exclusions(&self.app, &settings) {
            Ok(count) => {
                if active {
                    wlog!(
                        self.log,
                        "{}: {count} exclusion rects set on the window",
                        settings.describe()
                    );
                }
            }
            Err(error) => wlog!(self.log, "gesture exclusion not applied: {error}"),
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
        let handle = window.ptr().as_ptr().cast::<std::ffi::c_void>();
        // Coming back from the background hands us a new window, not a new GPU:
        // the device and every texture on it survive, so only the swapchain is
        // rebuilt. See `Gpu::attach`.
        if let Some(gpu) = self.gpu.as_mut() {
            match gpu.attach(handle, width, height) {
                Ok(()) => {
                    wlog!(self.log, "vulkan surface reattached {width}x{height}");
                    self.dirty = true;
                    return;
                }
                Err(error) => wlog!(self.log, "vulkan surface failed, rebuilding: {error}"),
            }
        }
        match Gpu::new(handle, width, height) {
            Ok(gpu) => {
                wlog!(
                    self.log,
                    "vulkan surface ready {width}x{height} {:?}",
                    gpu.config.format
                );
                self.gpu = Some(gpu);
                if self.guest.is_some() {
                    // The guest shell's textures were on the old renderer.
                    self.leave_guest("renderer rebuilt");
                }
                // A new renderer means the icon textures it had uploaded are
                // gone, so let the launcher upload them again on the next frame.
                self.launcher.forget_textures();
                self.dirty = true;
            }
            Err(error) => wlog!(self.log, "vulkan surface failed: {error}"),
        }
    }

    fn drop_surface(&mut self, why: &str) {
        if let Some(gpu) = self.gpu.as_mut() {
            if gpu.release_window() {
                wlog!(self.log, "vulkan surface released ({why})");
            }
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
                // Releases the press without a click, so the widget under the
                // finger is not activated by the end of a scroll. The pointer
                // must stay alive: egui only routes wheel deltas to a scroll
                // area while the pointer is inside it, and a `PointerGone` here
                // would leave the whole drag scrolling nothing. egui refuses to
                // count this as a click because the finger has already moved
                // past its 6 point click distance.
                Effect::Cancel => self.pending.push(Event::PointerButton {
                    pos: at,
                    button: PointerButton::Primary,
                    pressed: false,
                    modifiers: Default::default(),
                }),
                // egui smooths any single wheel delta of 8 points or more over
                // several frames, and only repaints while its leftover is
                // pending. On a phone that leftover piles up between touch
                // events and lands in one jump, so the content appears to
                // teleport. Small deltas skip the smoothing entirely and track
                // the finger one to one.
                Effect::Scroll { dy } => {
                    for chunk in crate::touch::chunks(dy) {
                        self.pending.push(Event::MouseWheel {
                            unit: egui::MouseWheelUnit::Point,
                            delta: Vec2::new(0.0, chunk),
                            modifiers: Default::default(),
                        });
                    }
                }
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
        // The window can change size (orientation switch, cutout layout) without a
        // resize event reaching us in order; trust the live window over the
        // last event so the frame always fills the whole screen.
        if let (Some(window), Some(gpu)) = (self.app.native_window(), self.gpu.as_mut()) {
            let live = [window.width().max(1) as u32, window.height().max(1) as u32];
            if live != gpu.size() {
                wlog!(self.log, "surface size {:?} -> {live:?}", gpu.size());
                gpu.resize(live[0], live[1]);
            }
        }
        if self.gpu.as_ref().is_some_and(|gpu| gpu.is_lost()) {
            wlog!(self.log, "gpu device lost, rebuilding");
            self.gpu = None;
            // The guest's textures lived on the lost device and its shell
            // cannot re-upload them, so end the session cleanly.
            if self.guest.is_some() {
                self.leave_guest("gpu device lost");
            }
            self.create_surface();
        }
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
                Action::PickFolder => {
                    wlog!(self.log, "opening the system folder picker for IPA imports");
                    if let Err(error) = crate::intent::pick_folder(&self.app) {
                        wlog!(self.log, "folder import could not start: {error}");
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
        // The user can put the IME away (Done, the back gesture, focus loss)
        // without the guest ever resigning: the guest has no idea the platform
        // keyboard vanished. Taken before the guest branch so a dismissal that
        // races a guest shutdown is not left pending for the next session.
        let keyboard_dismissed = crate::intent::take_keyboard_dismissed();
        if let Some(guest) = self.guest.as_mut() {
            // Clearing guest focus here is what makes the next tap on a text
            // field a real focus change again. Leaving it set kept
            // `wants_keyboard` true, so `keyboard_shown` never differed and the
            // keyboard could not be shown a second time.
            if keyboard_dismissed {
                guest.session.clear_keyboard_focus();
                self.keyboard_shown = false;
                wlog!(
                    self.log,
                    "keyboard: put away by the user, guest focus cleared"
                );
            }
            // A guest text field that took focus owns the keyboard: show it
            // when focus arrives and take it away when the field lets go.
            let wanted = guest.session.wants_keyboard();
            if wanted != self.keyboard_shown {
                match crate::intent::set_keyboard(&self.app, wanted) {
                    Ok(()) => {
                        self.keyboard_shown = wanted;
                        wlog!(
                            self.log,
                            "keyboard: {} at the guest's request",
                            if wanted { "shown" } else { "hidden" }
                        );
                    }
                    Err(error) => wlog!(self.log, "keyboard: {error}"),
                }
            }
            for event in crate::intent::take_keyboard_events() {
                match event {
                    crate::intent::KeyboardEvent::Text(text) => guest.session.send_text(text),
                    crate::intent::KeyboardEvent::Reset => guest.session.reset_text(),
                }
            }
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
        let orientation = self.launcher.orientation_for(&bundle);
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
                // Only turn the phone once the guest is really starting, so a
                // failed launch leaves the launcher the way the user held it.
                match crate::display::set_orientation(&self.app, orientation) {
                    Ok(()) => wlog!(self.log, "orientation requested: {orientation:?}"),
                    Err(error) => wlog!(self.log, "orientation failed: {error}"),
                }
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
            if let Err(error) = crate::display::set_orientation(
                &self.app,
                crate::launcher_ui::library::LaunchOrientation::Portrait,
            ) {
                wlog!(self.log, "orientation reset failed: {error}");
            }
            // The guest owned the keyboard; the launcher does not want it.
            if self.keyboard_shown {
                if let Err(error) = crate::intent::set_keyboard(&self.app, false) {
                    wlog!(self.log, "keyboard: {error}");
                }
                self.keyboard_shown = false;
            }
        }
        self.launcher.reloaded();
        self.dirty = true;
    }

    fn shutdown(&mut self) {
        if let Some(mut guest) = self.guest.take() {
            guest.session.shutdown();
        }
        self.drop_surface("shutdown");
        // The activity is going away for good, so the device goes with it.
        self.gpu = None;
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

#[cfg(test)]
mod lifecycle_tests {
    use super::*;

    #[test]
    fn backgrounded_loop_sleeps_longer() {
        assert!(idle_timeout(false) > idle_timeout(true) * 4);
    }
}
