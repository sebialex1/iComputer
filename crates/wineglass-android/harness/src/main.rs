//! Offscreen screenshots of the Android launcher UI.
//!
//! The real `launcher_ui.rs` and its `launcher/` modules are compiled into this
//! binary unchanged; only the host-facing pieces (`Data`, `Log`, `wlog!`,
//! `PickOutcome`) are stubbed, because the real ones need the Android activity.
//! Each frame is painted with egui-wgpu into an offscreen texture, read back
//! and written as a PNG, so the images show what the phone would show.

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

// ---------------------------------------------------------------- host stubs

pub mod appdata {
    use std::path::PathBuf;
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;

    #[derive(Clone)]
    pub struct Paths {
        pub files: PathBuf,
        pub apps: PathBuf,
        pub logs: PathBuf,
        pub import: PathBuf,
    }

    impl Paths {
        pub fn log_file(&self) -> PathBuf {
            self.logs.join("wineglass.log")
        }
    }

    #[derive(Clone)]
    pub struct Data {
        pub paths: Paths,
        pub log: crate::logfile::Log,
        pub wake: Arc<AtomicBool>,
    }
}

pub mod logfile {
    use std::path::PathBuf;

    /// Writes to the same log file the real launcher writes, so the in-app
    /// viewer, Copy/Share and Clear act on real content in these screenshots.
    #[derive(Clone)]
    pub struct Log {
        pub path: PathBuf,
    }

    impl Log {
        pub fn new(path: PathBuf) -> Self {
            Self { path }
        }

        pub fn append(&self, line: &str) {
            use std::io::Write;
            if let Some(parent) = self.path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            if let Ok(mut file) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.path)
            {
                let _ = writeln!(file, "{line}");
            }
        }
    }
}

#[macro_export]
macro_rules! wlog {
    ($log:expr, $($arg:tt)*) => {{
        ($log).append(&format!($($arg)*));
    }};
}

pub mod intent {
    use std::path::PathBuf;

    #[allow(dead_code)]
    #[allow(dead_code)]
    pub enum PickOutcome {
        Imported(PathBuf),
        Cancelled,
        Failed(String),
        Folder {
            imported: usize,
            failed: usize,
            label: String,
            tree: String,
            detail: String,
        },
    }
}

#[path = "../../src/launcher_ui.rs"]
#[allow(dead_code, unused_imports)]
mod launcher_ui;

// ------------------------------------------------------------------- fixtures

fn write_png(path: &Path, width: u32, height: u32, pixels: &[u8]) -> anyhow::Result<()> {
    use anyhow::Context;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    let file = File::create(path).with_context(|| format!("write {}", path.display()))?;
    let mut encoder = png::Encoder::new(file, width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header()?;
    writer.write_image_data(pixels)?;
    Ok(())
}

/// A soft two-tone icon with a diagonal highlight, drawn the way an app icon
/// looks at home-screen size.
fn icon_png(path: &Path, from: (u8, u8, u8), to: (u8, u8, u8)) -> anyhow::Result<()> {
    let side = 180u32;
    let mut pixels = Vec::with_capacity((side * side * 4) as usize);
    for y in 0..side {
        for x in 0..side {
            let fx = x as f32 / (side - 1) as f32;
            let fy = y as f32 / (side - 1) as f32;
            let t = (fx * 0.65 + fy * 0.35).clamp(0.0, 1.0);
            let blend = |a: u8, b: u8| (a as f32 * (1.0 - t) + b as f32 * t) as u8;
            let mut r = blend(from.0, to.0) as f32;
            let mut g = blend(from.1, to.1) as f32;
            let mut b = blend(from.2, to.2) as f32;
            let dx = fx - 0.28;
            let dy = fy - 0.22;
            let glow = (1.0 - ((dx * dx + dy * dy) * 7.0)).clamp(0.0, 1.0) * 0.45;
            r += (255.0 - r) * glow;
            g += (255.0 - g) * glow;
            b += (255.0 - b) * glow;
            pixels.extend_from_slice(&[r as u8, g as u8, b as u8, 255]);
        }
    }
    write_png(path, side, side, &pixels)
}

fn make_ipa(
    path: &Path,
    bundle: &str,
    display: &str,
    id: &str,
    version: &str,
    colors: ((u8, u8, u8), (u8, u8, u8)),
) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let icon_path = path.with_extension("icon.png");
    icon_png(&icon_path, colors.0, colors.1)?;
    let icon = fs::read(&icon_path)?;
    fs::remove_file(&icon_path)?;

    let mut dict = plist::Dictionary::new();
    dict.insert("CFBundleDisplayName".into(), display.into());
    dict.insert("CFBundleName".into(), bundle.into());
    dict.insert("CFBundleIdentifier".into(), id.into());
    dict.insert("CFBundleShortVersionString".into(), version.into());
    dict.insert("CFBundleVersion".into(), "1".into());
    dict.insert("CFBundleExecutable".into(), bundle.into());
    let mut plist_xml = Vec::new();
    plist::Value::Dictionary(dict).to_writer_xml(&mut plist_xml)?;

    let file = File::create(path)?;
    let mut zip = zip::ZipWriter::new(file);
    let options: zip::write::FileOptions<'_, ()> =
        zip::write::FileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    zip.start_file(format!("Payload/{bundle}.app/Info.plist"), options)?;
    zip.write_all(&plist_xml)?;
    zip.start_file(format!("Payload/{bundle}.app/AppIcon60x60@2x.png"), options)?;
    zip.write_all(&icon)?;
    zip.start_file(format!("Payload/{bundle}.app/{bundle}"), options)?;
    zip.write_all(&vec![0u8; 4096 + (bundle.len() * 700)])?;
    zip.finish()?;
    Ok(())
}

