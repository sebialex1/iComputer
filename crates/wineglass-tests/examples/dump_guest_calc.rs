//! Load the real ARM64 Mach-O `fixtures/calc_guest.macho`, execute `main()`,
//! tap `1`, `2`, `+`, `3`, `=` via real guest ARM64 callbacks, and render the
//! live UIKit `SceneNode` tree offscreen via Vulkan to PPM.

use std::fs::File;
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use wineglass_graphics::{
    render_offscreen_rgba, SceneActionCb, SceneNode, ShellConfig, ShellMode, PHONE_HEIGHT,
    PHONE_WIDTH,
};
use wineglass_loader::load;
use wineglass_macho::parse;
use wineglass_runtime::StubRegistry;
use wineglass_tests::load_fixture;

fn find_btn(node: &SceneNode, title: &str) -> Option<String> {
    match node {
        SceneNode::Button {
            title: t, action, ..
        } if t == title => Some(action.clone()),
        SceneNode::View { children, .. } => children.iter().find_map(|c| find_btn(c, title)),
        _ => None,
    }
}

fn write_ppm(path: &PathBuf, w: u32, h: u32, rgba: &[u8]) {
    let mut f = File::create(path).unwrap();
    writeln!(f, "P6\n{w} {h}\n255").unwrap();
    let mut rgb = Vec::with_capacity((w * h * 3) as usize);
    for px in rgba.chunks_exact(4) {
        rgb.extend_from_slice(&px[..3]);
    }
    f.write_all(&rgb).unwrap();
}

fn main() {
    let out_path = std::env::args()
        .nth(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("guest_calc_15.ppm"));

    let data = load_fixture("calc_guest.macho");
    let macho = parse(&data).unwrap();
    let state = Arc::new(Mutex::new(wineglass_frameworks::FrameworkState::new()));
    let mut stubs = StubRegistry::with_builtins();
    wineglass_frameworks::install_framework_stubs(&mut stubs, state.clone());
    let mut machine = load(&macho, &data, stubs).unwrap();
    machine.run(1_000_000).unwrap();

    for key in ["1", "2", "+", "3", "="] {
        let (scene, actions) = state.lock().unwrap().to_scene_and_actions().unwrap();
        let act_id = find_btn(&scene, key).unwrap();
        let act = actions[&act_id];
        machine
            .call_guest(
                act.imp,
                &[act.target, act.selector, act.sender],
                &[],
                1_000_000,
            )
            .unwrap();
    }

    let (scene, _) = state.lock().unwrap().to_scene_and_actions().unwrap();
    let noop: SceneActionCb = Arc::new(Mutex::new(|_: &str| None));
    let w = PHONE_WIDTH as u32;
    let h = PHONE_HEIGHT as u32;
    let rgba = render_offscreen_rgba(
        ShellConfig {
            title: "calc_guest.macho".into(),
            subtitle: "live UIKit guest".into(),
            mode: ShellMode::GuestScene {
                hide_status: false,
                scene,
                on_action: noop,
                on_text: None,
                missing_imports: vec![],
                last_stub: None,
            },
        },
        w,
        h,
        true,
    )
    .unwrap();
    write_ppm(&out_path, w, h, &rgba);
    println!("wrote {}", out_path.display());
}
