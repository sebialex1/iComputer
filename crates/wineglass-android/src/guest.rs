//! Guest session: loads an imported bundle and runs the Wineglass interpreter
//! on a worker thread while the UI thread keeps presenting frames.
//!
//! The Android build runs the same loader, framework stubs and interpreter as
//! the desktop runtime. The only Android-specific parts are where the guest's
//! display and touch callbacks come from: this module forwards them through the
//! same shell sinks the desktop window uses.
//!
//! Startup follows `wineglass-cli`'s `run` sequence step for step: bundle
//! validation, Mach-O parse, built-in + framework stubs, load plan, mapping,
//! `__objc_classlist` indexing, static initializers, the bounded `main` run,
//! then the same 60 Hz display-callback warmup before the first scene is
//! handed to the shell. Execution is interpreter-only: Android forbids running
//! code from app data, so nothing here maps guest code as executable or JITs it.

use std::collections::BTreeMap;
use std::fs;
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{bail, ensure, Context, Result};
use wineglass_frameworks::{
    AppContainer, AudioBridge, DisplayProfile, FrameworkState, GuestTouch, GuestTouchPhase,
};
use wineglass_graphics::{
    FrameMailbox, GuestFrameUpdate, SceneNode, ShellConfig, ShellMode, SurfacePointer,
    SurfacePointerPhase, SurfacePointerSink,
};

use crate::appdata::Data;
use crate::logfile::Log;
use crate::wlog;

/// Interactive startup budget, identical to the CLI's bundled `run` case.
const MAX_INTERACTIVE_STARTUP_STEPS: u64 = 500_000_000;
/// Entries shown in the ranked missing-API log summary.
const MISSING_API_TOP_N: usize = 20;
/// Budget for a bare Mach-O binary (no bundle), as in the CLI.
const RAW_BINARY_STARTUP_STEPS: u64 = 10_000_000;
/// The CLI samples a few display ticks before it takes the first scene.
const WARMUP_TICKS: u32 = 4;
/// Per-callback ceilings copied from the CLI's interactive path.
const WARMUP_CALLBACK_STEPS: u64 = 12_000_000;
const DISPLAY_CALLBACK_STEPS: u64 = 192_000_000;
const TOUCH_CALLBACK_STEPS: u64 = 12_000_000;
/// One keyboard edit is at most a short string operation in the guest.
const TEXT_CALLBACK_STEPS: u64 = 4_000_000;
const ACTIVATION_CALLBACK_STEPS: u64 = 12_000_000;
const CONTAINER_LIMIT: u64 = 512 * 1024 * 1024;

pub struct GuestStart {
    pub bundle: PathBuf,
    pub name: String,
}

pub struct GuestSession {
    commands: Sender<Command>,
    done: Arc<Mutex<Option<GuestExit>>>,
    pointer: Option<SurfacePointerSink>,
    log: Log,
    /// Shared with the worker so the host can see when a view asks for the
    /// keyboard without touching guest memory.
    framework: Arc<Mutex<FrameworkState>>,
}

pub enum GuestExit {
    Closed,
    Failed(String),
}

enum Command {
    Touch(SurfacePointer),
    /// The full text of the focused field, straight from the input method.
    Text(String),
    /// A new keyboard session started with an empty field: the diff baseline
    /// must be forgotten without owing the guest any edit.
    TextReset,
    Shutdown,
}

impl GuestSession {
    /// Starts the guest worker. Returns the shell configuration describing the
    /// live guest surface, plus the session handle.
    pub fn start(
        start: GuestStart,
        frames: FrameMailbox,
        data: &Data,
    ) -> Result<(Self, ShellConfig), String> {
        let log = data.log.clone();
        match Self::launch(start, frames, data) {
            Ok(value) => Ok(value),
            Err(error) => {
                wlog!(log, "guest start failed: {error}");
                Err(error)
            }
        }
    }

