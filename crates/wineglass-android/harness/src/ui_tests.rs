//! Desktop host harness for the real Android launcher UI.
//!
//! Only Android-facing host services are stubbed. The launcher and all of its
//! modules (including their eight existing unit tests) come from the checkout.
#![allow(dead_code)]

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

#[path = "../../src/touch.rs"]
#[allow(dead_code)]
mod touch;

#[path = "../../src/launcher_ui.rs"]
#[allow(dead_code, unused_imports)]
pub mod launcher_ui;

mod ui_tests {
    use super::{
        appdata,
        launcher_ui::{Action, LauncherUi},
        logfile,
        touch,
    };
    use egui::{Event, FullOutput, PointerButton, Pos2, RawInput, Rect, Shape};
    use serde_json::Value;
    use std::fs::{self, File};
    use std::io::Write;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    const WIDTH: f32 = 390.0;
    const HEIGHT: f32 = 844.0;
    const PPP: f32 = 3.0;
    const SEED_LOG: &str = "wireglass android starting\nUI-TEST-SEED-MARKER\n";
    static NEXT_FIXTURE: AtomicUsize = AtomicUsize::new(0);

    struct Fixture {
        root: PathBuf,
        paths: appdata::Paths,
    }

    impl Fixture {
        fn new() -> Self {
            let serial = NEXT_FIXTURE.fetch_add(1, Ordering::Relaxed);
            let root = PathBuf::from(format!(
                "/tmp/opencode/launcher-ui-test-fixtures/{}-{serial}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&root);
            let paths = appdata::Paths {
                files: root.join("files"),
                apps: root.join("apps"),
                logs: root.join("files/logs"),
                import: root.join("import"),
            };
            for dir in [&paths.files, &paths.apps, &paths.logs, &paths.import] {
                fs::create_dir_all(dir).unwrap();
            }
            fs::write(paths.log_file(), SEED_LOG).unwrap();
            for (name, bundle, id, version) in [
                ("Block Drop", "block-drop", "com.example.blockdrop", "1.0"),
                ("Delta", "delta", "com.example.delta", "2.0"),
                (
                    "Geometry Dash",
                    "geometry-dash",
                    "com.example.geometry",
                    "3.0",
                ),
                ("Notes", "notes", "com.example.notes", "1.2"),
            ] {
                make_ipa(
                    &paths.apps.join(format!("{bundle}.ipa")),
                    bundle,
                    name,
                    id,
                    version,
                );
            }
            Self { root, paths }
        }

        fn data(&self) -> appdata::Data {
            appdata::Data {
                paths: self.paths.clone(),
                log: logfile::Log::new(self.paths.log_file()),
                wake: Arc::new(AtomicBool::new(false)),
            }
        }

        fn settings(&self) -> Value {
            serde_json::from_slice(&fs::read(self.paths.files.join("launcher.json")).unwrap())
                .unwrap()
        }

        fn app_path(&self) -> PathBuf {
            self.paths
                .apps
                .join("block-drop.ipa")
                .canonicalize()
                .unwrap()
        }

        fn seed_all_apps_hidden(&self) {
            let hidden: Vec<String> = fs::read_dir(&self.paths.apps)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .filter(|path| path.extension().is_some_and(|ext| ext == "ipa"))
                .map(|path| path.canonicalize().unwrap().to_string_lossy().into_owned())
                .collect();
            fs::write(
                self.paths.files.join("launcher.json"),
                serde_json::to_vec_pretty(&serde_json::json!({ "hidden": hidden })).unwrap(),
            )
            .unwrap();
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    /// This is the synthetic IPA fixture used by /tmp/launcher_shot, reduced to
    /// metadata and a valid tiny home-screen icon (no renderer is needed here).
    fn make_ipa(path: &Path, bundle: &str, display: &str, id: &str, version: &str) {
        let mut dict = plist::Dictionary::new();
        dict.insert("CFBundleDisplayName".into(), display.into());
        dict.insert("CFBundleName".into(), bundle.into());
        dict.insert("CFBundleIdentifier".into(), id.into());
        dict.insert("CFBundleShortVersionString".into(), version.into());
        dict.insert("CFBundleVersion".into(), "1".into());
        dict.insert("CFBundleExecutable".into(), bundle.into());
        let mut plist_xml = Vec::new();
        plist::Value::Dictionary(dict)
            .to_writer_xml(&mut plist_xml)
            .unwrap();

        // Valid 1x1 RGBA PNG, generated rather than copied from the checkout.
        let mut png_bytes = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut png_bytes, 1, 1);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().unwrap();
            writer.write_image_data(&[58, 132, 255, 255]).unwrap();
        }

        let file = File::create(path).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        let options: zip::write::FileOptions<'_, ()> =
            zip::write::FileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        zip.start_file(format!("Payload/{bundle}.app/Info.plist"), options)
            .unwrap();
        zip.write_all(&plist_xml).unwrap();
        zip.start_file(format!("Payload/{bundle}.app/AppIcon60x60@2x.png"), options)
            .unwrap();
        zip.write_all(&png_bytes).unwrap();
        zip.start_file(format!("Payload/{bundle}.app/{bundle}"), options)
            .unwrap();
        zip.write_all(&[0u8; 4096]).unwrap();
        zip.finish().unwrap();
    }

    #[derive(Clone, Debug)]
    struct PaintedText {
        text: String,
        rect: Rect,
    }

    impl PaintedText {
        fn center(&self) -> Pos2 {
            self.rect.center()
        }
    }

    #[derive(Debug, PartialEq, Eq)]
    enum HostAction {
        PickFolder,
        Launch(PathBuf),
        Import,
        Copy(usize),
        Share(usize),
    }

    struct Harness {
        launcher: LauncherUi,
        screen: Rect,
        time: f64,
        painted: Vec<PaintedText>,
        actions: Vec<HostAction>,
        ctx: Option<egui::Context>,
    }

    impl Harness {
        fn new(data: appdata::Data) -> Self {
            Self::sized(data, WIDTH, HEIGHT)
        }

        /// A harness on an arbitrary logical display size, so layout can be
        /// checked on short screens the fixed test size would never expose.
        fn sized(data: appdata::Data, width: f32, height: f32) -> Self {
            let screen = Rect::from_min_size(Pos2::ZERO, egui::vec2(width, height));
            let launcher = LauncherUi::new(data);
            let mut harness = Self {
                launcher,
                screen,
                time: 0.0,
                painted: Vec::new(),
                actions: Vec::new(),
                ctx: None,
            };
            harness.idle();
            harness.idle();
            harness
        }

        fn frame(&mut self, events: Vec<Event>) {
            self.time += 0.05;
            let raw = RawInput {
                screen_rect: Some(self.screen),
                time: Some(self.time),
                events,
                ..Default::default()
            };
            let (ctx, output, action) =
                self.launcher
                    .frame(
                        raw,
                        [
                            (self.screen.width() * PPP) as u32,
                            (self.screen.height() * PPP) as u32,
                        ],
                        PPP,
                    );
            if let Some(action) = action {
                self.actions.push(match action {
                    Action::Launch(path) => HostAction::Launch(path),
                    Action::ImportIpa => HostAction::Import,
                    Action::PickFolder => HostAction::PickFolder,
                    Action::CopyText(text) => HostAction::Copy(text.len()),
                    Action::ShareText(text) => HostAction::Share(text.len()),
                });
            }
            self.painted = painted_text(&output, self.screen);
            self.ctx = Some(ctx);
        }

        fn idle(&mut self) {
            self.frame(Vec::new());
        }

        fn pointer_events(pos: Pos2, pressed: Option<bool>) -> Vec<Event> {
            let mut events = vec![Event::PointerMoved(pos)];
            if let Some(pressed) = pressed {
                events.push(Event::PointerButton {
                    pos,
                    button: PointerButton::Primary,
                    pressed,
                    modifiers: Default::default(),
                });
            }
            events
        }

        fn press(&mut self, pos: Pos2) {
            self.frame(Self::pointer_events(pos, Some(true)));
        }

        fn release(&mut self, pos: Pos2) {
            self.time += 0.12;
            self.frame(Self::pointer_events(pos, Some(false)));
        }

        fn tap(&mut self, pos: Pos2) {
            self.press(pos);
            self.release(pos);
        }

        /// Feed one finger sample through the same gesture arbitration the
        /// Android host uses, so drags exercise the real tap/scroll decision.
        fn touch_sample(&mut self, gesture: &mut touch::Gesture, sample: touch::Sample) {
            let pos = match sample {
                touch::Sample::Down(x, y)
                | touch::Sample::Move(x, y)
                | touch::Sample::Up(x, y) => egui::pos2(x, y),
            };
            let mut events = vec![Event::PointerMoved(pos)];
            for effect in gesture.feed(sample).into_iter().flatten() {
                match effect {
                    touch::Effect::Press => events.push(Event::PointerButton {
                        pos,
                        button: PointerButton::Primary,
                        pressed: true,
                        modifiers: Default::default(),
                    }),
                    touch::Effect::Release => events.push(Event::PointerButton {
                        pos,
                        button: PointerButton::Primary,
                        pressed: false,
                        modifiers: Default::default(),
                    }),
                    // Mirrors the Android host: the press is released rather
                    // than dropped, so the pointer stays alive over the scroll
                    // area, and big deltas are chunked to skip egui smoothing.
                    touch::Effect::Cancel => events.push(Event::PointerButton {
                        pos,
                        button: PointerButton::Primary,
                        pressed: false,
                        modifiers: Default::default(),
                    }),
                    touch::Effect::Scroll { dy } => {
                        for chunk in touch::chunks(dy) {
                            events.push(Event::MouseWheel {
                                unit: egui::MouseWheelUnit::Point,
                                delta: egui::vec2(0.0, chunk),
                                modifiers: Default::default(),
                            });
                        }
                    }
                }
            }
            self.frame(events);
        }

        fn drag(&mut self, from: Pos2, to: Pos2) {
            let mut gesture = touch::Gesture::default();
            self.touch_sample(&mut gesture, touch::Sample::Down(from.x, from.y));
            for step in 1..=8 {
                let t = step as f32 / 8.0;
                let pos = from.lerp(to, t);
                self.touch_sample(&mut gesture, touch::Sample::Move(pos.x, pos.y));
                let pos = pos;
                if std::env::var_os("DEBUG_DRAG").is_some() {
                    let marker = self.text("Imported apps").first().map(|text| text.center());
                    let ctx = self.ctx.as_ref().unwrap();
                    let (down, dragging) = ctx.input(|input| {
                        (
                            input.pointer.any_down(),
                            input.pointer.is_decidedly_dragging(),
                        )
                    });
                    eprintln!("drag {step}: pos={pos:?}, Imported apps={marker:?}, down={down}, dragging={dragging}, dragged_id={:?}", ctx.dragged_id());
                }
            }
            self.touch_sample(&mut gesture, touch::Sample::Up(to.x, to.y));
        }

        fn long_press(&mut self, pos: Pos2) {
            self.press(pos);
            // Launcher long-press detection deliberately uses Instant::now(),
            // not RawInput::time, so the test must advance wall-clock time too.
            std::thread::sleep(Duration::from_millis(550));
            self.release(pos);
        }

        fn text(&self, needle: &str) -> Vec<&PaintedText> {
            self.painted
                .iter()
                .filter(|painted| painted.text == needle)
                .collect()
        }

        fn has_text(&self, needle: &str) -> bool {
            self.painted
                .iter()
                .any(|painted| painted.text.contains(needle))
        }

        fn visible(&self, needle: &str) -> Pos2 {
            let matches = self.text(needle);
            assert_eq!(
                matches.len(),
                1,
                "expected one visible {needle:?}; text={:#?}",
                self.painted
            );
            let pos = matches[0].center();
            assert!(
                self.screen.contains(pos),
                "{needle:?} center {pos:?} is outside {:?}",
                self.screen
            );
            pos
        }

        fn tap_text(&mut self, needle: &str) {
            let pos = self.visible(needle);
            eprintln!("tap {needle:?} at ({:.2}, {:.2})", pos.x, pos.y);
            self.tap(pos);
        }

        fn long_press_text(&mut self, needle: &str) {
            let pos = self.visible(needle);
            eprintln!(
                "long press {needle:?} at ({:.2}, {:.2}); old fixed tile=(59.00, 170.00)",
                pos.x, pos.y
            );
            self.long_press(pos);
        }

        fn open_settings(&mut self) {
            // Library right-to-left header: 8 dp right inset + 44 dp target.
            // Anchoring y to the visible title avoids guessing the row height.
            let title = self.visible("Library");
            let gear = egui::pos2(self.screen.right() - 30.0, title.y);
            eprintln!(
                "tap Settings gear at ({:.2}, {:.2}); old fixed gear=(362.00, 21.00)",
                gear.x, gear.y
            );
            self.tap(gear);
            assert!(
                self.has_text("Settings"),
                "settings did not open: {:#?}",
                self.painted
            );
        }

        fn back(&mut self) {
            // Back header: 10 dp left inset + half of its 44 dp target.
            let back = egui::pos2(32.0, 28.0);
            eprintln!("tap Back at ({back:?})");
            self.tap(back);
        }

        fn open_sheet(&mut self) {
            self.long_press_text("Block Drop");
            assert!(
                self.has_text("Source"),
                "long press did not open app sheet: {:#?}",
                self.painted
            );
        }
    }

    fn painted_text(output: &FullOutput, screen: Rect) -> Vec<PaintedText> {
        fn walk(shape: &Shape, clip: Rect, screen: Rect, out: &mut Vec<PaintedText>) {
            match shape {
                Shape::Vec(shapes) => {
                    for shape in shapes {
                        walk(shape, clip, screen, out);
                    }
                }
                Shape::Text(text) => {
                    let rect = text.visual_bounding_rect();
                    // Scroll areas retain off-screen children in their shape list.
                    // Only regard actually visible text as a legitimate tap target.
                    if rect.is_positive()
                        && clip.intersect(screen).contains(rect.center())
                        && screen.intersects(rect)
                    {
                        out.push(PaintedText {
                            text: text.galley.job.text.clone(),
                            rect,
                        });
                    }
                }
                _ => {}
            }
        }

        let mut result = Vec::new();
        for clipped in &output.shapes {
            walk(&clipped.shape, clipped.clip_rect, screen, &mut result);
        }
        result
    }

    #[test]
    fn touch_drag_scrolls_settings() {
        let fixture = Fixture::new();
        fixture.seed_all_apps_hidden();
        let mut ui = Harness::new(fixture.data());
        ui.open_settings();
        let before = ui.visible("HIDDEN APPS").y;
        ui.drag(egui::pos2(8.0, 700.0), egui::pos2(8.0, 400.0));
        let after = ui.visible("HIDDEN APPS").y;
        assert!(
            after < before - 100.0,
            "settings did not scroll: before={before}, after={after}"
        );
    }

    #[test]
    fn visible_sheet_open_emits_launch_for_the_real_ipa() {
        let fixture = Fixture::new();
        let mut ui = Harness::new(fixture.data());
        ui.open_sheet();
        eprintln!("sheet text: {:#?}", ui.painted);
        assert!(ui.actions.is_empty());

        ui.tap_text("Open");
        assert_eq!(ui.actions, vec![HostAction::Launch(fixture.app_path())]);
        assert!(!ui.has_text("Source"), "Open should dismiss the sheet");
        assert!(ui.has_text("Block Drop"), "launch must not hide the app");
        let settings = fixture.settings();
        assert!(settings["last_opened"][fixture.app_path().to_str().unwrap()].is_u64());
    }

    #[test]
    fn app_sheet_actions_fit_short_screens() {
        // The action row must stay on screen on every portrait size, including
        // displays far shorter than the default test canvas.
        for (width, height) in [(390.0, 844.0), (360.0, 753.0), (360.0, 600.0), (360.0, 420.0)] {
            let fixture = Fixture::new();
            let mut ui = Harness::sized(fixture.data(), width, height);
            ui.open_sheet();
            let open = ui.visible("Open");
            let hide = ui.visible("Hide app");
            let header = ui.visible("Source");
            eprintln!("{width}x{height}: Source {header:?}, Open {open:?}, Hide app {hide:?}");
            assert!(
                open.y >= header.y,
                "actions painted above the sheet content at {width}x{height}"
            );
        }
    }

    #[test]
    fn hide_persists_removes_tile_and_restore_returns_it() {
        let fixture = Fixture::new();
        let mut ui = Harness::new(fixture.data());
        ui.open_sheet();
        ui.tap_text("Hide app");

        assert!(!ui.has_text("Block Drop"), "hidden tile remains painted");
        assert!(!ui.has_text("Source"), "Hide should dismiss the sheet");
        assert_eq!(
            fixture.settings()["hidden"],
            serde_json::json!([fixture.app_path().to_str().unwrap()])
        );

        // Reconstructing the actual UI proves this is persisted state, not just
        // an in-memory filtering accident.
        drop(ui);
        let mut ui = Harness::new(fixture.data());
        assert!(!ui.has_text("Block Drop"));
        ui.open_settings();
        assert!(
            ui.has_text("HIDDEN APPS"),
            "hidden section missing: {:#?}",
            ui.painted
        );
        ui.tap_text("Restore");
        assert_eq!(fixture.settings()["hidden"], serde_json::json!([]));
        ui.back();
        assert!(ui.has_text("Library"), "Back should return to the library");
        assert!(ui.has_text("Block Drop"), "restored tile did not return");
    }

    #[test]
    fn all_settings_and_log_actions_work_with_pointer_and_wheel_events() {
        let fixture = Fixture::new();
        // Fixture-only setup: four hidden entries make the overflow much
        // larger than one drag. Navigation and scrolling themselves are all
        // real egui pointer input; hide/restore is tested independently above.
        fixture.seed_all_apps_hidden();
        let mut ui = Harness::new(fixture.data());
        ui.open_settings();
        let before = ui.visible("HIDDEN APPS").y;
        ui.frame(vec![
            Event::PointerMoved(egui::pos2(195.0, 500.0)),
            Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: egui::vec2(0.0, -420.0),
                modifiers: Default::default(),
            },
        ]);
        if std::env::var_os("DEBUG_WHEEL").is_some() {
            ui.frame(vec![Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: egui::vec2(0.0, -120.0),
                modifiers: Default::default(),
            }]);
            eprintln!("after debug wheel: {:#?}", ui.painted);
        }
        let after = ui.visible("HIDDEN APPS").y;
        assert!(
            after < before - 100.0,
            "settings did not scroll: before={before}, after={after}"
        );
        assert!(ui.has_text("ABOUT"));
        eprintln!(
            "old fixed log target=(195.00, 594.00), current log target={:?}",
            ui.visible("Launcher log")
        );

        ui.tap_text("Launcher log");
        assert!(ui.has_text("Log"));
        assert!(ui.has_text(SEED_LOG.trim()) || ui.has_text("UI-TEST-SEED-MARKER"));
        ui.tap_text("Clear");
        // Clearing is silent on screen: the empty log is the confirmation.
        assert!(!ui.has_text("Log cleared."));
        assert!(!ui.has_text("UI-TEST-SEED-MARKER"));
        assert_eq!(
            fs::read_to_string(fixture.paths.log_file()).unwrap(),
            "log cleared from the in-app viewer\n"
        );
        assert!(
            ui.actions.is_empty(),
            "Clear must not emit a host bridge action"
        );
    }
}
