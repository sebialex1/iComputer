// iComputer / Wineglass CLI.
//
// The user-facing product is the graphical app window (`run` without
// `--headless`). Terminal output is debug logging only.

mod bundle;
mod frame_capture;
mod headless_tap;
mod input_timing;
mod launcher;
mod public_network;
use std::ffi::OsStr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::{Arc, Mutex};

mod guest_shutdown;

type GuestCloseResult =
    Option<Result<u8, guest_shutdown::DeliveryError<wineglass_runtime::ExecError>>>;

enum GuestUiEvent {
    Foreground,
    GracefulClose(std::sync::mpsc::Sender<GuestCloseResult>),
    Action(String),
    Text(char),
    Touch {
        pointer: wineglass_graphics::SurfacePointer,
        enqueued: std::time::Instant,
    },
}

// Input and guest deadlines share a wait. Windows channel timeouts can be
// quantized by the default system timer; use an interruptible, private
// high-resolution timer when supported, never a global resolution change.
mod guest_worker_wait {
    #[cfg(windows)]
    use std::sync::Arc;
    use std::{
        sync::mpsc::{self, RecvTimeoutError},
        time::{Duration, Instant},
    };

    pub(super) struct Sender<T> {
        tx: mpsc::Sender<T>,
        #[cfg(windows)]
        wake: Option<Arc<windows::DeadlineWake>>,
    }

    impl<T> Clone for Sender<T> {
        fn clone(&self) -> Self {
            Self {
                tx: self.tx.clone(),
                #[cfg(windows)]
                wake: self.wake.clone(),
            }
        }
    }

    impl<T> Sender<T> {
        pub(super) fn send(&self, value: T) -> Result<(), mpsc::SendError<T>> {
            self.tx.send(value)?;
            #[cfg(windows)]
            if let Some(wake) = &self.wake {
                wake.signal();
            }
            Ok(())
        }
    }

    pub(super) struct Receiver<T> {
        rx: mpsc::Receiver<T>,
        #[cfg(windows)]
        wake: Option<Arc<windows::DeadlineWake>>,
    }

    pub(super) fn channel<T>() -> (Sender<T>, Receiver<T>) {
        let (tx, rx) = mpsc::channel();
        #[cfg(windows)]
        let wake = windows::DeadlineWake::new().map(Arc::new);
        (
            Sender {
                tx,
                #[cfg(windows)]
                wake: wake.clone(),
            },
            Receiver {
                rx,
                #[cfg(windows)]
                wake,
            },
        )
    }

    impl<T> Receiver<T> {
        pub(super) fn recv(&self, timeout: Option<Duration>) -> Result<T, RecvTimeoutError> {
            let Some(timeout) = timeout else {
                return self.rx.recv().map_err(|_| RecvTimeoutError::Disconnected);
            };
            let started = Instant::now();
            #[cfg(windows)]
            if let Some(wake) = &self.wake {
                loop {
                    // The event may coalesce multiple sends. The channel,
                    // not the event, is the source of truth for queued work.
                    match self.rx.try_recv() {
                        Ok(value) => return Ok(value),
                        Err(mpsc::TryRecvError::Disconnected) => {
                            return Err(RecvTimeoutError::Disconnected);
                        }
                        Err(mpsc::TryRecvError::Empty) => {}
                    }
                    let remaining = timeout.saturating_sub(started.elapsed());
                    if remaining.is_zero() {
                        return Err(RecvTimeoutError::Timeout);
                    }
                    if !wake.wait(remaining) {
                        break;
                    }
                }
            }
            self.rx
                .recv_timeout(timeout.saturating_sub(started.elapsed()))
        }
    }

    #[cfg(windows)]
    mod windows {
        use std::{
            ffi::c_void,
            os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle},
            ptr,
            time::Duration,
        };

        const CREATE_WAITABLE_TIMER_HIGH_RESOLUTION: u32 = 0x2;
        const TIMER_MODIFY_STATE: u32 = 0x2;
        const SYNCHRONIZE: u32 = 0x0010_0000;
        const INFINITE: u32 = u32::MAX;

        #[link(name = "kernel32")]
        extern "system" {
            fn CreateEventW(
                attr: *const c_void,
                manual: i32,
                initial: i32,
                name: *const u16,
            ) -> RawHandle;
            fn CreateWaitableTimerExW(
                attr: *const c_void,
                name: *const u16,
                flags: u32,
                access: u32,
            ) -> RawHandle;
            fn SetEvent(handle: RawHandle) -> i32;
            fn SetWaitableTimer(
                timer: RawHandle,
                due: *const i64,
                period_ms: i32,
                completion: Option<unsafe extern "system" fn(*mut c_void, u32, u32)>,
                argument: *mut c_void,
                resume: i32,
            ) -> i32;
            fn WaitForMultipleObjects(
                count: u32,
                handles: *const RawHandle,
                all: i32,
                timeout_ms: u32,
            ) -> u32;
        }

        pub(super) struct DeadlineWake {
            event: OwnedHandle,
            timer: OwnedHandle,
        }

        impl DeadlineWake {
            pub(super) fn new() -> Option<Self> {
                // Both calls create private unnamed, auto-reset objects.
                // Returned non-null handles transfer ownership here.
                let event = unsafe { CreateEventW(ptr::null(), 0, 0, ptr::null()) };
                if event.is_null() {
                    return None;
                }
                let event = unsafe { OwnedHandle::from_raw_handle(event) };
                let timer = unsafe {
                    CreateWaitableTimerExW(
                        ptr::null(),
                        ptr::null(),
                        CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                        TIMER_MODIFY_STATE | SYNCHRONIZE,
                    )
                };
                if timer.is_null() {
                    return None;
                }
                let timer = unsafe { OwnedHandle::from_raw_handle(timer) };
                Some(Self { event, timer })
            }

            pub(super) fn signal(&self) {
                // The shared owner keeps this handle live throughout.
                unsafe { SetEvent(self.event.as_raw_handle()) };
            }

            pub(super) fn wait(&self, delay: Duration) -> bool {
                // A negative interval is a relative timer in 100 ns units.
                let ticks = delay.as_nanos().div_ceil(100).clamp(1, i64::MAX as u128) as i64;
                let due = -ticks;
                let handles = [self.event.as_raw_handle(), self.timer.as_raw_handle()];
                // No completion routine, periodic firing, or system wake.
                // The pointers and handles remain valid for both calls.
                unsafe {
                    SetWaitableTimer(handles[1], &due, 0, None, ptr::null_mut(), 0) != 0
                        && WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE) < 2
                }
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn guest_worker_wait_handles_timeout_input_and_idle_resume() {
            let (sender, receiver) = channel();
            assert_eq!(
                receiver.recv(Some(Duration::from_millis(2))),
                Err(RecvTimeoutError::Timeout)
            );
            sender.send(1).unwrap();
            sender.send(2).unwrap();
            assert_eq!(receiver.recv(Some(Duration::ZERO)), Ok(1));
            assert_eq!(receiver.recv(None), Ok(2));

            let sender_for_thread = sender.clone();
            let input = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(2));
                sender_for_thread.send(3).unwrap();
            });
            assert_eq!(receiver.recv(Some(Duration::from_secs(2))), Ok(3));
            input.join().unwrap();
            drop(sender);
            assert_eq!(receiver.recv(None), Err(RecvTimeoutError::Disconnected));
        }
    }
}

fn refill_guest_audio(
    audio: &wineglass_frameworks::AudioBridge,
    machine: &mut wineglass_runtime::Machine,
) -> bool {
    for _ in 0..4 {
        let call = match audio.prepare_next(&mut machine.memory) {
            Ok(Some(call)) => call,
            Ok(None) => return true,
            Err(status) => {
                eprintln!("[AudioToolbox] could not prepare guest output: {status}");
                return false;
            }
        };
        match machine.call_guest_callback(call.function, &call.args, &[], 2_000_000) {
            Ok(status) => {
                if let Err(status) = audio.finish(status as i32, &mut machine.memory) {
                    eprintln!("[AudioToolbox] guest output failed: {status}");
                    return false;
                }
            }
            Err(err) => {
                let _ = audio.abort(&mut machine.memory);
                eprintln!("[AudioToolbox] guest audio callback failed: {err}");
                return false;
            }
        }
    }
    true
}