    fn launch(
        start: GuestStart,
        frames: FrameMailbox,
        data: &Data,
    ) -> Result<(Self, ShellConfig), String> {
        let log = data.log.clone();
        wlog!(
            log,
            "guest startup: {} from {}",
            start.name,
            start.bundle.display()
        );
        let started = Instant::now();

        // 1. Bundle: validate Info.plist, executable and embedded libraries.
        let (bytes, container) = load_bundle(&start.bundle, data)
            .map_err(|error| format!("bundle {}: {error:#}", start.bundle.display()))?;
        let bundled = container.is_some();
        // 2. Mach-O parse (same entry point as the CLI).
        let macho = wineglass_macho::parse(&bytes)
            .map_err(|error| format!("Mach-O parse failed: {error}"))?;
        wlog!(
            log,
            "guest image: {} segments, {} imports, {} linked libraries",
            macho.segments.len(),
            macho.imports.len(),
            macho.libraries.len()
        );

        let landscape = container.as_ref().is_some_and(|c| c.landscape);
        let hidden = container.as_ref().is_some_and(|c| c.hidden);
        let fw_state = Arc::new(Mutex::new(FrameworkState::new()));
        wineglass_frameworks::reset_session_module_state();
        {
            let mut state = fw_state.lock().unwrap();
            state.landscape = landscape;
            state.display_profile = DisplayProfile::default();
            state.display_density = 1;
            state.container = container;
            state.offline = false;
        }

        // 3. Stubs: built-ins, framework bridge, then guest audio (disabled
        //    unless a host output provider is available).
        let mut stubs = wineglass_runtime::StubRegistry::with_builtins();
        // Public internet through the same mediated path the desktop shell
        // builds: bounded DNS, public-route TCP and the HTTPS policy, open to
        // any eligible public host for this session. Without this the built-in
        // registry answers DNS offline and denies every dial.
        {
            use wineglass_host::net::{
                bounded_dns::BoundedDns, public_access::PublicNetwork, public_route, BoundedTcp,
                TcpAccess,
            };
            let policy = std::sync::Arc::new(PublicNetwork::all_public());
            let allow_name = policy.clone();
            let resolver = BoundedDns::public_only(
                move |name, port| allow_name.allows_host(name, port),
                public_route::authorize,
            );
            let addrinfo_policy = policy.clone();
            stubs.install_guest_addrinfo_with_observer(resolver, move |name, address| {
                addrinfo_policy.remember_at(name, address, Instant::now());
            });
            let tcp_policy = policy.clone();
            let transport = BoundedTcp::with_route_check(TcpAccess::PublicOnly, move |address| {
                tcp_policy.permits_at(address, Instant::now()) && public_route::authorize(address)
            });
            wineglass_runtime::stubs::install_guest_tcp(&mut stubs, transport);
            fw_state
                .lock()
                .unwrap()
                .set_public_https_policy(move |name, port| policy.allows_host(name, port));
        }
        wlog!(
            log,
            "guest network: bounded DNS, leased public TCP and HTTPS policy installed"
        );
        wineglass_frameworks::install_framework_stubs(&mut stubs, fw_state.clone());
        let audio = AudioBridge::new(crate::audio::host_output_available());
        wlog!(log, "guest audio enabled: {}", audio.enabled());
        wineglass_frameworks::install_guest_audio(&mut stubs, &fw_state, audio.clone());

        // 4. Load plan and mapping.
        let plan = wineglass_loader::build_plan(&macho, &stubs)
            .map_err(|error| format!("load plan failed: {error}"))?;
        if !plan.missing_imports.is_empty() {
            wlog!(
                log,
                "guest has {} unresolved imports (bound to failing stubs): {:?}",
                plan.missing_imports.len(),
                plan.missing_imports.iter().collect::<Vec<_>>()
            );
        }
        // Universal auto-stub: every unresolved function import returns 0/nil/NO
        // instead of aborting with UnknownImport; hits are deduped and ranked.
        let missing_api = wineglass_objc::missing::SharedMissingApi::new();
        for name in &plan.missing_imports {
            // Data symbols (e.g. _OBJC_CLASS_$_X) are not callable functions.
            if name.contains('$') || stubs.has_handler(name) {
                continue;
            }
            let shared = missing_api.clone();
            let log_first = log.clone();
            stubs.register(
                name,
                wineglass_runtime::stub_handler(move |a, _mem, _out| {
                    let first = shared.with(|l| {
                        l.record(
                            wineglass_objc::missing::MissingKind::Import,
                            a.name,
                            a.on_main_thread,
                            None,
                            a.call_site,
                        )
                    });
                    if first {
                        wlog!(
                            log_first,
                            "missing API auto-stubbed (returns 0): {} main={} site=0x{:x}",
                            a.name,
                            a.on_main_thread,
                            a.call_site
                        );
                    }
                    wineglass_runtime::stubs::StubOutcome::Return(wineglass_objc::missing::SAFE_DEFAULT)
                }),
            );
        }
        let mut machine = wineglass_loader::load(&macho, &bytes, stubs)
            .map_err(|error| format!("mapping guest image failed: {error}"))?;
        for section in macho
            .sections
            .iter()
            .filter(|s| s.name == "__objc_classlist")
        {
            fw_state
                .lock()
                .unwrap()
                .index_classes(&machine.memory, section.addr, section.size);
        }
        machine.trace = false;

        // 5. Static initializers, then the bounded guest entry-point run.
        let (limit, includes_initializers) = if bundled {
            (MAX_INTERACTIVE_STARTUP_STEPS, true)
        } else {
            (RAW_BINARY_STARTUP_STEPS, false)
        };
        let remaining = if includes_initializers {
            limit.saturating_sub(machine.steps)
        } else {
            limit
        };
        wlog!(
            log,
            "guest startup budget: {remaining} steps (initializers: {includes_initializers})"
        );
        let outcome =
            wineglass_loader::initialize(&macho, &mut machine).and_then(|_| machine.run(remaining));
        wlog!(log, "{}", missing_api.summary(MISSING_API_TOP_N));
        match &outcome {
            Ok(run) => wlog!(
                log,
                "guest entry returned code={} steps={} missing={}",
                run.exit_code,
                run.steps,
                run.missing_imports.len()
            ),
            Err(error) => wlog!(
                log,
                "guest execution blocked: {error} ({} steps, pc=0x{:x})",
                machine.steps,
                machine.cpu.pc
            ),
        }
        let outcome = match outcome {
            Ok(run) => run,
            Err(error) => {
                return Err(format!(
                    "guest execution failed: {error} ({} steps, pc=0x{:x})",
                    machine.steps, machine.cpu.pc
                ));
            }
        };
        if bundled && fw_state.lock().unwrap().app_launched {
            if fw_state.lock().unwrap().key_window.is_none() {
                return Err(
                    "launch blocker: UIApplicationMain returned without a key UIWindow".into(),
                );
            }
        }

        // 6. Same activation bookkeeping as the CLI: the window the guest
        //    launched with becomes the target for applicationDidBecomeActive.
        let activation_window = {
            let mut state = fw_state.lock().unwrap();
            if state.observe_uikit_launch_return(&mut machine.memory) {
                state.key_window
            } else {
                None
            }
        };

        // 7. Warmup: the CLI drives a few 60 Hz display callbacks before it
        //    takes the first scene, so a guest that draws on its first tick
        //    still has something to present.
        let mut display_time = 0.0;
        if fw_state.lock().unwrap().has_active_display_links() {
            for tick in 1..=WARMUP_TICKS {
                let time = f64::from(tick) / 60.0;
                display_time = time;
                let callbacks = fw_state.lock().unwrap().next_display_callbacks(time);
                for callback in callbacks {
                    let args = [callback.target, callback.selector, callback.sender];
                    if let Err(error) =
                        machine.call_guest(callback.imp, &args, &[], WARMUP_CALLBACK_STEPS)
                    {
                        return Err(format!(
                            "launch blocker: guest display callback failed: {error} ({} steps, pc=0x{:x})",
                            machine.steps, machine.cpu.pc
                        ));
                    }
                }
                if fw_state.lock().unwrap().guest_draw_batches() > 0 {
                    break;
                }
            }
        }

        // 8. First scene for the shell.
        fw_state.lock().unwrap().prepare_scene_layout();
        let (initial_scene, initial_actions) = fw_state
            .lock()
            .unwrap()
            .to_scene_and_actions()
            .ok_or_else(|| {
                "launch blocker: guest did not build a live UIKit scene (no UIWindow)".to_string()
            })?;
        wlog!(
            log,
            "guest UI ready: {} interactive actions, startup {:.0} ms",
            initial_actions.len(),
            started.elapsed().as_secs_f64() * 1000.0
        );

        // The mailbox is only driven when the first scene is a real surface
        // with draw batches, exactly like the CLI's live loop.
        let mut last_draws = match &initial_scene {
            SceneNode::Surface { draws, .. } => Some(draws.clone()),
            _ => None,
        };
        let mailbox = last_draws.is_some().then(|| frames.clone());

        // 9. Live loop on a worker thread, as in the CLI. The machine and the
        //    framework state are not Send-shared elsewhere; all guest calls
        //    happen on this one thread.
        let (commands, command_rx) = mpsc::channel::<Command>();
        let done = Arc::new(Mutex::new(None::<GuestExit>));
        let worker_done = done.clone();
        let worker_fw = fw_state.clone();
        let worker_mailbox = mailbox.clone();
        let worker_log = log.clone();
        let worker_audio = audio.clone();
        let missing_imports = outcome.missing_imports.clone();
        let last_stub = outcome
            .stub_log
            .last()
            .map(|call| format!("{} call_site=0x{:x}", call.name, call.call_site));
        std::thread::Builder::new()
            .name("wineglass-guest".into())
            .spawn(move || {
                let exit = run_live(
                    &worker_log,
                    &worker_fw,
                    &mut machine,
                    worker_mailbox,
                    &command_rx,
                    activation_window,
                    display_time,
                    last_draws.take(),
                    worker_audio,
                );
                if let GuestExit::Failed(error) = &exit {
                    wlog!(worker_log, "guest worker stopped: {error}");
                }
                if let Ok(mut slot) = worker_done.lock() {
                    *slot = Some(exit);
                }
            })
            .map_err(|error| format!("cannot spawn guest worker: {error}"))?;

        // The pointer sink only exists when the guest publishes frames, which
        // mirrors the CLI's `frames.as_ref().map(...)` gate.
        let pointer: Option<SurfacePointerSink> = mailbox.as_ref().map(|_| {
            let commands = commands.clone();
            let sink: SurfacePointerSink = Arc::new(move |pointer| {
                let _ = commands.send(Command::Touch(pointer));
            });
            sink
        });

        let config = ShellConfig {
            title: start.name,
            subtitle: "live UIKit guest".to_string(),
            mode: ShellMode::GuestScene {
                hide_status: hidden,
                scene: initial_scene,
                on_action: Arc::new(Mutex::new(|_id: &str| None)),
                on_text: None,
                missing_imports,
                last_stub,
            },
        };
        Ok((
            Self {
                commands,
                done,
                pointer,
                log,
                framework: fw_state,
            },
            config,
        ))
    }

