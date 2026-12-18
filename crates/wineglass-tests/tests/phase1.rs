use std::sync::{Arc, Mutex};
use wineglass_graphics::{CalcCore, CalcKey};
use wineglass_loader::{build_plan, load};
use wineglass_macho::parse;
use wineglass_runtime::{memory::GuestMemory, StubRegistry};
use wineglass_tests::load_fixture;

fn hello_machine() -> wineglass_runtime::Machine {
    let data = load_fixture("hello.macho");
    let macho = parse(&data).expect("fixture parses");
    let state = Arc::new(Mutex::new(wineglass_frameworks::FrameworkState::new()));
    let mut stubs = StubRegistry::with_builtins();
    wineglass_frameworks::install_framework_stubs(&mut stubs, state);
    load(&macho, &data, stubs).expect("fixture loads")
}

#[test]
fn fixture_inspect_plan() {
    let data = load_fixture("hello.macho");
    let m = parse(&data).unwrap();
    assert_eq!(m.cpu_type, 0x0100_000C, "arm64");
    assert!(m.segments.iter().any(|s| s.name == "__TEXT"));
    assert!(m.sections.iter().any(|s| s.name == "__text"));
    assert!(m.entry_point.is_some());
    assert!(
        m.import_names().iter().any(|n| *n == "_write"),
        "{:?}",
        m.imports
    );
    let stubs = StubRegistry::with_builtins();
    let plan = build_plan(&m, &stubs).unwrap();
    assert!(plan
        .resolved_imports
        .iter()
        .any(|r| r.name == "_write" && r.known));
    assert!(plan.missing_imports.iter().all(|n| n != "_write"));
}

#[test]
fn hello_world_executes() {
    let mut machine = hello_machine();
    let out = machine.run(1_000_000).expect("hello fixture runs");
    assert_eq!(out.exit_code, 0);
    assert_eq!(out.stdout, "hello from iOS\n");
    assert!(
        out.stub_log.iter().any(|c| c.name == "_write"),
        "{:?}",
        out.stub_log
    );
}

#[test]
fn unknown_import_fails_with_name_and_callsite() {
    // A stub address with no registered handler must fail precisely.
    let mut mem = GuestMemory::new();
    mem.map_region(0x1000, 0x1000);
    let mut reg = StubRegistry::with_builtins();
    let result = reg.dispatch("_no_such_symbol_xyz", [0; 8], 0x5000, 0x5000, 0, &mut mem);
    assert!(
        result.is_none(),
        "unknown import must not dispatch silently"
    );
    // …and through the machine: jumping at a missing stub errors by name.
    let data = load_fixture("hello.macho");
    let macho = parse(&data).unwrap();
    let mut stubs = StubRegistry::new(); // NO builtins: _write is unknown now
                                         // Force the machine pc onto the _write stub slot by running with an
                                         // empty registry — dispatch fails with UnknownImport{_write}.
    let mut machine = load(
        &macho,
        &data,
        std::mem::replace(&mut stubs, StubRegistry::new()),
    )
    .unwrap();
    let err = machine.run(1_000_000).unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("_write"),
        "error should name the symbol: {msg}"
    );
    assert!(
        msg.contains("0x"),
        "error should include a call site: {msg}"
    );
}

#[test]
fn cfixture_executes_with_heap_and_printf() {
    let data = load_fixture("cfixture.macho");
    let macho = parse(&data).expect("cfixture parses");
    let state = Arc::new(Mutex::new(wineglass_frameworks::FrameworkState::new()));
    let mut stubs = StubRegistry::with_builtins();
    wineglass_frameworks::install_framework_stubs(&mut stubs, state);
    let mut machine = load(&macho, &data, stubs).expect("cfixture loads");
    let out = machine.run(1_000_000).expect("cfixture runs");
    assert_eq!(out.exit_code, 7);
    assert_eq!(
        out.stdout,
        "hello fixture world\nsum=42 product=49 quotient=21 len=19\ncalc ok\n"
    );
    assert!(out.missing_imports.is_empty(), "{:?}", out.missing_imports);
}

#[test]
fn standard_calculator_core_math() {
    // Compatibility Target 001 arithmetic, exercised through the same
    // CalcCore the shell preview uses (guest behaviour arrives phase 4).
    let mut c = CalcCore::new();
    for k in [
        CalcKey::Digit(1),
        CalcKey::Digit(2),
        CalcKey::Add,
        CalcKey::Digit(3),
        CalcKey::Equals,
    ] {
        c.press(k);
    }
    assert_eq!(c.display(), "15");
    c.press(CalcKey::Clear);
    for k in [
        CalcKey::Digit(8),
        CalcKey::Divide,
        CalcKey::Digit(2),
        CalcKey::Equals,
    ] {
        c.press(k);
    }
    assert_eq!(c.display(), "4");
}