fn capture_guest_frame_if_requested(fw: &Arc<Mutex<wineglass_frameworks::FrameworkState>>) {
    capture_guest_frame_with_option(fw, "WINEGLASS_CAPTURE_FRAME");
}

fn capture_guest_frame_with_option(
    fw: &Arc<Mutex<wineglass_frameworks::FrameworkState>>,
    setting: &str,
) {
    let Some(path) = std::env::var_os(setting).map(PathBuf::from) else {
        return;
    };
    capture_guest_frame_at(fw, path);
}

fn capture_guest_frame_at(fw: &Arc<Mutex<wineglass_frameworks::FrameworkState>>, path: PathBuf) {
    let snapshot = fw.lock().unwrap().to_scene_and_actions();
    if let Some((frame @ wineglass_graphics::SceneNode::Surface { .. }, _)) = snapshot {
        if std::env::var_os("WINEGLASS_GEOMETRY_BOUNDS").is_some() {
            if let wineglass_graphics::SceneNode::Surface {
                frame: rect, draws, ..
            } = &frame
            {
                for (i, draw) in draws.iter().take(128).enumerate() {
                    let mut bounds = [
                        f32::INFINITY,
                        f32::INFINITY,
                        f32::NEG_INFINITY,
                        f32::NEG_INFINITY,
                    ];
                    for vertex in &draw.vertices {
                        let [x, y] = vertex.pos;
                        bounds[0] = bounds[0].min(x);
                        bounds[1] = bounds[1].min(y);
                        bounds[2] = bounds[2].max(x);
                        bounds[3] = bounds[3].max(y);
                    }
                    bounds[0] *= rect.width;
                    bounds[1] *= rect.height;
                    bounds[2] *= rect.width;
                    bounds[3] *= rect.height;
                    eprintln!("[wineglass:graphics] capture batch {i} vertices={} tex={:?} bounds={bounds:?}",
                        draw.vertices.len(), draw.texture.as_ref().map(|t| t.size));
                }
            }
        }
        match frame_capture::capture(&path, frame) {
            Ok(()) => eprintln!("[wineglass:graphics] saved last presented game frame"),
            Err(err) => eprintln!("[wineglass:graphics] frame capture failed: {err}"),
        }
    }
}

fn find_button_by_title(
    fw_state: &Arc<Mutex<wineglass_frameworks::FrameworkState>>,
    title: &str,
) -> Option<String> {
    let g = fw_state.lock().unwrap();
    for v in g.views.values() {
        if v.kind == wineglass_frameworks::ViewKind::Button
            && (v.text == title || (title == "AC" && v.text == "C"))
        {
            return Some(format!("btn:0x{:x}", v.id));
        }
    }
    None
}

fn print_help() {
    println!(
        "iComputer (Wineglass) — clean-room iOS app translation layer (phase 1)\n\
\n\
USAGE:\n\
  icomputer [App.ipa|App.app]             open picker or launch a bundle\n\
  wineglass doctor\n\
  wineglass inspect <binary>\n\
  wineglass run <binary|App.app|App.ipa> [--headless] [--allow-local-network]\n\
  wineglass run --demo-calculator          native shell calculator preview (not guest code)\n\
\n\
COMMANDS:\n\
  doctor            CPU features, Vulkan device, OS, compiler, missing deps\n\
  inspect <binary>  parse a 64-bit/fat Mach-O: arch, segments, sections, imports, entry\n\
  run <binary>      execute a controlled arm64 Mach-O test program;\n\
                    opens a graphical app window showing its output\n\
\n\
  --headless        run without a window (CI/tests); guest stdout goes to terminal\n\
  --allow-local-network  permit guest apps to access localhost/private/link-local hosts\n"
    );
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() || launcher::is_bundle(&args[0]) {
        return launcher::start(&args, true);
    }
    if args[0] == "run" && args[1..].iter().any(|a| launcher::is_bundle(a)) {
        return launcher::start(&args[1..], false);
    }
    match args[0].as_str() {
        "doctor" => doctor(),
        "inspect" => {
            let Some(path) = args.get(1) else {
                eprintln!("usage: wineglass inspect <binary>");
                return ExitCode::from(2);
            };
            inspect(path)
        }
        "--bundle-worker" | "run" => run_cmd(&args[1..]),
        "-h" | "--help" | "help" => {
            print_help();
            ExitCode::SUCCESS
        }
        other => {
            eprintln!("unknown command '{other}'\n");
            print_help();
            ExitCode::from(2)
        }
    }
}

fn inspect(path: &str) -> ExitCode {
    let data = match std::fs::read(path) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("inspect: cannot read {path}: {e}");
            return ExitCode::from(2);
        }
    };
    let m = match wineglass_macho::parse(&data) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("inspect: {path}: {e}");
            return ExitCode::from(2);
        }
    };
    println!("file: {path} ({} bytes)", data.len());
    println!(
        "architecture: {} (cputype=0x{:08x} subtype=0x{:x}{})",
        m.arch_name,
        m.cpu_type,
        m.cpu_subtype,
        if m.is_fat { ", fat slice" } else { "" }
    );
    println!(
        "entry point: {}",
        m.entry_point
            .map(|e| format!("0x{e:x}"))
            .unwrap_or_else(|| "none".into())
    );
    println!("load commands: {}", m.load_command_count);
    if let Some(enc) = &m.encryption {
        println!(
            "encryption: cryptid={} cryptoff={} cryptsize={}",
            enc.cryptid, enc.cryptoff, enc.cryptsize
        );
    }
    println!("chained fixups: {}", m.has_chained_fixups);
    println!("\nsegments:");
    for s in &m.segments {
        println!(
            "  {:12} vmaddr=0x{:x} vmsize=0x{:x} fileoff=0x{:x} filesize=0x{:x} prot max={} init={}",
            s.name, s.vmaddr, s.vmsize, s.fileoff, s.filesize, s.maxprot, s.initprot
        );
    }
    println!("\nsections:");
    for s in &m.sections {
        println!(
            "  {}.{} addr=0x{:x} size=0x{:x} offset={} kind=0x{:x}",
            s.segname,
            s.name,
            s.addr,
            s.size,
            s.offset,
            s.flags & 0xff
        );
    }
    println!("\nlinked libraries:");
    if m.libraries.is_empty() {
        println!("  (none recorded)");
    }
    for l in &m.libraries {
        println!("  {l}");
    }
    println!("\nimports ({}):", m.imports.len());
    for i in &m.imports {
        let lib = m.library_for_ordinal(i.library_ordinal).unwrap_or("-");
        println!(
            "  {:40} kind={:?} slot={} library={}",
            i.name,
            i.kind,
            i.slot_vmaddr
                .map(|a| format!("0x{a:x}"))
                .unwrap_or_else(|| "-".into()),
            lib
        );
    }
    ExitCode::SUCCESS
}

const HEADLESS_AUDIO_PROBE_STEPS: u64 = 200_000_000;
const MAX_INTERACTIVE_STARTUP_STEPS: u64 = 500_000_000;

struct StartupStepBudget {
    limit: u64,
    includes_initializers: bool,
}

impl StartupStepBudget {
    fn remaining(&self, initialized_steps: u64) -> u64 {
        if self.includes_initializers {
            self.limit.saturating_sub(initialized_steps)
        } else {
            self.limit
        }
    }
}

fn initial_guest_step_budget(
    bundled: bool,
    headless: bool,
    headless_audio_probe: bool,
    probe_request: Option<&str>,
    interactive_request: Option<&OsStr>,
) -> Result<StartupStepBudget, &'static str> {
    let (limit, includes_initializers) = match (bundled, headless) {
        (false, _) => (10_000_000, false),
        (true, true) if headless_audio_probe && probe_request == Some("200000000") => {
            (HEADLESS_AUDIO_PROBE_STEPS, true)
        }
        (true, false) if interactive_request.is_some() => {
            let limit = interactive_request
                .and_then(OsStr::to_str)
                .filter(|value| !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()))
                .and_then(|value| value.parse::<u64>().ok())
                .filter(|&value| (1..=MAX_INTERACTIVE_STARTUP_STEPS).contains(&value))
                .ok_or("invalid WINEGLASS_STARTUP_STEP_LIMIT; expected decimal 1..=500000000")?;
            (limit, true)
        }
        (true, false) => (MAX_INTERACTIVE_STARTUP_STEPS, true),
        (true, true) => (100_000_000, false),
    };
    Ok(StartupStepBudget {
        limit,
        includes_initializers,
    })
}

