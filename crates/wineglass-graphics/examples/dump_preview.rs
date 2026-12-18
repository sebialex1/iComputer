//! Render the phone shell screens offscreen via Vulkan and write PPM images.
//! Usage: cargo run -p wineglass-graphics --example dump_preview -- <out_dir>

use std::fs::File;
use std::io::Write;
use std::path::PathBuf;
use wineglass_graphics::{
    render_offscreen_rgba, ShellConfig, ShellMode, PHONE_HEIGHT, PHONE_WIDTH,
};

fn write_ppm(path: &PathBuf, width: u32, height: u32, rgba: &[u8]) {
    let mut f = File::create(path).expect("create ppm");
    writeln!(f, "P6\n{width} {height}\n255").unwrap();
    let mut rgb = Vec::with_capacity((width * height * 3) as usize);
    for px in rgba.chunks_exact(4) {
        rgb.extend_from_slice(&px[..3]);
    }
    f.write_all(&rgb).unwrap();
}

fn main() {
    let out_dir = std::env::args()
        .nth(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    std::fs::create_dir_all(&out_dir).unwrap();
    let w = PHONE_WIDTH as u32;
    let h = PHONE_HEIGHT as u32;

    let calc_rgba = render_offscreen_rgba(
        ShellConfig {
            title: "StandardCalculator (preview)".into(),
            subtitle: String::new(),
            mode: ShellMode::CalculatorPreview,
        },
        w,
        h,
        true,
    )
    .expect("render calculator");
    let p = out_dir.join("calc.ppm");
    write_ppm(&p, w, h, &calc_rgba);
    println!("wrote {}", p.display());

    let guest_rgba = render_offscreen_rgba(
        ShellConfig {
            title: "hello.macho".into(),
            subtitle: String::new(),
            mode: ShellMode::Guest {
                output: "hello from iOS\n".into(),
                exit_code: Some(0),
                error: None,
                missing_imports: vec![],
                last_stub: Some("_write call_site=0x100004010".into()),
            },
        },
        w,
        h,
        true,
    )
    .expect("render hello");
    let p = out_dir.join("hello.ppm");
    write_ppm(&p, w, h, &guest_rgba);
    println!("wrote {}", p.display());
}