#[test]
fn real_guest_calculator_runs_arm64_callbacks_end_to_end() {
    use wineglass_graphics::SceneNode;

    let data = load_fixture("calc_guest.macho");
    let macho = parse(&data).expect("calc_guest parses");
    let state = Arc::new(Mutex::new(wineglass_frameworks::FrameworkState::new()));
    let mut stubs = StubRegistry::with_builtins();
    wineglass_frameworks::install_framework_stubs(&mut stubs, state.clone());
    let mut machine = load(&macho, &data, stubs).expect("calc_guest loads");
    let out = machine.run(1_000_000).expect("calc_guest main() runs");
    assert_eq!(out.exit_code, 0);
    assert!(out.missing_imports.is_empty(), "{:?}", out.missing_imports);
    assert!(state.lock().unwrap().app_launched);

    fn find_label(node: &SceneNode) -> Option<String> {
        match node {
            SceneNode::Label { text, .. } => Some(text.clone()),
            SceneNode::View { children, .. } => children.iter().find_map(find_label),
            _ => None,
        }
    }
    fn find_btn_action(node: &SceneNode, title: &str) -> Option<String> {
        match node {
            SceneNode::Button {
                title: t, action, ..
            } if t == title => Some(action.clone()),
            SceneNode::View { children, .. } => {
                children.iter().find_map(|c| find_btn_action(c, title))
            }
            _ => None,
        }
    }

    let (scene0, actions0) = state
        .lock()
        .unwrap()
        .to_scene_and_actions()
        .expect("guest created live UIWindow");
    assert_eq!(
        actions0.len(),
        19,
        "expected 19 real UIButtons with guest IMPs"
    );
    assert_eq!(find_label(&scene0).as_deref(), Some("0"));

    // Tap sequence helper: invokes the REAL guest ARM64 `onButton:` IMP!
    let mut tap = |titles: &[&str]| -> String {
        for title in titles {
            let (scene, actions) = state.lock().unwrap().to_scene_and_actions().expect("scene");
            let act_id = find_btn_action(&scene, title)
                .unwrap_or_else(|| panic!("missing guest button {title:?}"));
            let act = actions[&act_id];
            assert_ne!(act.imp, 0, "button {title:?} must bind a real guest IMP");
            machine
                .call_guest(
                    act.imp,
                    &[act.target, act.selector, act.sender],
                    &[],
                    1_000_000,
                )
                .unwrap_or_else(|e| panic!("guest callback for {title:?} failed: {e}"));
        }
        let (scene, _) = state.lock().unwrap().to_scene_and_actions().unwrap();
        find_label(&scene).unwrap()
    };

    assert_eq!(tap(&["1", "2", "+", "3", "="]), "15");
    assert_eq!(tap(&["AC"]), "0");
    assert_eq!(tap(&["8", "÷", "2", "="]), "4");
    assert_eq!(tap(&["AC"]), "0");
    assert_eq!(tap(&["6", "×", "7", "="]), "42");
    assert_eq!(tap(&["AC"]), "0");
    assert_eq!(tap(&["9", "−", "4", "="]), "5");
    assert_eq!(tap(&["AC"]), "0");
    assert_eq!(tap(&["5", "0", "%"]), "0.5");
    assert_eq!(tap(&["AC"]), "0");
    assert_eq!(tap(&["5", "±"]), "-5");
    assert_eq!(tap(&["AC"]), "0");
    assert_eq!(tap(&["1", ".", "5", "+", "2", ".", "5", "="]), "4");
    assert_eq!(tap(&["AC"]), "0");
    assert_eq!(tap(&["5", "÷", "0", "="]), "Error");
    assert_eq!(tap(&["AC"]), "0");
}