    pub fn pointer_sink(&self) -> Option<SurfacePointerSink> {
        self.pointer.clone()
    }

    /// Whether the guest is waiting for typed text, so the host should show the
    /// on-screen keyboard.
    pub fn wants_keyboard(&self) -> bool {
        self.framework
            .lock()
            .map(|state| state.wants_keyboard())
            .unwrap_or(false)
    }

    /// Hands text from the platform input method to the guest worker.
    pub fn send_text(&self, text: String) {
        let _ = self.commands.send(Command::Text(text));
    }

    /// Starts a fresh keyboard session: the platform field is empty, so the
    /// guest-side diff baseline is dropped without sending edits.
    pub fn reset_text(&self) {
        let _ = self.commands.send(Command::TextReset);
    }

    /// Drops the guest's keyboard focus.
    ///
    /// Called from the platform thread when the user puts the IME away, which
    /// the guest never hears about. The framework state is shared, so this is a
    /// direct lock rather than a worker command: the very next frame must see
    /// `wants_keyboard` false instead of asking Java to show the keyboard again.
    pub fn clear_keyboard_focus(&self) {
        if let Ok(mut state) = self.framework.lock() {
            state.clear_keyboard_focus();
        }
    }

    /// Polls the worker. `Some` means the guest finished and the host should
    /// return to the launcher.
    pub fn poll(&mut self) -> Option<GuestExit> {
        self.done.lock().ok().and_then(|mut slot| slot.take())
    }

