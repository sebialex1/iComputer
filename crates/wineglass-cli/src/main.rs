// iComputer / Wineglass CLI.
//
// The user-facing product is the graphical app window (`run` without
// `--headless`). Terminal output is debug logging only.

mod bundle;
mod launcher;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::{Arc, Mutex};

enum GuestUiEvent {
    Action(String),
    Text(char),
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

fn run_cmd(args: &[String]) -> ExitCode {
    let headless = args.iter().any(|a| a == "--headless");
    let allow_local_network = args.iter().any(|a| a == "--allow-local-network");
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
    let bundled = container.is_some();
    let hidden = container.as_ref().is_some_and(|c| c.hidden);
    let landscape =
        container.as_ref().is_some_and(|c| c.landscape) || args.iter().any(|a| a == "--landscape");
    eprintln!("[screen] landscape={landscape} status_bar_hidden={hidden}");
    fw_state.lock().unwrap().landscape = landscape;
    fw_state.lock().unwrap().container = container;
    fw_state.lock().unwrap().network_policy.allow_local_network = allow_local_network;
    let mut stubs = wineglass_runtime::StubRegistry::with_builtins();
    wineglass_frameworks::install_framework_stubs(&mut stubs, fw_state.clone());

    let plan = match wineglass_loader::build_plan(&macho, &stubs) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("[wineglass:loader] {e}");
            return ExitCode::from(2);
        }
    };
    eprintln!(
        "[wineglass:loader] load plan for {}:\n{}",
        path.display(),
        plan.describe()
    );

    let mut machine = match wineglass_loader::load(&macho, &data, stubs) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("[wineglass:loader] {e}");
            return ExitCode::from(2);
        }
    };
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
    let budget = if bundled { 100_000_000 } else { 10_000_000 };
    let outcome =
        wineglass_loader::initialize(&macho, &mut machine).and_then(|_| machine.run(budget));
    let title = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "app".into());

    match outcome {
        Ok(out) => {
            eprintln!(
                "[wineglass:runtime] exited code={} steps={} stubs={} missing={:?}",
                out.exit_code,
                out.steps,
                out.stub_log.len(),
                out.missing_imports
            );
            if bundled {
                let state = fw_state.lock().unwrap();
                if state.app_launched && state.key_window.is_none() {
                    eprintln!("[compatibility] launch blocker: UIApplicationMain returned without a key UIWindow");
                    return ExitCode::FAILURE;
                }
            }
            if headless {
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
                let (cmd_tx, cmd_rx) = std::sync::mpsc::channel::<GuestUiEvent>();
                let (scene_tx, scene_rx) =
                    std::sync::mpsc::channel::<Option<wineglass_graphics::SceneNode>>();
                let fw_worker = fw_state.clone();
                std::thread::spawn(move || {
                    let mut actions = initial_actions;
                    while let Ok(ev) = cmd_rx.recv() {
                        match ev {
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
                });

                let tx_a = cmd_tx.clone();
                let rx_shared = Arc::new(Mutex::new(scene_rx));
                let rx_a = rx_shared.clone();
                let on_action: wineglass_graphics::SceneActionCb =
                    Arc::new(Mutex::new(move |id: &str| {
                        let _ = tx_a.send(GuestUiEvent::Action(id.to_string()));
                        rx_a.lock().unwrap().recv().ok().flatten()
                    }));
                let tx_t = cmd_tx;
                let rx_t = rx_shared;
                let on_text: wineglass_graphics::SceneTextCb =
                    Arc::new(Mutex::new(move |ch: char| {
                        let _ = tx_t.send(GuestUiEvent::Text(ch));
                        rx_t.lock().unwrap().recv().ok().flatten()
                    }));

                return match wineglass_graphics::run_shell(wineglass_graphics::ShellConfig {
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
                }) {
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
            for imp in &macho.imports {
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