#[test]
fn host_probe_reports_real_time_and_battery() {
    let data = load_fixture("host_probe.macho");
    let macho = parse(&data).expect("host_probe parses");
    let state = Arc::new(Mutex::new(wineglass_frameworks::FrameworkState::new()));
    let mut stubs = StubRegistry::with_builtins();
    wineglass_frameworks::install_framework_stubs(&mut stubs, state);
    let mut machine = load(&macho, &data, stubs).expect("host_probe loads");
    let out = machine.run(1_000_000).expect("host_probe runs");
    assert_eq!(out.exit_code, 0, "stdout: {}", out.stdout);
    assert!(out.missing_imports.is_empty(), "{:?}", out.missing_imports);

    let host_now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let unix_line = out
        .stdout
        .lines()
        .find(|l| l.starts_with("unix_time="))
        .expect("unix_time line");
    let guest_now: i64 = unix_line
        .split_whitespace()
        .next()
        .unwrap()
        .strip_prefix("unix_time=")
        .unwrap()
        .parse()
        .unwrap();
    assert!(
        (host_now - guest_now).abs() <= 10,
        "guest time {guest_now} too far from host time {host_now}"
    );
    assert!(out.stdout.contains("battery_level="));
    assert!(out.stdout.contains("battery_state="));
    assert!(out.stdout.contains("nsdate_ts="));
}

#[test]
fn urlsession_mediated_http_respects_local_network_policy() {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        if let Ok((mut s, _)) = listener.accept() {
            let mut buf = [0u8; 512];
            let _ = s.read(&mut buf);
            let body = "wineglass-host-net-ok";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = s.write_all(resp.as_bytes());
        }
    });

    let run_url_session = |allow_local: bool| {
        let state = Arc::new(Mutex::new(wineglass_frameworks::FrameworkState::new()));
        state.lock().unwrap().network_policy.allow_local_network = allow_local;
        let mut reg = StubRegistry::with_builtins();
        wineglass_frameworks::install_framework_stubs(&mut reg, state.clone());
        let mut mem = GuestMemory::new();
        mem.map_region(0x1000, 0x1000);
        let url = format!("http://127.0.0.1:{port}/status\0");
        mem.write_bytes(0x1000, url.as_bytes()).unwrap();

        let nsurl_cls = state.lock().unwrap().objc.class_handle("NSURL").unwrap();
        let url_sel = state.lock().unwrap().objc.intern_selector("URLWithString:");
        let sess_cls = state
            .lock()
            .unwrap()
            .objc
            .class_handle("NSURLSession")
            .unwrap();
        let shared_sel = state.lock().unwrap().objc.intern_selector("sharedSession");
        let task_sel = state
            .lock()
            .unwrap()
            .objc
            .intern_selector("dataTaskWithURL:");
        let resume_sel = state.lock().unwrap().objc.intern_selector("resume");

        let wineglass_runtime::stubs::StubOutcome::Return(url_obj) = reg
            .dispatch(
                "objc_msgSend",
                [nsurl_cls, url_sel, 0x1000, 0, 0, 0, 0, 0],
                0,
                0,
                0,
                &mut mem,
            )
            .unwrap()
        else {
            panic!("URLWithString:")
        };
        let wineglass_runtime::stubs::StubOutcome::Return(sess_obj) = reg
            .dispatch(
                "objc_msgSend",
                [sess_cls, shared_sel, 0, 0, 0, 0, 0, 0],
                0,
                0,
                0,
                &mut mem,
            )
            .unwrap()
        else {
            panic!("sharedSession")
        };
        let wineglass_runtime::stubs::StubOutcome::Return(task_obj) = reg
            .dispatch(
                "objc_msgSend",
                [sess_obj, task_sel, url_obj, 0, 0, 0, 0, 0],
                0,
                0,
                0,
                &mut mem,
            )
            .unwrap()
        else {
            panic!("dataTaskWithURL:")
        };
        reg.dispatch(
            "objc_msgSend",
            [task_obj, resume_sel, 0, 0, 0, 0, 0, 0],
            0,
            0,
            0,
            &mut mem,
        )
        .unwrap();
        (state, task_obj)
    };

    // 1. Default policy blocks localhost and records NSError
    let (st_blocked, t_blocked) = run_url_session(false);
    {
        let g = st_blocked.lock().unwrap();
        let (_, rid, did, eid, _) = g.tasks[&t_blocked];
        assert_eq!(rid, 0);
        assert_eq!(did, 0);
        assert_ne!(eid, 0, "blocked request must return NSError");
    }

    // 2. With allow_local_network=true, receives HTTP 200 and exact body
    let (st_ok, t_ok) = run_url_session(true);
    {
        let g = st_ok.lock().unwrap();
        let (_, rid, did, eid, _) = g.tasks[&t_ok];
        assert_eq!(eid, 0);
        assert_eq!(g.responses[&rid].0, 200);
        assert_eq!(
            String::from_utf8_lossy(&g.data_blobs[&did]),
            "wineglass-host-net-ok"
        );
    }
    let _ = server.join();
}