    pub fn shutdown(&mut self) {
        if self.done.lock().map(|slot| slot.is_none()).unwrap_or(false) {
            wlog!(self.log, "guest shutdown requested");
        }
        let _ = self.commands.send(Command::Shutdown);
    }
}

/// The live guest loop: 60 Hz display callbacks, frame publication and touch
/// delivery, on the worker thread that owns the machine.
#[allow(clippy::too_many_arguments)]
fn run_live(
    log: &Log,
    fw: &Arc<Mutex<FrameworkState>>,
    machine: &mut wineglass_runtime::Machine,
    mailbox: Option<FrameMailbox>,
    commands: &std::sync::mpsc::Receiver<Command>,
    activation_window: Option<u64>,
    display_time: f64,
    mut last_draws: Option<Arc<Vec<wineglass_graphics::scene::Draw>>>,
    audio: wineglass_frameworks::AudioBridge,
) -> GuestExit {
    let epoch = Instant::now();
    let tick_enabled = mailbox.is_some();
    let mut frame_sequence = 0u64;
    // The CLI refills guest audio on every pass of its live loop; the Android
    // loop needs the same pump, otherwise the host sink opens, the guest's
    // render callback is never asked for samples, and playback is silent.
    let mut audio_ok = audio.enabled();
    if audio_ok {
        wlog!(log, "guest audio: render pump running");
    }
    // Playback holes are invisible in a log unless the ring's own underrun
    // count is reported, so surface it when it grows, at most every few seconds.
    let mut audio_underruns = 0u64;
    let mut audio_report = Instant::now();
    let mut last_slow_callback_log: Option<Instant> = None;

    // The Android surface is already up when the guest starts, so this is the
    // platform's equivalent of the CLI's first focused-and-presented window.
    if let Some(expected_window) = activation_window {
        let call = fw
            .lock()
            .unwrap()
            .prepare_application_did_become_active(expected_window, true);
        if let Some(call) = call {
            match machine.call_guest_callback(call.imp, &call.args, &[], ACTIVATION_CALLBACK_STEPS)
            {
                Ok(_) => wlog!(log, "guest applicationDidBecomeActive returned"),
                Err(error) => wlog!(log, "guest foreground activation failed: {error}"),
            }
        }
    }

    loop {
        if audio_ok {
            audio_ok = refill_guest_audio(log, &audio, machine);
            let underruns = audio.metrics().transport_underrun_frames;
            if underruns > audio_underruns && audio_report.elapsed() >= Duration::from_secs(4) {
                wlog!(
                    log,
                    "guest audio: output underran {} more frame(s)",
                    underruns - audio_underruns
                );
                audio_underruns = underruns;
                audio_report = Instant::now();
            }
        }
        if tick_enabled {
            let time = display_time + epoch.elapsed().as_secs_f64();
            let callbacks = fw.lock().unwrap().next_display_callbacks(time);
            let needs_frame = !callbacks.is_empty();
            let callback_started = Instant::now();
            for callback in callbacks {
                let args = [callback.target, callback.selector, callback.sender];
                if let Err(error) =
                    machine.call_guest_callback(callback.imp, &args, &[], DISPLAY_CALLBACK_STEPS)
                {
                    return GuestExit::Failed(format!(
                        "guest display callback failed: {error} ({} steps, pc=0x{:x})",
                        machine.steps, machine.cpu.pc
                    ));
                }
            }
            if needs_frame {
                let elapsed = callback_started.elapsed();
                let next = fw.lock().unwrap().to_scene_and_actions();
                if let Some((frame @ SceneNode::Surface { .. }, _)) = next {
                    if let SceneNode::Surface { draws, .. } = &frame {
                        if !last_draws
                            .as_ref()
                            .is_some_and(|last| Arc::ptr_eq(last, draws))
                        {
                            last_draws = Some(draws.clone());
                            frame_sequence = frame_sequence.saturating_add(1);
                            if let Some(mailbox) = &mailbox {
                                mailbox.publish(GuestFrameUpdate {
                                    scene: frame,
                                    sequence: frame_sequence,
                                    produced_at: Instant::now(),
                                    callback_time: elapsed,
                                });
                            }
                        }
                    }
                }
                if elapsed > Duration::from_millis(40)
                    && last_slow_callback_log
                        .is_none_or(|last| last.elapsed() >= Duration::from_secs(2))
                {
                    wlog!(
                        log,
                        "slow guest display callback {:.1} ms",
                        elapsed.as_secs_f64() * 1000.0
                    );
                    last_slow_callback_log = Some(Instant::now());
                }
            }
        }

        let display_wait = if tick_enabled {
            let now = display_time + epoch.elapsed().as_secs_f64();
            fw.lock()
                .unwrap()
                .next_display_deadline(now)
                .map(|deadline| Duration::from_secs_f64((deadline - now).max(0.0)))
        } else {
            None
        };

        // Take the first command (waiting for the next display deadline), then
        // everything already queued, so a slow guest frame never makes input
        // wait one frame per queued event.
        let mut batch: Vec<Command> = Vec::new();
        match commands.recv_timeout(display_wait.unwrap_or(Duration::from_secs(3600))) {
            Ok(command) => batch.push(command),
            Err(RecvTimeoutError::Disconnected) => return GuestExit::Closed,
            Err(RecvTimeoutError::Timeout) => {}
        }
        while let Ok(command) = commands.try_recv() {
            batch.push(command);
        }
        // Coalesce runs of Move samples to the newest one. Down/Up/Cancel keep
        // their order so taps and releases are never lost.
        let mut coalesced: Vec<Command> = Vec::with_capacity(batch.len());
        for command in batch {
            if let Command::Touch(pointer) = &command {
                if matches!(pointer.phase, SurfacePointerPhase::Move) {
                    if let Some(Command::Touch(previous)) = coalesced.last() {
                        if matches!(previous.phase, SurfacePointerPhase::Move) {
                            coalesced.pop();
                        }
                    }
                }
            }
            coalesced.push(command);
        }
        for command in coalesced {
            match command {
                Command::Shutdown => return GuestExit::Closed,
                Command::Touch(pointer) => {
                    deliver_touch(log, fw, machine, pointer, epoch, display_time);
                }
                Command::Text(text) => deliver_text(log, fw, machine, text),
                Command::TextReset => {
                    fw.lock().unwrap().reset_keyboard_baseline();
                    wlog!(log, "keyboard: new editing session, diff baseline cleared");
                }
            }
        }
    }
}

