use std::sync::{Arc, Mutex};
use wineglass_frameworks::{FrameworkState, ViewKind};

// External Release build from the fixture workflow. Never check it in.
#[test]
#[ignore = "set STANDARD_CALCULATOR to the unsigned arm64 executable"]
fn standard_calculator() {
    let data = std::fs::read(std::env::var_os("STANDARD_CALCULATOR").unwrap()).unwrap();
    let macho = wineglass_macho::parse(&data).unwrap();
    let state = Arc::new(Mutex::new(FrameworkState::new()));
    let mut stubs = wineglass_runtime::StubRegistry::with_builtins();
    wineglass_frameworks::install_framework_stubs(&mut stubs, state.clone());
    let mut machine = wineglass_loader::load(&macho, &data, stubs).unwrap();
    machine.run(10_000_000).unwrap();
    state.lock().unwrap().prepare_scene_layout();
    for (x, y, expected) in [
        (58., 444., "7"),
        (332., 640., "7"),
        (149., 444., "8"),
        (332., 737., "15"),
        (149., 347., "0"),
        (58., 444., "7"),
        (149., 444., "78"),
        (58., 347., "7"),
        (241., 737., "7."),
        (149., 444., "7.8"),
        (241., 737., "7.8"),
    ] {
        let (scene, actions) = state.lock().unwrap().to_scene_and_actions().unwrap();
        assert_eq!(actions.len(), 20);
        let a = actions[scene.hit_button(x, y).expect("missing keypad hit")];
        if a.selector == 0 {
            machine.cpu.x[20] = a.target;
        }
        machine
            .call_guest(a.imp, &[a.target, a.selector, a.sender], &[], 1_000_000)
            .unwrap();
        let g = state.lock().unwrap();
        let mut labels: Vec<_> = g
            .views
            .values()
            .filter(|v| v.kind == ViewKind::Label)
            .collect();
        labels.sort_by(|a, b| b.font_size.total_cmp(&a.font_size));
        assert_eq!(labels[0].text, expected);
        if expected == "15" {
            assert_eq!(labels[1].text, "7+8");
        }
        if expected == "0" {
            assert!(labels[1].text.is_empty());
        }
    }
}