fn fixture_root() -> PathBuf {
    std::env::temp_dir().join("wineglass-launcher-preview")
}

const FIXTURES: [(&str, &str, &str, &str, ((u8, u8, u8), (u8, u8, u8))); 9] = [
    (
        "Block Drop",
        "block-drop",
        "com.example.blockdrop",
        "1.0",
        ((58, 132, 255), (16, 28, 64)),
    ),
    (
        "Delta",
        "delta",
        "com.example.delta",
        "2.0",
        ((43, 189, 142), (12, 58, 42)),
    ),
    (
        "Geometry Dash",
        "geometry-dash",
        "com.example.geometry",
        "3.0",
        ((249, 177, 48), (74, 35, 16)),
    ),
    (
        "Notes",
        "notes",
        "com.example.notes",
        "1.2",
        ((187, 87, 219), (48, 20, 61)),
    ),
    ("Stack", "stack", "com.example.stack", "1.0", ((230, 80, 70), (70, 16, 20))),
    ("Orbit", "orbit", "com.example.orbit", "1.1", ((70, 200, 220), (14, 52, 66))),
    ("Chess", "chess", "com.example.chess", "4.0", ((190, 160, 110), (50, 38, 22))),
    ("Pixel Farm", "pixel-farm", "com.example.farm", "2.3", ((140, 200, 70), (34, 56, 16))),
    ("Tempo", "tempo", "com.example.tempo", "1.0", ((240, 120, 170), (72, 22, 44))),
];

fn fixtures(root: &Path, count: usize) -> anyhow::Result<appdata::Paths> {
    let paths = appdata::Paths {
        files: root.join("files"),
        apps: root.join("apps"),
        logs: root.join("files/logs"),
        import: root.join("import"),
    };
    for dir in [&paths.files, &paths.apps, &paths.logs, &paths.import] {
        fs::create_dir_all(dir)?;
    }
    fs::write(
        paths.log_file(),
        "wineglass android starting\nlibrary scanned: preview bundles\n",
    )?;
    let mut plan: Vec<(PathBuf, &str)> = Vec::new();
    let apps = [0usize, 1, 2, 3];
    match count {
        1 => plan.push((paths.apps.join("Block Drop.ipa"), "Block Drop")),
        4 => {
            for (slot, real) in apps.iter().enumerate() {
                plan.push((
                    paths.apps.join(format!("app-{slot}.ipa")),
                    FIXTURES[*real].0,
                ));
            }
        }
        _ => {
            for (i, fixture) in FIXTURES.iter().enumerate() {
                let path = match i {
                    0..=4 => paths.apps.join(format!("app-{i}.ipa")),
                    5..=7 => paths.apps.join("TestFlight Builds").join(format!("build-{i}.ipa")),
                    _ => paths.import.join("side load.ipa"),
                };
                plan.push((path, fixture.0));
            }
        }
    }
    for (destination, display) in plan {
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent)?;
        }
        let (name, bundle, id, version, colors) = FIXTURES.iter().find(|f| f.0 == display).unwrap();
        make_ipa(&destination, bundle, name, id, version, *colors)?;
    }
    Ok(paths)
}