/// Applies text from the platform input method to whichever guest view asked
/// for the keyboard: the calls a `UIKeyInput` view expects (`insertText:` /
/// `deleteBackward`), or the view model when no guest method answers.
fn deliver_text(
    log: &Log,
    fw: &Arc<Mutex<FrameworkState>>,
    machine: &mut wineglass_runtime::Machine,
    text: String,
) {
    let chars = text.chars().count();
    // Read what the delivery will act on before running any guest code, so a
    // failed or empty delivery can say exactly which case it was.
    let (has_responder, responder_class, takes_key_input) = {
        let state = fw.lock().unwrap();
        (
            state.wants_keyboard(),
            state.keyboard_responder_class(),
            state.keyboard_responder_takes_key_input(),
        )
    };
    let class = responder_class.unwrap_or_else(|| "<unknown>".to_string());
    let mut delivered = 0usize;
    loop {
        let Some(call) = fw.lock().unwrap().prepare_keyboard_text(&text) else {
            break;
        };
        let what = call.what.clone();
        match machine.call_guest_callback(call.imp, &call.args, &[], TEXT_CALLBACK_STEPS) {
            Ok(_) => delivered += 1,
            Err(error) => {
                wlog!(log, "keyboard: guest edit {what:?} failed: {error}");
                // The baseline already claims this snapshot was applied, so a
                // failed edit would otherwise never be retried.
                fw.lock().unwrap().reset_keyboard_baseline();
                break;
            }
        }
    }
    if delivered > 0 {
        wlog!(
            log,
            "keyboard: {chars} character(s) typed, {delivered} guest edit(s) delivered to {class}"
        );
    } else if !has_responder {
        wlog!(log, "keyboard: text arrived with no guest text field focused");
    } else if !takes_key_input {
        // The snapshot only reached the view model, which a guest that draws
        // its own field never reads. Naming the class makes that visible in the
        // log instead of looking like the text was lost.
        wlog!(
            log,
            "keyboard: text arrived but {class} implements no insertText:/deleteBackward; held in view state only"
        );
    } else {
        wlog!(
            log,
            "keyboard: text arrived for {class} but it matched what the guest already has"
        );
    }
}