fn report_guest_resource_phase(
    state: &Mutex<wineglass_frameworks::FrameworkState>,
    phase: &str,
    ordinal: u64,
    elapsed: std::time::Duration,
) {
    let report = state.lock().unwrap().finish_resource_phase_profile(elapsed);
    if let Some(report) = report {
        eprintln!(
            "[wineglass:resource-phases] phase={phase} ordinal={ordinal} wall_ms={:.2} {report}",
            elapsed.as_secs_f64() * 1000.0,
        );
    }
}

fn live_display_timeout(
    value: Option<&OsStr>,
) -> Result<Option<std::time::Duration>, &'static str> {
    let Some(value) = value else {
        return Ok(None);
    };
    value
        .to_str()
        .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|ms| (250..=60_000).contains(ms))
        .map(|ms| Some(std::time::Duration::from_millis(ms)))
        .ok_or("invalid WINEGLASS_LIVE_DISPLAY_TIMEOUT_MS: expected 250..=60000")
}

fn run_cmd(args: &[String]) -> ExitCode {
    let headless = args.iter().any(|a| a == "--headless");
    let display_timeout = if headless {
        None
    } else {
        match live_display_timeout(std::env::var_os("WINEGLASS_LIVE_DISPLAY_TIMEOUT_MS").as_deref())
        {
            Ok(timeout) => timeout,
            Err(error) => {
                eprintln!("[wineglass:display] {error}");
                return ExitCode::from(2);
            }
        }
    };
    if let Some(timeout) = display_timeout {
        eprintln!(
            "[wineglass:display] live-frame watchdog active: {} ms (no outer instruction cap)",
            timeout.as_millis()
        );
    }
    let allow_local_network = args.iter().any(|a| a == "--allow-local-network");
    let offline = std::env::var_os("WINEGLASS_OFFLINE").is_some();
    let public_network = match public_network::PublicNetwork::from_args(args, offline, headless) {
        Ok(network) => network.map(Arc::new),
        Err(error) => {
            eprintln!("run: {error}");
            return ExitCode::from(2);
        }
    };
    if args.iter().any(|a| a == "--demo-calculator") {
        if headless {
            eprintln!("run: --demo-calculator needs a window (drop --headless)");
            return ExitCode::from(2);
        }
        eprintln!("[wineglass] opening calculator preview shell (native shell, not guest code)…");
        return match wineglass_graphics::run_shell(wineglass_graphics::ShellConfig {
            title: "StandardCalculator (preview)".to_string(),
            subtitle: "Compatibility Target 001 · shell preview".to_string(),
            mode: wineglass_graphics::ShellMode::CalculatorPreview,
        }) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("run: {e}");
                ExitCode::from(1)
            }
        };
    }

    let Some(path) = args
        .iter()
        .find(|a| !a.starts_with('-'))
        .map(|s| PathBuf::from(s))
    else {
        eprintln!("usage: wineglass run <binary|App.app|App.ipa> [--headless]");
        return ExitCode::from(2);
    };
    let (data, container) = match bundle::load(&path) {
        Ok(input) => input,
        Err(e) => {
            eprintln!("[compatibility] {} blocked: {e:#}", path.display());
            return ExitCode::from(2);
        }
    };
    let bundled = container.is_some();
    let trace_resource_phases =
        std::env::var_os("WINEGLASS_RESOURCE_PHASE_TRACE").is_some_and(|value| value == "1");
    let headless_audio_probe =
        headless && std::env::var("WINEGLASS_HEADLESS_AUDIO_PROBE").as_deref() == Ok("1");
    let probe_request = std::env::var("WINEGLASS_HEADLESS_AUDIO_PROBE_STEPS").ok();
    let interactive_request = std::env::var_os("WINEGLASS_STARTUP_STEP_LIMIT");
    let startup_budget = match initial_guest_step_budget(
        bundled,
        headless,
        headless_audio_probe,
        probe_request.as_deref(),
        interactive_request.as_deref(),
    ) {
        Ok(budget) => budget,
        Err(error) => {
            eprintln!("[wineglass:loader] {error}");
            return ExitCode::from(2);
        }
    };
    let macho = match wineglass_macho::parse(&data) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("[wineglass:loader] {e}");
            if !headless {
                // Still show the failure inside a window: the window is the product.
                let _ = wineglass_graphics::run_shell(wineglass_graphics::ShellConfig {
                    title: path
                        .file_name()
                        .map(|s| s.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "app".into()),
                    subtitle: "load failed".to_string(),
                    mode: wineglass_graphics::ShellMode::Guest {
                        output: String::new(),
                        exit_code: None,
                        error: Some(e.to_string()),
                        missing_imports: vec![],
                        last_stub: None,
                    },
                });
            }
            return ExitCode::from(2);
        }
    };

    let fw_state = Arc::new(Mutex::new(wineglass_frameworks::FrameworkState::new()));
    let hidden = container.as_ref().is_some_and(|c| c.hidden);
    let landscape =
        container.as_ref().is_some_and(|c| c.landscape) || args.iter().any(|a| a == "--landscape");
    let display = match std::env::var("WINEGLASS_GUEST_SCREEN") {
        Ok(value) => match wineglass_frameworks::DisplayProfile::parse(&value) {
            Some(display) => display,
            None => {
                eprintln!("[screen] invalid logical dimensions; expected WIDTHxHEIGHT");
                return ExitCode::from(2);
            }
        },
        Err(_) => wineglass_frameworks::DisplayProfile::default(),
    };
    let (width, height) = display.dimensions(landscape);
    eprintln!("[screen] landscape={landscape} status_bar_hidden={hidden} logical={width}x{height}");
    fw_state.lock().unwrap().landscape = landscape;
    fw_state.lock().unwrap().display_profile = display;
    fw_state.lock().unwrap().display_density =
        if std::env::var("WINEGLASS_GUEST_SCALE").as_deref() == Ok("2") {
            2
        } else {
            1
        };
    fw_state.lock().unwrap().container = container;
    fw_state.lock().unwrap().network_policy.allow_local_network = allow_local_network;
    fw_state.lock().unwrap().offline = offline;
    let mut stubs = wineglass_runtime::StubRegistry::with_builtins();
    if offline {
        stubs.register(
            "connect",
            wineglass_runtime::stub_handler(|_, _, _| {
                wineglass_runtime::stubs::StubOutcome::ReturnWithErrno {
                    value: u64::MAX,
                    errno: 50,
                }
            }),
        );
    }
    if let Some(policy) = public_network {
        use wineglass_host::net::{bounded_dns::BoundedDns, public_route, BoundedTcp, TcpAccess};
        let allow_name = policy.clone();
        let resolver = BoundedDns::public_only(
            move |name, port| allow_name.allows_host(name, port),
            public_route::authorize,
        );
        let addrinfo_policy = policy.clone();
        stubs.install_guest_addrinfo_with_observer(resolver, move |name, address| {
            addrinfo_policy.remember_at(name, address, std::time::Instant::now());
        });
        let tcp_policy = policy.clone();
        let transport = BoundedTcp::with_route_check(TcpAccess::PublicOnly, move |address| {
            tcp_policy.permits_at(address, std::time::Instant::now())
                && public_route::authorize(address)
        });
        wineglass_runtime::stubs::install_guest_tcp(&mut stubs, transport);
        fw_state
            .lock()
            .unwrap()
            .set_public_https_policy(move |name, port| policy.allows_host(name, port));
    }
    wineglass_frameworks::install_framework_stubs(&mut stubs, fw_state.clone());
    let audio = if headless_audio_probe {
        eprintln!("[AudioToolbox:PROBE] device-free headless audio enabled");
        wineglass_frameworks::AudioBridge::headless_probe()
    } else {
        wineglass_frameworks::AudioBridge::new(
            !headless && std::env::var_os("WINEGLASS_ENABLE_AUDIO").is_some(),
        )
    };
    wineglass_frameworks::install_guest_audio(&mut stubs, &fw_state, audio.clone());

    let plan = match wineglass_loader::build_plan(&macho, &stubs) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("[wineglass:loader] {e}");
            return ExitCode::from(2);
        }
    };
    let auto_stub = std::env::var_os("WINEGLASS_STRICT_IMPORTS").is_none();
    if !auto_stub || std::env::var_os("WINEGLASS_TRACE_IMPORTS").is_some() {
        eprintln!(
            "[wineglass:loader] load plan for {}:\n{}",
            path.display(),
            plan.describe()
        );
    } else {
        eprintln!("[wineglass:loader] {} imports, {} unregistered. Missing calls will return zero and be logged.",plan.resolved_imports.len(),plan.missing_imports.len());
    }

    let mut machine = match wineglass_loader::load(&macho, &data, stubs) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("[wineglass:loader] {e}");
            return ExitCode::from(2);
        }
    };
    machine.auto_stub = auto_stub;
    fw_state.lock().unwrap().auto_stub = auto_stub;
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
    machine.trace = std::env::var_os("WINEGLASS_TRACE").is_some();
    // C++ app startup includes resource indexing after static initialization.
    let startup_started = headless_audio_probe.then(std::time::Instant::now);
    if headless_audio_probe {
        eprintln!(
            "[AudioToolbox:PROBE] guest startup budget={} steps",
            startup_budget.limit
        );
    } else if startup_budget.includes_initializers {
        eprintln!(
            "[wineglass:loader] opted-in startup budget={} steps including initializers",
            startup_budget.limit
        );
    }
    let resource_start = trace_resource_phases.then(|| {
        fw_state.lock().unwrap().begin_resource_phase_profile(true);
        std::time::Instant::now()
    });
    let glk_startup = fw_state
        .lock()
        .unwrap()
        .container
        .as_ref()
        .is_some_and(|c| c.id == "com.mediocre.smashhit");
    let glk_rect = if glk_startup {
        let (w, h) = fw_state.lock().unwrap().screen();
        vec![0., 0., w as f64, h as f64]
    } else {
        vec![]
    };
    if glk_startup {
        machine.enable_addressable_workers();
        wineglass_frameworks::accelerate_assets(&mut machine, fw_state.clone());
    }
    let outcome = wineglass_loader::initialize(&macho, &mut machine)
        .and_then(|_| machine.run(startup_budget.remaining(machine.steps)));
    if let Some(started) = resource_start {
        report_guest_resource_phase(&fw_state, "startup", 0, started.elapsed());
    }
    if let Some(started) = startup_started {
        let status = if outcome.is_ok() {
            "returned"
        } else {
            "blocked"
        };
        eprintln!(
            "[AudioToolbox:PROBE] guest startup {status}: {} steps in {:.3}s",
            machine.steps,
            started.elapsed().as_secs_f64(),
        );
    }
    let activation_window = if outcome.is_ok() {
        let mut state = fw_state.lock().unwrap();
        if state.observe_uikit_launch_return(&mut machine.memory) {
            state.key_window
        } else {
            None
        }
    } else {
        None
    };
    if outcome.is_ok() {
        let init = fw_state.lock().unwrap().storyboard_init.take();
        if let Some(action) = init {
            if let Err(error) = machine.call_guest_callback(
                action.imp,
                &[action.target, action.selector, 0],
                &[],
                100_000,
            ) {
                eprintln!("[compatibility] launch blocker: initWithCoder: {error}");
                return ExitCode::FAILURE;
            }
        }
        let load = fw_state.lock().unwrap().storyboard_load.take();
        if let Some(action) = load {
            eprintln!("[wineglass:uikit] loading storyboard view");
            if let Err(error) = machine.call_guest(
                action.imp,
                &[action.target, action.selector],
                &[],
                startup_budget.limit,
            ) {
                eprintln!(
                    "[compatibility] launch blocker: viewDidLoad: {error} (pc={:#x})",
                    machine.cpu.pc
                );
                return ExitCode::from(1);
            }
        }
    }
    // Drive a bounded slice of the registered guest display callbacks before
    // choosing a shell. Only a focused, presented native window later signals
    // the separate transition to UIApplicationStateActive.
    // The guest machine stays on this thread and the framework lock is not held
    // across a callback.
    let mut headless_tap = if headless {
        match headless_tap::HeadlessTap::from_env() {
            Ok(tap) => tap,
            Err(error) => {
                eprintln!("[wineglass:touch] invalid headless tap: {error}");
                return ExitCode::from(2);
            }
        }
    } else {
        None
    };
    let mut queued_taps = std::collections::VecDeque::new();
    if let Some(first) = headless_tap {
        let mut previous = first.tick;
        if let Ok(raw) = std::env::var("WINEGLASS_HEADLESS_SECOND_TAP") {
            for sample in raw.split(';') {
                match headless_tap::HeadlessTap::parse(sample) {
                    Ok(tap) if tap.tick > previous && queued_taps.len() < 32 => {
                        previous = tap.tick;
                        queued_taps.push_back(tap);
                    }
                    _ => return ExitCode::from(2),
                }
            }
        }
    }
    let mut display_time = 0.0;
    let mut audio_service = audio.enabled();
    if outcome.is_ok() && fw_state.lock().unwrap().has_active_display_links() {
        // Sample multiple frames in headless mode, but bound the compatibility run.
        let visible_warmup = std::env::var("WINEGLASS_VISIBLE_WARMUP_TICKS")
            .ok()
            .and_then(|v| v.parse::<u32>().ok())
            .map(|n| n.clamp(1, 600));
        let ticks = if headless {
            std::env::var("WINEGLASS_HEADLESS_TICKS")
                .ok()
                .and_then(|v| v.parse::<u32>().ok())
                .map_or(20, |n| n.clamp(1, 3600))
        } else {
            visible_warmup.unwrap_or(4)
        };
        let hold = std::env::var("WINEGLASS_HEADLESS_HOLD_TICKS")
            .ok()
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or(0);
        let mut held: Option<headless_tap::HeadlessTap> = None;
        let start = std::time::Instant::now();
        let mut batch_started = start;
        let measure = headless && std::env::var_os("WINEGLASS_FRAME_TIMES").is_some();
        let captures = std::env::var("WINEGLASS_CAPTURE_TICKS")
            .unwrap_or_default()
            .split(',')
            .filter_map(|s| s.trim().parse::<u32>().ok())
            .take(32)
            .collect::<Vec<_>>();
        let mut last_tick = start;
        let mut last_steps = machine.steps;
        for tick in 1..=ticks {
            if measure {
                let now = std::time::Instant::now();
                eprintln!(
                    "[timing] tick={tick} us={} steps={}",
                    now.duration_since(last_tick).as_micros(),
                    machine.steps.saturating_sub(last_steps)
                );
                last_tick = now;
                last_steps = machine.steps;
            }
            if headless && (tick % 60 == 0 || tick == ticks) {
                eprintln!(
                    "[bench] tick={tick} elapsed_ms={} batch_ms={}",
                    start.elapsed().as_millis(),
                    batch_started.elapsed().as_millis()
                );
                batch_started = std::time::Instant::now();
            }
            let time = f64::from(tick) / 60.0;
            display_time = time;
            let callbacks = fw_state.lock().unwrap().next_display_callbacks(time);
            let resource_start = (trace_resource_phases && !callbacks.is_empty()).then(|| {
                fw_state.lock().unwrap().begin_resource_phase_profile(true);
                std::time::Instant::now()
            });
            for callback in callbacks {
                let args = [callback.target, callback.selector, callback.sender];
                if let Err(error) = machine.call_guest_callback(
                    callback.imp,
                    &args,
                    &glk_rect,
                    if glk_startup {
                        2_000_000_000
                    } else if headless || visible_warmup.is_some() {
                        192_000_000
                    } else {
                        12_000_000
                    },
                ) {
                    eprintln!(
                        "[compatibility] launch blocker: guest display callback failed: {error} ({} steps, pc={:#x})",
                        machine.steps, machine.cpu.pc
                    );
                    if let Some(started) = resource_start {
                        report_guest_resource_phase(
                            &fw_state,
                            "warmup",
                            u64::from(tick),
                            started.elapsed(),
                        );
                    }
                    if headless {
                        capture_guest_frame_if_requested(&fw_state);
                    }
                    return ExitCode::FAILURE;
                }
                if glk_startup {
                    fw_state.lock().unwrap().present_glk_view();
                }
            }
            if let Some(started) = resource_start {
                report_guest_resource_phase(
                    &fw_state,
                    "warmup",
                    u64::from(tick),
                    started.elapsed(),
                );
            }
            if headless && captures.contains(&tick) {
                if let Some(path) = std::env::var_os("WINEGLASS_CAPTURE_FRAME").map(PathBuf::from) {
                    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
                    capture_guest_frame_at(
                        &fw_state,
                        path.with_file_name(format!("{stem}-{tick}.bmp")),
                    );
                }
            }
            if headless_audio_probe {
                audio.advance_probe_tick();
            }
            if audio_service {
                audio_service = refill_guest_audio(&audio, &mut machine);
            }
            if let Some(tap) = held.filter(|tap| tick.saturating_sub(tap.tick) >= hold) {
                if !matches!(
                    tap.deliver(
                        &fw_state,
                        &mut machine,
                        wineglass_frameworks::GuestTouchPhase::Ended,
                        time
                    ),
                    Ok(true)
                ) {
                    eprintln!("[wineglass:touch] headless release failed");
                    return ExitCode::FAILURE;
                }
                eprintln!("[wineglass:touch] released at tick {tick}");
                held = None;
            }
            if headless_tap.as_ref().is_some_and(|tap| tap.tick == tick) {
                let tap = headless_tap.take().expect("assigned tap");
                if held.is_some() {
                    return ExitCode::from(2);
                }
                headless_tap = queued_taps.pop_front();
                capture_guest_frame_with_option(&fw_state, "WINEGLASS_CAPTURE_BEFORE_TAP");
                if hold > 0 {
                    if tick.saturating_add(hold) > ticks
                        || !matches!(
                            tap.deliver(
                                &fw_state,
                                &mut machine,
                                wineglass_frameworks::GuestTouchPhase::Began,
                                time
                            ),
                            Ok(true)
                        )
                    {
                        eprintln!("[wineglass:touch] headless press failed or beyond tick range");
                        return ExitCode::FAILURE;
                    }
                    held = Some(tap);
                    eprintln!("[wineglass:touch] pressed at tick {tick}");
                    continue;
                }
                match tap.run(&fw_state, &mut machine, time) {
                    Ok(n) => eprintln!("[wineglass:touch] headless test executed {n} guest callbacks at tick {tick}"),
                    Err(error) => {
                        eprintln!("[wineglass:touch] headless test stopped: {error}");
                        capture_guest_frame_if_requested(&fw_state);
                        return ExitCode::FAILURE;
                    }
                }
            }
            if fw_state.lock().unwrap().guest_draw_batches() > 0 {
                eprintln!("[wineglass:graphics] guest has a nonempty frame at display tick {tick}");
                if !headless && visible_warmup.is_none() {
                    break;
                }
            }
        }
    }

    if headless_audio_probe {
        let metrics = audio.metrics();
        eprintln!(
            "[AudioToolbox:PROBE] guest PCM enqueued={} nonzero={} latest_nonzero={}; no device",
            metrics.enqueued_frames, metrics.nonzero_frames, metrics.last_batch_nonzero_frames,
        );
    }

    if headless_tap.is_some() {
        eprintln!("[wineglass:touch] configured headless tap tick was not reached");
        capture_guest_frame_if_requested(&fw_state);
        return ExitCode::FAILURE;
    }

    let title = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "app".into());

    match outcome {
        Ok(out) => {
            eprintln!(
                "[wineglass:runtime] exited code={} steps={} stubs={} unregistered={}",
                out.exit_code,
                out.steps,
                out.stub_calls_total,
                out.missing_imports.len()
            );
            if bundled {
                let state = fw_state.lock().unwrap();
                if state.app_launched && state.key_window.is_none() {
                    eprintln!("[compatibility] launch blocker: UIApplicationMain returned without a key UIWindow");
                    return ExitCode::FAILURE;
                }
            }
            if headless {
                capture_guest_frame_if_requested(&fw_state);
                print!("{}", out.stdout);
                // A UIKit delegate returns BOOL for didFinishLaunching, not a process status.
                if fw_state.lock().unwrap().key_window.is_some() {
                    return ExitCode::SUCCESS;
                }
                return if out.exit_code == 0 {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::from(out.exit_code as u8)
                };
            }
            fw_state.lock().unwrap().prepare_scene_layout();
            let fw_snap = fw_state.lock().unwrap().to_scene_and_actions();
            if let Some((initial_scene, initial_actions)) = fw_snap {
                eprintln!(
                    "[wineglass:uikit] live guest UIWindow ready ({} interactive buttons)",
                    initial_actions.len()
                );
                let last_stub = out
                    .stub_log
                    .last()
                    .map(|c| format!("{} call_site=0x{:x}", c.name, c.call_site));
                let missing_imports = out.missing_imports.clone();

                // Wrap guest Machine in a single-threaded runner behind Send? Note:
                // StubHandler uses Rc<RefCell<...>> so we run Machine on a dedicated
                // worker thread communicating over mpsc channels with the UI shell!
                let (cmd_tx, cmd_rx) = guest_worker_wait::channel::<GuestUiEvent>();
                let (scene_tx, scene_rx) =
                    std::sync::mpsc::channel::<Option<wineglass_graphics::SceneNode>>();
                let fw_worker = fw_state.clone();
                let mut last_draws = match &initial_scene {
                    wineglass_graphics::SceneNode::Surface { draws, .. } => Some(draws.clone()),
                    _ => None,
                };
                let frames = last_draws
                    .is_some()
                    .then(wineglass_graphics::FrameMailbox::default);
                let worker_frames = frames.clone();
                let shutdown = Arc::new(guest_shutdown::ShutdownSignal::default());
                let worker_shutdown = shutdown.clone();
                let (close_done_tx, close_done_rx) = std::sync::mpsc::channel();
                std::thread::spawn(move || {
                    use std::sync::mpsc::RecvTimeoutError;
                    use std::time::{Duration, Instant};
                    let mut actions = initial_actions;
                    let epoch = Instant::now();
                    let mut tick_enabled = worker_frames.is_some();
                    let mut display_faulted = false;
                    let mut last_slow_tick: Option<Instant> = None;
                    let mut touch_stage_timing = input_timing::StageTiming::from_env();
                    let mut frame_sequence = 0u64;
                    let profile_slow_callbacks = tick_enabled
                        && std::env::var_os("WINEGLASS_GUEST_CALLBACK_PROFILE")
                            .is_some_and(|value| value == "1");
                    if profile_slow_callbacks {
                        machine.set_display_callback_profiling(true);
                    }
                    let mut frame_profiler = if tick_enabled {
                        wineglass_graphics::shell::frame_profile::GuestProfiler::from_env(epoch)
                    } else {
                        None
                    };
                    let resident_window =
                        std::env::var_os("WINEGLASS_EXPERIMENTAL_RESIDENT_PRESENT")
                            .is_some_and(|value| value == "1");
                    loop {
                        let closing = worker_shutdown.deadline().is_some();

                        if audio_service && !closing {
                            audio_service = refill_guest_audio(&audio, &mut machine);
                        }
                        // Deliver route changes on the guest main context,
                        // outside the FrameworkState lock, independently of display ticks.
                        for _ in 0..if closing { 0 } else { 4 } {
                            let call = fw_worker
                                .lock()
                                .unwrap()
                                .prepare_reachability_callback(epoch.elapsed().as_secs_f64());
                            let Some(call) = call else { break };
                            if let Err(error) =
                                machine.call_guest_callback(call.imp, &call.args, &[], 2_000_000)
                            {
                                eprintln!("[compatibility] reachability notifier: {error}");
                            }
                        }
                        if tick_enabled && !closing {
                            let time = display_time + epoch.elapsed().as_secs_f64();
                            let (callbacks, skipped_deadlines) = if frame_profiler.is_some() {
                                fw_worker
                                    .lock()
                                    .unwrap()
                                    .next_display_callbacks_with_skips(time)
                            } else {
                                (fw_worker.lock().unwrap().next_display_callbacks(time), 0)
                            };
                            let needs_frame = !callbacks.is_empty();
                            if needs_frame && resident_window {
                                wineglass_frameworks::set_live_resident_gpu(
                                    worker_frames
                                        .as_ref()
                                        .and_then(|frames| frames.present_gpu()),
                                );
                            }

                            if needs_frame && profile_slow_callbacks {
                                machine.begin_display_callback_profile();
                            }
                            if needs_frame && trace_resource_phases {
                                fw_worker
                                    .lock()
                                    .unwrap()
                                    .begin_resource_phase_profile(false);
                            }
                            let started = Instant::now();
                            let start_steps = machine.steps;
                            let mut attempted = 0;
                            for callback in callbacks {
                                attempted += 1;
                                let args = [callback.target, callback.selector, callback.sender];
                                let result = if let Some(timeout) = display_timeout {
                                    machine.call_guest_callback_with_timeout(
                                        callback.imp,
                                        &args,
                                        &glk_rect,
                                        timeout,
                                    )
                                } else {
                                    machine.call_guest_callback(
                                        callback.imp,
                                        &args,
                                        &glk_rect,
                                        if glk_startup {
                                            2_000_000_000
                                        } else {
                                            192_000_000
                                        },
                                    )
                                };
                                if let Err(error) = result {
                                    eprintln!("[compatibility] live display callback: {error}");
                                    tick_enabled = false;
                                    display_faulted = true;
                                    break;
                                }
                                if glk_startup {
                                    fw_worker.lock().unwrap().present_glk_view();
                                }
                            }
                            if needs_frame {
                                let elapsed = started.elapsed();
                                let slow_profile = if profile_slow_callbacks {
                                    machine.end_display_callback_profile(elapsed)
                                } else {
                                    None
                                };
                                if trace_resource_phases {
                                    report_guest_resource_phase(
                                        &fw_worker,
                                        "live_after_sequence",
                                        frame_sequence,
                                        elapsed,
                                    );
                                }
                                let previous_sequence = frame_sequence;
                                if let Some(profiler) = &mut frame_profiler {
                                    profiler.callbacks(elapsed, attempted, skipped_deadlines);
                                }
                                if elapsed > Duration::from_millis(40)
                                    && last_slow_tick
                                        .is_none_or(|last| last.elapsed() >= Duration::from_secs(2))
                                {
                                    eprintln!("[wineglass:timing] guest display callback took {:.1} ms ({} instructions)",
                                        elapsed.as_secs_f64()*1000.0, machine.steps - start_steps);
                                    last_slow_tick = Some(Instant::now());
                                }
                                let next = fw_worker.lock().unwrap().to_scene_and_actions();
                                if let Some((
                                    frame @ wineglass_graphics::SceneNode::Surface { .. },
                                    _,
                                )) = next
                                {
                                    if let wineglass_graphics::SceneNode::Surface {
                                        draws, ..
                                    } = &frame
                                    {
                                        if !last_draws
                                            .as_ref()
                                            .is_some_and(|last| Arc::ptr_eq(last, draws))
                                        {
                                            last_draws = Some(draws.clone());
                                            frame_sequence = frame_sequence.saturating_add(1);
                                            let produced_at = Instant::now();
                                            worker_frames.as_ref().unwrap().publish(
                                                wineglass_graphics::GuestFrameUpdate {
                                                    scene: frame,
                                                    sequence: frame_sequence,
                                                    produced_at,
                                                    callback_time: elapsed,
                                                },
                                            );
                                            if let Some(profiler) = &mut frame_profiler {
                                                profiler.published(produced_at);
                                            }
                                        }
                                    }
                                }
                                if let Some(report) = slow_profile {
                                    let published_sequence = (frame_sequence != previous_sequence)
                                        .then_some(frame_sequence);
                                    eprintln!(
                                        "[wineglass:guest-slow-callback] callbacks={attempted} after_sequence={previous_sequence} published_sequence={published_sequence:?} {report}"
                                    );
                                }
                            }
                        }
                        if let Some(profiler) = &mut frame_profiler {
                            profiler.report_if_due(Instant::now(), !tick_enabled);
                        }
                        let display_wait =
                            if tick_enabled {
                                let now = display_time + epoch.elapsed().as_secs_f64();
                                fw_worker.lock().unwrap().next_display_deadline(now).map(
                                    |deadline| Duration::from_secs_f64((deadline - now).max(0.0)),
                                )
                            } else {
                                None
                            };
                        // Keep audio polling as a separate shorter ceiling;
                        // it must not postpone a due display callback.
                        let wait = if audio_service {
                            let audio_poll = Duration::from_millis(5);
                            Some(display_wait.unwrap_or(audio_poll).min(audio_poll))
                        } else {
                            display_wait
                        };
                        let wait = if fw_worker.lock().unwrap().has_reachability_notifiers() {
                            let route_poll = Duration::from_secs(1);
                            Some(wait.map_or(route_poll, |deadline| deadline.min(route_poll)))
                        } else {
                            wait
                        };
                        let ev = match cmd_rx.recv(wait) {
                            Ok(ev) => ev,
                            Err(RecvTimeoutError::Timeout) => continue,
                            Err(RecvTimeoutError::Disconnected) => break,
                        };
                        match ev {
                            GuestUiEvent::GracefulClose(reply) => {
                                // A display interpreter fault can leave the guest
                                // partially modified. Do not start new callbacks.
                                let result = if display_faulted {
                                    None
                                } else {
                                    worker_shutdown.deadline().map(|deadline| {
                                        guest_shutdown::deliver(deadline, |phase| {
                                            let call = {
                                                let mut framework = fw_worker.lock().unwrap();
                                                match phase {
                                                    guest_shutdown::ClosePhase::ResignActive => framework.prepare_application_will_resign_active(),
                                                    guest_shutdown::ClosePhase::EnterBackground => framework.prepare_application_did_enter_background(),
                                                }
                                            };
                                            if let Some(call) = call {
                                                machine.call_guest_callback(
                                                    call.imp, &call.args, &[], 12_000_000,
                                                )?;
                                                Ok(true)
                                            } else {
                                                Ok(false)
                                            }
                                        })
                                    })
                                };
                                let _ = reply.send(result);
                                break;
                            }
                            GuestUiEvent::Foreground => {
                                let activation = activation_window.and_then(|expected_window| {
                                    fw_worker
                                        .lock()
                                        .unwrap()
                                        .prepare_application_did_become_active(
                                            expected_window,
                                            true,
                                        )
                                });
                                if let Some(call) = activation {
                                    match machine.call_guest_callback(call.imp, &call.args, &[], 12_000_000) {
                                        Ok(_) => eprintln!("[wineglass:uikit] guest applicationDidBecomeActive: returned"),
                                        Err(error) => eprintln!("[compatibility] guest foreground activation: {error}"),
                                    }
                                }
                            }
                            GuestUiEvent::Touch { pointer, enqueued } => {
                                let service_start =
                                    touch_stage_timing.as_ref().map(|_| Instant::now());
                                use wineglass_frameworks::GuestTouchPhase as T;
                                use wineglass_graphics::SurfacePointerPhase as P;
                                let phase = match pointer.phase {
                                    P::Down => T::Began,
                                    P::Move => T::Moved,
                                    P::Up => T::Ended,
                                    P::Cancel => T::Cancelled,
                                };
                                let call = fw_worker.lock().unwrap().prepare_touch(
                                    wineglass_frameworks::GuestTouch {
                                        phase,
                                        x: f64::from(pointer.x),
                                        y: f64::from(pointer.y),
                                        timestamp: if phase == T::Moved
                                            && pointer.received_at.is_none()
                                        {
                                            // A synthetic/overflowed move must not advance the
                                            // gesture clock beyond a subsequently received release.
                                            f64::NAN
                                        } else {
                                            input_timing::guest_touch_time(
                                                pointer.received_at,
                                                enqueued,
                                                epoch,
                                                display_time,
                                            )
                                        },
                                    },
                                );
                                let mut delivered = false;
                                if let Some(call) = call {
                                    let result = machine.call_guest_callback(
                                        call.imp,
                                        &call.args,
                                        &[],
                                        12_000_000,
                                    );
                                    delivered = result.is_ok();
                                    match result {
                                        Ok(_) if matches!(phase, T::Began | T::Ended) =>
                                            eprintln!("[wineglass:touch] guest received {phase:?} ({:.1},{:.1})",pointer.x,pointer.y),
                                        Err(err) => eprintln!("[compatibility] guest touch callback: {err}"),
                                        _ => {}
                                    }
                                }
                                fw_worker.lock().unwrap().finish_touch();
                                if let (Some(timing), Some(started)) =
                                    (&mut touch_stage_timing, service_start)
                                {
                                    timing.record(
                                        pointer,
                                        enqueued,
                                        started,
                                        Instant::now(),
                                        delivered,
                                    );
                                }
                            }
                            GuestUiEvent::Action(action_id) => {
                                if action_id == "shell:rotate" {
                                    let mut g = fw_worker.lock().unwrap();
                                    g.landscape = !g.landscape;
                                    g.prepare_scene_layout();
                                } else if let Some(act) = actions.get(&action_id).copied() {
                                    eprintln!(
                                        "[wineglass:uikit] invoking guest ARM64 IMP 0x{:x} for {action_id}",
                                        act.imp
                                    );
                                    if act.selector == 0 {
                                        machine.cpu.x[20] = act.target;
                                    }
                                    if let Err(err) = machine.call_guest(
                                        act.imp,
                                        &[act.target, act.selector, act.sender],
                                        &[],
                                        1_000_000,
                                    ) {
                                        eprintln!("[wineglass:runtime] callback error: {err}");
                                    }
                                }
                                let next = fw_worker.lock().unwrap().to_scene_and_actions();
                                if let Some((sc, acts)) = next {
                                    actions = acts;
                                    let _ = scene_tx.send(Some(sc));
                                } else {
                                    let _ = scene_tx.send(None);
                                }
                            }
                            GuestUiEvent::Text(ch) => {
                                let label = match ch {
                                    '0'..='9' => Some(ch.to_string()),
                                    '.' => Some(".".into()),
                                    '+' => Some("+".into()),
                                    '-' => Some("−".into()),
                                    '*' | 'x' | 'X' => Some("×".into()),
                                    '/' => Some("÷".into()),
                                    '%' => Some("%".into()),
                                    '=' => Some("=".into()),
                                    'c' | 'C' => Some("AC".into()),
                                    _ => None,
                                };
                                let mut triggered = false;
                                if let Some(lbl) = label {
                                    if let Some(act_id) = find_button_by_title(&fw_worker, &lbl) {
                                        if let Some(act) = actions.get(&act_id).copied() {
                                            if act.selector == 0 {
                                                machine.cpu.x[20] = act.target;
                                            }
                                            if let Err(err) = machine.call_guest(
                                                act.imp,
                                                &[act.target, act.selector, act.sender],
                                                &[],
                                                1_000_000,
                                            ) {
                                                eprintln!(
                                                    "[compatibility] keyboard callback: {err}"
                                                );
                                            }
                                            triggered = true;
                                        }
                                    }
                                }
                                if triggered {
                                    let next = fw_worker.lock().unwrap().to_scene_and_actions();
                                    if let Some((sc, acts)) = next {
                                        actions = acts;
                                        let _ = scene_tx.send(Some(sc));
                                    } else {
                                        let _ = scene_tx.send(None);
                                    }
                                } else {
                                    let _ = scene_tx.send(None);
                                }
                            }
                        }
                    }
                    if let Some(profiler) = &mut frame_profiler {
                        profiler.report_if_due(Instant::now(), true);
                    }
                });

                let tx_a = cmd_tx.clone();
                let rx_shared = Arc::new(Mutex::new(scene_rx));
                let rx_a = rx_shared.clone();
                let on_action: wineglass_graphics::SceneActionCb =
                    Arc::new(Mutex::new(move |id: &str| {
                        let _ = tx_a.send(GuestUiEvent::Action(id.to_string()));
                        rx_a.lock().unwrap().recv().ok().flatten()
                    }));
                let tx_t = cmd_tx.clone();
                let rx_t = rx_shared;
                let on_text: wineglass_graphics::SceneTextCb =
                    Arc::new(Mutex::new(move |ch: char| {
                        let _ = tx_t.send(GuestUiEvent::Text(ch));
                        rx_t.lock().unwrap().recv().ok().flatten()
                    }));

                let foreground: Option<wineglass_graphics::ForegroundSink> =
                    activation_window.map(|_| {
                        let tx = cmd_tx.clone();
                        let sink: wineglass_graphics::ForegroundSink = Arc::new(move || {
                            let _ = tx.send(GuestUiEvent::Foreground);
                        });
                        sink
                    });
                let close: wineglass_graphics::WindowCloseSink = {
                    let close_signal = shutdown.clone();
                    let close_tx = cmd_tx.clone();
                    Box::new(move || {
                        if close_signal
                            .request(std::time::Instant::now(), guest_shutdown::CLOSE_BUDGET)
                        {
                            let _ = close_tx.send(GuestUiEvent::GracefulClose(close_done_tx));
                        }
                    })
                };
                let pointer: Option<wineglass_graphics::SurfacePointerSink> =
                    frames.as_ref().map(|_| {
                        let sink: wineglass_graphics::SurfacePointerSink =
                            Arc::new(move |pointer| {
                                let _ = cmd_tx.send(GuestUiEvent::Touch {
                                    pointer,
                                    enqueued: std::time::Instant::now(),
                                });
                            });
                        sink
                    });
                let shell = wineglass_graphics::run_shell_with_guest_lifecycle(
                    wineglass_graphics::ShellConfig {
                        title,
                        subtitle: "live UIKit guest".to_string(),
                        mode: wineglass_graphics::ShellMode::GuestScene {
                            hide_status: hidden,
                            scene: initial_scene,
                            on_action,
                            on_text: Some(on_text),
                            missing_imports,
                            last_stub,
                        },
                    },
                    frames,
                    pointer,
                    foreground,
                    Some(close),
                );
                if let Some(status) = shutdown.wait(&close_done_rx) {
                    use guest_shutdown::DeliveryError;
                    use std::sync::mpsc::RecvTimeoutError;
                    match status {
                        Ok(Some(Ok(count))) => eprintln!(
                            "[wineglass:uikit] user-close lifecycle finished ({count} callbacks)"
                        ),
                        Ok(Some(Err(DeliveryError::Callback(phase, error)))) => eprintln!(
                            "[compatibility] guest user-close {} failed: {error}",
                            phase.selector()
                        ),
                        Ok(Some(Err(DeliveryError::Deadline))) | Err(RecvTimeoutError::Timeout) => {
                            eprintln!("[compatibility] guest user-close lifecycle timed out");
                        }
                        Ok(None) => eprintln!(
                            "[compatibility] guest user-close lifecycle skipped after display fault"
                        ),
                        Err(RecvTimeoutError::Disconnected) => eprintln!(
                            "[compatibility] guest worker unavailable during user-close lifecycle"
                        ),
                    }
                }
                return match shell {
                    Ok(()) => ExitCode::SUCCESS,
                    Err(e) => {
                        eprintln!("run: {e}");
                        ExitCode::from(1)
                    }
                };
            }

            let last_stub = out
                .stub_log
                .last()
                .map(|c| format!("{} call_site=0x{:x}", c.name, c.call_site));
            match wineglass_graphics::run_shell(wineglass_graphics::ShellConfig {
                title,
                subtitle: format!("guest exited ({})", out.exit_code),
                mode: wineglass_graphics::ShellMode::Guest {
                    output: out.stdout.clone(),
                    exit_code: Some(out.exit_code),
                    error: None,
                    missing_imports: out.missing_imports.clone(),
                    last_stub,
                },
            }) {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    eprintln!("run: {e}");
                    ExitCode::from(1)
                }
            }
        }
        Err(e) => {
            eprintln!(
                "[compatibility] launch blocker: {e} ({} steps, pc={:#x})",
                machine.steps, machine.cpu.pc
            );
            for imp in macho.imports.iter().filter(|_| !auto_stub) {
                if plan.missing_imports.contains(&imp.name) {
                    eprintln!(
                        "[compatibility] unresolved API {} in {}",
                        imp.name,
                        macho
                            .library_for_ordinal(imp.library_ordinal)
                            .unwrap_or("unknown image")
                    );
                }
            }
            if bundled || headless {
                return ExitCode::from(1);
            }
            let missing = plan.missing_imports.clone();
            match wineglass_graphics::run_shell(wineglass_graphics::ShellConfig {
                title,
                subtitle: "execution failed".to_string(),
                mode: wineglass_graphics::ShellMode::Guest {
                    output: String::from_utf8_lossy(&machine.stubs.stdout).into_owned(),
                    exit_code: None,
                    error: Some(e.to_string()),
                    missing_imports: missing,
                    last_stub: machine
                        .stubs
                        .log
                        .last()
                        .map(|c| format!("{} call_site=0x{:x}", c.name, c.call_site)),
                },
            }) {
                Ok(()) => ExitCode::from(1),
                Err(se) => {
                    eprintln!("run: {se}");
                    ExitCode::from(1)
                }
            }
        }
    }
}