// --------------------------------------------------------------------- render

enum Step {
    Tap(f32, f32),
    Scroll(f32),
    LongPress(f32, f32),
    Reloaded,
}

fn pointer(pos: egui::Pos2, press: Option<bool>) -> Vec<egui::Event> {
    let mut events = vec![egui::Event::PointerMoved(pos)];
    if let Some(pressed) = press {
        events.push(egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        });
    }
    events
}

fn render_image(
    data: appdata::Data,
    width: u32,
    height: u32,
    ppp: f32,
    steps: &[Step],
    out: &Path,
) -> anyhow::Result<String> {
    let logical = egui::vec2(width as f32 / ppp, height as f32 / ppp);
    let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, logical);
    let mut action_log: Vec<String> = Vec::new();

    // A real host owns the GPU: textures uploaded as each frame produces them.
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
        backends: wgpu::Backends::VULKAN,
        ..Default::default()
    });
    let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: wgpu::PowerPreference::HighPerformance,
        force_fallback_adapter: false,
        compatible_surface: None,
    }))
    .ok_or_else(|| anyhow::anyhow!("no Vulkan adapter available for offscreen rendering"))?;
    let (device, queue) = pollster::block_on(adapter.request_device(
        &wgpu::DeviceDescriptor {
            label: Some("launcher-shot"),
            required_features: wgpu::Features::empty(),
            required_limits: wgpu::Limits::default(),
        },
        None,
    ))
    .map_err(|e| anyhow::anyhow!("device unavailable: {e}"))?;

    let format = wgpu::TextureFormat::Rgba8UnormSrgb;
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("launcher-shot-target"),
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

    let mut launcher = launcher_ui::LauncherUi::new(data);
    let mut time = 0.0f64;

    let frame = |launcher: &mut launcher_ui::LauncherUi,
                 events: Vec<egui::Event>,
                 time: f64,
                 renderer: &mut egui_wgpu::Renderer,
                 device: &wgpu::Device,
                 queue: &wgpu::Queue,
                 action_log: &mut Vec<String>|
     -> (egui::Context, egui::FullOutput) {
        let raw = egui::RawInput {
            screen_rect: Some(screen),
            time: Some(time),
            events,
            ..Default::default()
        };
        let (ctx, output, action) = launcher.frame(raw, [width, height], ppp);
        if let Some(action) = action {
            action_log.push(match action {
                launcher_ui::Action::Launch(path) => format!("launch {}", path.display()),
                launcher_ui::Action::ImportIpa => "import".into(),
                launcher_ui::Action::PickFolder => "pick folder".into(),
                launcher_ui::Action::CopyText(text) => format!("copy {} chars", text.len()),
                launcher_ui::Action::ShareText(text) => format!("share {} chars", text.len()),
            });
        }
        for (id, delta) in &output.textures_delta.set {
            renderer.update_texture(device, queue, *id, delta);
        }
        for id in &output.textures_delta.free {
            renderer.free_texture(id);
        }
        (ctx, output)
    };

    // Settle, then replay the touch script.
    for _ in 0..2 {
        time += 0.05;
        frame(
            &mut launcher,
            Vec::new(),
            time,
            &mut renderer,
            &device,
            &queue,
            &mut action_log,
        );
    }
    for step in steps {
        match step {
            Step::Tap(x, y) => {
                let pos = egui::pos2(*x, *y);
                time += 0.05;
                frame(
                    &mut launcher,
                    pointer(pos, Some(true)),
                    time,
                    &mut renderer,
                    &device,
                    &queue,
                    &mut action_log,
                );
                time += 0.12;
                frame(
                    &mut launcher,
                    pointer(pos, Some(false)),
                    time,
                    &mut renderer,
                    &device,
                    &queue,
                    &mut action_log,
                );
            }
            Step::LongPress(x, y) => {
                let pos = egui::pos2(*x, *y);
                time += 0.05;
                frame(
                    &mut launcher,
                    pointer(pos, Some(true)),
                    time,
                    &mut renderer,
                    &device,
                    &queue,
                    &mut action_log,
                );
                std::thread::sleep(std::time::Duration::from_millis(600));
                time += 0.60;
                frame(
                    &mut launcher,
                    pointer(pos, Some(false)),
                    time,
                    &mut renderer,
                    &device,
                    &queue,
                    &mut action_log,
                );
            }
            Step::Scroll(amount) => {
                time += 0.05;
                frame(
                    &mut launcher,
                    vec![
                        egui::Event::PointerMoved(egui::pos2(195.0, 500.0)),
                        egui::Event::MouseWheel {
                            unit: egui::MouseWheelUnit::Point,
                            delta: egui::vec2(0.0, -*amount),
                            modifiers: Default::default(),
                        },
                    ],
                    time,
                    &mut renderer,
                    &device,
                    &queue,
                    &mut action_log,
                );
            }
            Step::Reloaded => {
                launcher.reloaded();
                time += 0.05;
                frame(
                    &mut launcher,
                    Vec::new(),
                    time,
                    &mut renderer,
                    &device,
                    &queue,
                    &mut action_log,
                );
            }
        }
        for _ in 0..3 {
            time += 0.05;
            frame(
                &mut launcher,
                Vec::new(),
                time,
                &mut renderer,
                &device,
                &queue,
                &mut action_log,
            );
        }
    }

    time += 0.05;
    let (ctx, output) = frame(
        &mut launcher,
        Vec::new(),
        time,
        &mut renderer,
        &device,
        &queue,
        &mut action_log,
    );

    let mut notes = format!(
        "screen_rect after frame: {:?}\npixels_per_point: {}\nadapter: {:?}\n",
        ctx.screen_rect(),
        ctx.pixels_per_point(),
        adapter.get_info().name
    );
    for action in &action_log {
        notes.push_str(&format!("action: {action}\n"));
    }

    let pixels_per_point = output.pixels_per_point;
    let shapes = ctx.tessellate(output.shapes, pixels_per_point);
    let descriptor = egui_wgpu::ScreenDescriptor {
        size_in_pixels: [width, height],
        pixels_per_point,
    };
    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
        label: Some("launcher-shot"),
    });
    let staged = renderer.update_buffers(&device, &queue, &mut encoder, &shapes, &descriptor);
    queue.submit(staged);
    {
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("launcher-shot-pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &view,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color {
                        r: 0.0,
                        g: 0.0,
                        b: 0.0,
                        a: 1.0,
                    }),
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
        });
        renderer.render(&mut pass, &shapes, &descriptor);
    }

    let unpadded = width * 4;
    let align = 256u32;
    let padded = unpadded.div_ceil(align) * align;
    let buffer = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("launcher-shot-readback"),
        size: (padded as u64) * (height as u64),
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
                bytes_per_row: Some(padded),
                rows_per_image: Some(height),
            },
        },
        wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
    );
    queue.submit(Some(encoder.finish()));

    let slice = buffer.slice(..);
    slice.map_async(wgpu::MapMode::Read, |_| {});
    device.poll(wgpu::Maintain::Wait);
    let data = slice.get_mapped_range();
    let mut pixels = Vec::with_capacity((unpadded as usize) * (height as usize));
    for row in 0..height as usize {
        let start = row * padded as usize;
        pixels.extend_from_slice(&data[start..start + unpadded as usize]);
    }
    drop(data);
    buffer.unmap();
    write_png(out, width, height, &pixels)?;

    let mut non_dark = 0usize;
    let mut bright = 0usize;
    for pixel in pixels.chunks_exact(4) {
        let sum = pixel[0] as u32 + pixel[1] as u32 + pixel[2] as u32;
        if sum > 30 {
            non_dark += 1;
        }
        if sum > 480 {
            bright += 1;
        }
    }
    let total = (width as usize) * (height as usize);
    notes.push_str(&format!(
        "png: {}\nsize: {width}x{height} (logical {}x{}, ppp {ppp})\nnon-dark pixels: {non_dark}/{total} ({:.1}%)\nbright pixels: {bright} ({:.2}%)\n",
        out.display(),
        logical.x,
        logical.y,
        100.0 * non_dark as f64 / total as f64,
        100.0 * bright as f64 / total as f64,
    ));
    Ok(notes)
}