fn deliver_touch(
    log: &Log,
    fw: &Arc<Mutex<FrameworkState>>,
    machine: &mut wineglass_runtime::Machine,
    pointer: SurfacePointer,
    epoch: Instant,
    display_time: f64,
) {
    let phase = match pointer.phase {
        SurfacePointerPhase::Down => GuestTouchPhase::Began,
        SurfacePointerPhase::Move => GuestTouchPhase::Moved,
        SurfacePointerPhase::Up => GuestTouchPhase::Ended,
        SurfacePointerPhase::Cancel => GuestTouchPhase::Cancelled,
    };
    // Same clock rule as the CLI: a synthetic/overflowed move must not advance
    // the gesture clock beyond a subsequently received release.
    let timestamp = if phase == GuestTouchPhase::Moved && pointer.received_at.is_none() {
        f64::NAN
    } else {
        display_time
            + match pointer.received_at {
                Some(received) => received.saturating_duration_since(epoch),
                None => Instant::now().saturating_duration_since(epoch),
            }
            .as_secs_f64()
    };
    let call = fw.lock().unwrap().prepare_touch(GuestTouch {
        phase,
        x: f64::from(pointer.x),
        y: f64::from(pointer.y),
        timestamp,
    });
    if let Some(call) = call {
        match machine.call_guest_callback(call.imp, &call.args, &[], TOUCH_CALLBACK_STEPS) {
            Ok(_) if matches!(phase, GuestTouchPhase::Began | GuestTouchPhase::Ended) => {
                wlog!(
                    log,
                    "guest received {phase:?} ({:.1},{:.1})",
                    pointer.x,
                    pointer.y
                )
            }
            Err(error) => wlog!(log, "guest touch callback failed: {error}"),
            _ => {}
        }
    }
    fw.lock().unwrap().finish_touch();
}

// ---------------------------------------------------------------------------
// Bundle loading. Ported from the CLI's bundle read/validation path, but the
// per-app container lives in Android scoped storage instead of a desktop
// user-data directory.
// ---------------------------------------------------------------------------