fn doctor() -> ExitCode {
    println!("iComputer (Wineglass) doctor — phase 1\n");
    // OS / arch / compiler
    println!("os: {}", std::env::consts::OS);
    println!("arch: {}", std::env::consts::ARCH);
    println!("wineglass version: {}", env!("CARGO_PKG_VERSION"));
    match std::process::Command::new("rustc")
        .arg("--version")
        .output()
    {
        Ok(o) if o.status.success() => {
            println!("rustc: {}", String::from_utf8_lossy(&o.stdout).trim())
        }
        _ => println!("rustc: not found in PATH"),
    }
    // CPU
    let cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(0);
    println!("logical cores: {cores}");
    #[cfg(target_arch = "x86_64")]
    {
        println!("cpu model: {}", cpu_model());
        for feat in ["avx2", "avx", "sse4.2", "aes", "fma"] {
            let present = match feat {
                "avx2" => std::is_x86_feature_detected!("avx2"),
                "avx" => std::is_x86_feature_detected!("avx"),
                "sse4.2" => std::is_x86_feature_detected!("sse4.2"),
                "aes" => std::is_x86_feature_detected!("aes"),
                "fma" => std::is_x86_feature_detected!("fma"),
                _ => false,
            };
            println!("  {feat}: {}", if present { "yes" } else { "MISSING" });
        }
        println!("  AVX-512: {} (not required; floor is AVX2)", {
            // is_x86_feature_detected! has no stable avx512f gate name on all toolchains; report via cpuid leaf 7 EBX bit 16.
            {
                let r = std::arch::x86_64::__cpuid_count(7, 0);
                (r.ebx >> 16) & 1 == 1
            }
        });
    }
    // Floor/target note (informational, not a hard gate)
    println!("\nperformance floor (design target): Intel i3-8100 + RTX 2060; comfortable: Ryzen 7 5700X + RX 6700 XT");

    // Vulkan
    println!("\nvulkan:");
    match wineglass_graphics::probe_vulkan() {
        Some(info) => println!("  device: {info}"),
        None => {
            println!("  ERROR: no Vulkan device found (install mesa/nvidia Vulkan ICD + loader)");
            // Fall back to vulkaninfo text for diagnosis.
            if let Ok(o) = std::process::Command::new("vulkaninfo")
                .arg("--summary")
                .output()
            {
                let t = String::from_utf8_lossy(&o.stdout);
                for line in t
                    .lines()
                    .filter(|l| l.contains("deviceName") || l.contains("apiVersion"))
                {
                    println!("  vulkaninfo: {}", line.trim());
                }
            }
        }
    }
    if let Ok(o) = std::process::Command::new("vulkaninfo")
        .arg("--summary")
        .output()
    {
        let t = String::from_utf8_lossy(&o.stdout);
        if let Some(line) = t.lines().find(|l| l.contains("Vulkan Instance Version")) {
            println!("  instance: {}", line.trim());
        }
    }

    // Tool dependencies (fixture building)
    println!("\nfixture build tools:");
    let mut missing: Vec<&str> = Vec::new();
    for tool in ["clang", "ld64.lld", "git"] {
        let ok = std::process::Command::new(tool)
            .arg("--version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        println!(
            "  {tool}: {}",
            if ok {
                "ok"
            } else {
                "MISSING (only needed to rebuild fixtures/hello.macho)"
            }
        );
        if !ok && tool != "git" {
            missing.push(tool);
        }
    }
    missing.push(""); // silence pattern
    let _ = missing;

    // Display session (Linux)
    if std::env::consts::OS == "linux" {
        let session = std::env::var("XDG_SESSION_TYPE").unwrap_or_else(|_| "unknown".into());
        let wayland = std::env::var("WAYLAND_DISPLAY").is_ok();
        let x11 = std::env::var("DISPLAY").is_ok();
        println!("\ndisplay session: {session} wayland={wayland} x11_display={x11}");
        if !wayland && !x11 {
            println!(
                "  WARNING: no WAYLAND_DISPLAY/DISPLAY — graphical `run` will fail; use --headless"
            );
        }
    }
    ExitCode::SUCCESS
}