fn log_dump(path: &Path) -> String {
    let text = fs::read_to_string(path).unwrap_or_default();
    let len = text.len();
    let lines: Vec<&str> = text.lines().collect();
    let tail: Vec<&str> = lines.iter().rev().take(10).rev().copied().collect();
    format!("log file {} bytes, last lines:\n{}\n", len, tail.join("\n"))
}

fn run() -> anyhow::Result<()> {
    let out_dir = std::env::var_os("WINEGLASS_OUTPUT_DIR").map_or_else(
        || {
            PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../../../docs/android-port-handoff/agents")
        },
        PathBuf::from,
    );
    let width = 1170u32;
    let height = 2532u32;
    let ppp = 3.0f32;
    let mut report = String::new();
    let counts: Vec<usize> = std::env::var("WINEGLASS_COUNTS")
        .ok()
        .map(|s| s.split(',').map(|n| n.parse().unwrap()).collect())
        .unwrap_or_else(|| vec![1, 4, 9]);
    for count in counts {
        let root = fixture_root().join(format!("fixture-{count}"));
        let _ = fs::remove_dir_all(&root);
        let paths = fixtures(&root, count)?;
        let data = appdata::Data {
            log: logfile::Log::new(paths.log_file()),
            paths,
            wake: Arc::new(AtomicBool::new(false)),
        };
        let out = out_dir.join(format!("preview_library_{count}.png"));
        let notes = render_image(data, width, height, ppp, &[], &out)?;
        report.push_str(&format!("=== {count} app(s) per scenario ===\n{notes}\n"));
    }

    // Settings, log viewer and the app sheet, driven by real touch events on the
    // same library screenshot fixture.
    let root = fixture_root().join("fixture-4");
    let pages: Vec<(&str, Vec<Step>)> = vec![
        ("settings_top", vec![Step::Tap(362.0, 21.0)]),
        (
            "settings_bottom",
            vec![Step::Tap(362.0, 21.0), Step::Scroll(260.0)],
        ),
        (
            "logs",
            vec![Step::Tap(362.0, 21.0), Step::Tap(195.0, 594.0)],
        ),
        (
            "logs_copy",
            vec![
                Step::Tap(362.0, 21.0),
                Step::Tap(195.0, 594.0),
                Step::Tap(50.0, 81.0),
            ],
        ),
        (
            "logs_clear",
            vec![
                Step::Tap(362.0, 21.0),
                Step::Tap(195.0, 594.0),
                Step::Tap(309.0, 81.0),
            ],
        ),
        ("app_sheet", vec![Step::LongPress(59.0, 170.0)]),
        (
            "app_sheet_open",
            vec![Step::LongPress(59.0, 170.0), Step::Tap(96.0, 793.0)],
        ),
        (
            "app_sheet_hide",
            vec![Step::LongPress(59.0, 170.0), Step::Tap(264.0, 793.0)],
        ),
    ];
    for (name, steps) in pages {
        let _ = fs::remove_dir_all(&root);
        let paths = fixtures(&root, 4)?;
        let log_path = paths.log_file();
        let data = appdata::Data {
            log: logfile::Log::new(log_path.clone()),
            paths,
            wake: Arc::new(AtomicBool::new(false)),
        };
        let out = out_dir.join(format!("preview_{name}.png"));
        let notes = render_image(data, width, height, ppp, &steps, &out)?;
        report.push_str(&format!("=== {name} ===\n{notes}{}\n", log_dump(&log_path)));
    }
    assert!(out_dir.join("preview_evidence.log").exists() || !report.is_empty());
    print!("{report}");
    fs::write(out_dir.join("preview_evidence.log"), &report)?;
    Ok(())
}

fn main() {
    if let Err(error) = run() {
        eprintln!("{error:#}");
        std::process::exit(1);
    }
}