type Files = BTreeMap<String, std::sync::Arc<Vec<u8>>>;

fn insert(files: &mut Files, name: &str, reader: impl Read, budget: &mut u64) -> Result<()> {
    ensure!(
        files.len() < 50000
            && name.len() < 4096
            && !name.contains(['\\', ':', '\0'])
            && name.split('/').all(|c| !matches!(c, "" | "." | "..")),
        "unsafe or excessive bundle entry {name:?}"
    );
    let mut bytes = Vec::new();
    reader.take(*budget + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= *budget,
        "bundle exceeds 512 MiB in-memory limit"
    );
    *budget -= bytes.len() as u64;
    ensure!(
        files
            .insert(name.into(), std::sync::Arc::new(bytes))
            .is_none(),
        "duplicate entry {name}"
    );
    Ok(())
}

fn directory(root: &Path) -> Result<Files> {
    let mut pending = vec![root.to_owned()];
    let mut files = Files::new();
    let mut budget = CONTAINER_LIMIT;
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let ty = entry.file_type()?;
            let path = entry.path();
            if ty.is_dir() {
                pending.push(path);
                continue;
            }
            ensure!(
                ty.is_file(),
                "unsupported link or special file {}",
                path.display()
            );
            let name = path
                .strip_prefix(root)?
                .to_str()
                .context("non-UTF8 path")?
                .replace(std::path::MAIN_SEPARATOR, "/");
            insert(&mut files, &name, fs::File::open(path)?, &mut budget)?;
        }
    }
    Ok(files)
}

fn archive(reader: impl Read + std::io::Seek) -> Result<Files> {
    let mut zip = zip::ZipArchive::new(reader).context("invalid IPA zip")?;
    let mut roots = zip.file_names().filter_map(|n| {
        let mut parts = n.strip_prefix("Payload/")?.split('/');
        let app = parts.next()?;
        (app.ends_with(".app") && parts.next() == Some("Info.plist") && parts.next().is_none())
            .then(|| format!("Payload/{app}/"))
    });
    let prefix = roots
        .next()
        .context("missing Payload/<App>.app/Info.plist")?;
    ensure!(roots.next().is_none(), "ambiguous IPA with multiple apps");
    drop(roots);
    let mut files = Files::new();
    let mut budget = CONTAINER_LIMIT;
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i)?;
        if entry.is_dir() {
            continue;
        }
        let Some(name) = entry.name().strip_prefix(&prefix).map(str::to_owned) else {
            continue;
        };
        ensure!(!entry.is_symlink(), "unsupported IPA symlink {name}");
        insert(&mut files, &name, &mut entry, &mut budget)?;
    }
    Ok(files)
}

fn image(bytes: &[u8], kind: u32) -> Result<wineglass_macho::MachO> {
    let m = wineglass_macho::parse(bytes)?;
    ensure!(
        m.platform == Some(2),
        "expected iphoneos (platform 2), found {:?}",
        m.platform
    );
    ensure!(
        m.file_type == kind,
        "wrong Mach-O file type {}, expected {kind}",
        m.file_type
    );
    Ok(m)
}