#[cfg(target_arch = "x86_64")]
fn cpu_model() -> String {
    if let Ok(text) = std::fs::read_to_string("/proc/cpuinfo") {
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("model name") {
                return rest.trim_start_matches([':', ' ', '\t']).trim().to_string();
            }
        }
    }
    "unknown (x86_64)".to_string()
}

#[cfg(test)]
mod startup_budget_tests {
    use super::{initial_guest_step_budget, OsStr};

    #[test]
    fn interactive_bundle_override_reserves_initializer_steps() {
        let request = Some(OsStr::new("150000000"));
        let budget = initial_guest_step_budget(true, false, false, None, request).unwrap();
        assert_eq!(budget.remaining(0), 150_000_000);
        assert_eq!(budget.remaining(8_000_000), 142_000_000);
        assert_eq!(budget.remaining(150_000_001), 0);
    }

    #[test]
    fn interactive_bundle_override_rejects_bad_values_without_clamping() {
        for value in [
            "",
            "0",
            "500000001",
            "18446744073709551616",
            " 150000000",
            "150000000 ",
            "-1",
            "+1",
            "1e8",
            "100_000_000",
            "１２",
        ] {
            assert!(
                initial_guest_step_budget(true, false, false, None, Some(OsStr::new(value)))
                    .is_err(),
                "unexpectedly accepted {value:?}",
            );
        }
        for (value, limit) in [("1", 1), ("500000000", 500_000_000)] {
            let budget =
                initial_guest_step_budget(true, false, false, None, Some(OsStr::new(value)))
                    .unwrap();
            assert_eq!(budget.remaining(0), limit);
        }
    }