fn info(bytes: &[u8]) -> Result<(String, String, bool, bool)> {
    let plist = plist::Value::from_reader(Cursor::new(bytes))?;
    let d = plist
        .as_dictionary()
        .context("Info.plist must be a dictionary")?;
    let field = |key: &str| {
        d.get(key)
            .and_then(|v| v.as_string())
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .with_context(|| format!("missing {key}"))
    };
    let id = field("CFBundleIdentifier")?;
    ensure!(
        id.len() <= 200
            && id
                .split('.')
                .all(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')),
        "unsafe CFBundleIdentifier"
    );
    let exe = field("CFBundleExecutable")?;
    ensure!(
        !exe.contains(['/', '\\', ':']) && !matches!(exe.as_str(), "." | ".."),
        "invalid CFBundleExecutable"
    );
    if let Some(platforms) = d.get("CFBundleSupportedPlatforms") {
        ensure!(
            platforms
                .as_array()
                .is_some_and(|a| a.iter().any(|v| v.as_string() == Some("iPhoneOS"))),
            "Info.plist does not support iPhoneOS"
        );
    }
    let first = d
        .get("UIInterfaceOrientation")
        .and_then(|v| v.as_string())
        .or_else(|| {
            d.get("UISupportedInterfaceOrientations")?
                .as_array()?
                .first()?
                .as_string()
        });
    let landscape = first.is_some_and(|s| s.starts_with("UIInterfaceOrientationLandscape"));
    let hidden = d
        .get("UIStatusBarHidden")
        .and_then(|v| v.as_boolean())
        .unwrap_or(false);
    Ok((id, exe, landscape, hidden))
}

fn inspect_resources(files: &Files, mut log: impl FnMut(String)) -> Result<()> {
    let mut indexed = 0;
    for (name, data) in files {
        if name.ends_with(".dylib")
            || name
                .rsplit_once(".framework/")
                .is_some_and(|(base, leaf)| base.rsplit('/').next() == Some(leaf))
        {
            image(data, 6).with_context(|| format!("embedded library {name}"))?;
            log(format!(
                "validated embedded library {name}, dynamic linking unsupported"
            ));
        }
        if name.contains(".storyboardc/")
            || matches!(
                name.rsplit('.').next(),
                Some(
                    "car"
                        | "xcassets"
                        | "storyboard"
                        | "xib"
                        | "nib"
                        | "png"
                        | "jpg"
                        | "jpeg"
                        | "heic"
                )
            )
        {
            indexed += 1;
        }
    }
    if indexed != 0 {
        log(format!(
            "indexed {indexed} image/UI resource entries (decoding not checked)"
        ));
    }
    Ok(())
}

fn load_bundle(
    path: &Path,
    data: &Data,
) -> Result<(std::sync::Arc<Vec<u8>>, Option<AppContainer>)> {
    let log = data.log.clone();
    let mut files = match path
        .extension()
        .and_then(|v| v.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "ipa" => archive(fs::File::open(path)?)?,
        "app" => directory(path)?,
        _ => return Ok((std::sync::Arc::new(fs::read(path)?), None)),
    };
    let (id, exe, landscape, hidden) =
        info(files.get("Info.plist").context("missing Info.plist")?)?;
    let bytes = files
        .remove(&exe)
        .with_context(|| format!("missing executable {exe}"))?;
    let main = image(&bytes, 2).with_context(|| exe.clone())?;
    inspect_resources(&files, |line| wlog!(log, "[bundle] {line}"))?;
    for lib in &main.libraries {
        if let Some(rel) = lib
            .strip_prefix("@rpath/")
            .map(|v| format!("Frameworks/{v}"))
            .or_else(|| lib.strip_prefix("@executable_path/").map(String::from))
        {
            if files.contains_key(&rel) {
                bail!("unsupported embedded dynamic link {lib}")
            }
            if !lib.starts_with("@rpath/libswift") {
                bail!("missing framework or dylib {lib}")
            }
        }
    }
    // Scoped storage: the container is inside this app's own files directory.
    let root = data
        .paths
        .files
        .join("containers")
        .join(format!("app-{id}"));
    for sub in ["Documents", "Library", "Library/Preferences", "tmp"] {
        fs::create_dir_all(root.join(sub))?;
    }
    wlog!(
        log,
        "[bundle] {id} / {exe}, {} resources, container {}",
        files.len(),
        root.display()
    );
    Ok((
        bytes,
        Some(AppContainer {
            id,
            root,
            files,
            landscape,
            hidden,
        }),
    ))
}

/// Asks the guest for audio the host sink can play, mirroring the desktop
/// shell's pump: prepare a render request, run the guest callback, and hand the
/// filled buffers back to the bridge so they reach AAudio.
///
/// Returns false when the guest refused, which stops further attempts instead
/// of retrying the same failure every frame.
fn refill_guest_audio(
    log: &Log,
    audio: &wineglass_frameworks::AudioBridge,
    machine: &mut wineglass_runtime::Machine,
) -> bool {
    // Fill as much of the ring as the guest can produce, not just one display
    // tick's worth: AAudio drains on its own thread and a shallow refill leaves
    // it silent between pumps. `prepare_next` reports no work once the ring is
    // full, so this stops on its own after the initial cushion.
    for _ in 0..32 {
        let call = match audio.prepare_next(&mut machine.memory) {
            Ok(Some(call)) => call,
            Ok(None) => return true,
            Err(status) => {
                wlog!(log, "guest audio: could not prepare guest output: {status}");
                return false;
            }
        };
        match machine.call_guest_callback(call.function, &call.args, &[], 2_000_000) {
            Ok(status) => {
                if let Err(status) = audio.finish(status as i32, &mut machine.memory) {
                    wlog!(log, "guest audio: guest output failed: {status}");
                    return false;
                }
            }
            Err(error) => {
                let _ = audio.abort(&mut machine.memory);
                wlog!(log, "guest audio: guest audio callback failed: {error}");
                return false;
            }
        }
    }
    true
}