    #[test]
    fn live_display_watchdog_is_opt_in_and_bounded() {
        assert_eq!(super::live_display_timeout(None), Ok(None));
        assert_eq!(
            super::live_display_timeout(Some(OsStr::new("30000"))),
            Ok(Some(std::time::Duration::from_secs(30)))
        );
        for value in ["0", "249", "60001", "unlimited", " 1000"] {
            assert!(super::live_display_timeout(Some(OsStr::new(value))).is_err());
        }
    }

    #[test]
    fn default_interactive_bundle_startup_is_capped_at_500_million_total_steps() {
        let budget = initial_guest_step_budget(true, false, false, None, None).unwrap();
        assert_eq!(budget.remaining(0), 500_000_000);
        assert_eq!(budget.remaining(8), 499_999_992);
        assert_eq!(budget.remaining(500_000_000), 0);
    }

    #[test]
    fn headless_and_unbundled_startup_keep_their_allowances() {
        let request = Some(OsStr::new("150000000"));
        for (bundled, headless, want) in [
            (true, true, 100_000_000),
            (false, true, 10_000_000),
            (false, false, 10_000_000),
        ] {
            assert_eq!(
                initial_guest_step_budget(bundled, headless, false, None, request)
                    .unwrap()
                    .remaining(8),
                want,
            );
        }
    }

    #[test]
    fn headless_audio_extension_remains_exact_and_probe_only() {
        let probe_request = Some("200000000");
        let interactive_request = Some(OsStr::new("150000000"));
        assert_eq!(
            initial_guest_step_budget(true, true, true, probe_request, interactive_request)
                .unwrap()
                .remaining(8),
            199_999_992,
        );
        for request in [None, Some("0200000000"), Some("200000001"), Some("0")] {
            assert_eq!(
                initial_guest_step_budget(true, true, true, request, interactive_request)
                    .unwrap()
                    .remaining(8),
                100_000_000,
            );
        }
        assert_eq!(
            initial_guest_step_budget(true, true, false, probe_request, None)
                .unwrap()
                .remaining(8),
            100_000_000,
        );
        assert_eq!(
            initial_guest_step_budget(true, false, true, probe_request, None)
                .unwrap()
                .remaining(8),
            499_999_992,
        );
        assert_eq!(
            initial_guest_step_budget(false, true, true, probe_request, None)
                .unwrap()
                .remaining(8),
            10_000_000,
        );
    }
}
