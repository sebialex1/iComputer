//! Launcher UI entry points.
//!
//! The host owns the activity, the Vulkan surface and the clock; this module
//! owns everything the user sees and every action the user takes. `frame`
//! returns the painted output so the host can present it, plus an optional
//! action the host must perform (launching a guest, which the host does on its
//! own thread with its own surface).
//!
//! The launcher is touch only: no hover, no keyboard, no desktop-sized
//! controls. Every interactive element is at least 44 points tall, and layout
//! is in logical points, which on Android are density-independent pixels.
//!
//! What this build can honestly do: index IPAs from the app's own storage,
//! import from the drop folder, open the system document picker, launch through
//! the host, show bundle details, hide and restore apps, read the log, and ask
//! the host to copy or share the log text. Per-app data cannot be cleared: that
//! is an explicit stub that writes a line to the log rather than pretend.
//!
//! The picker, the clipboard and the share sheet need the activity, which this
//! module does not have, so `frame` asks the host to do them by returning an
//! `Action`. The host calls [`crate::intent`] and reports the result back
//! through [`LauncherUi::pick_finished`].

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use egui::{
    pos2, vec2, Align, Align2, Color32, Context, FontId, FullOutput, Layout, Margin, Order,
    RawInput, Rect, RichText, Rounding, ScrollArea, Sense, Stroke, Ui, Vec2,
};

use crate::appdata::Data;
use crate::wlog;

#[path = "launcher/icons.rs"]
mod icons;
#[path = "launcher/library.rs"]
mod library;
#[path = "launcher/logview.rs"]
mod logview;
#[path = "launcher/prefs.rs"]
mod prefs;
#[path = "launcher/theme.rs"]
mod theme;

/// Build identity. The commit comes from the build environment when the
/// packaging build supplies it; there is no build script in this crate to
/// generate one, so the row says so instead of inventing a hash.
const COMMIT: &str = match option_env!("WINEGLASS_COMMIT") {
    Some(commit) => commit,
    None => "not embedded",
};

/// Something only the host can do, returned from [`LauncherUi::frame`].
///
/// The host performs the action after presenting the frame. `ImportIpa` opens
/// the system document picker and answers later through
/// [`LauncherUi::pick_finished`]; `CopyText` and `ShareText` hand text to the
/// clipboard and the share sheet. Every variant is logged by the host, and a
/// failure is reported in the log rather than silently swallowed.
pub enum Action {
    Launch(PathBuf),
    ImportIpa,
    CopyText(String),
    ShareText(String),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Library,
    Settings,
    Logs,
}

/// One drawable library item, cloned out of the scan so the grid can hold
/// `&mut self` while painting.
/// A cheap snapshot of every visible launcher state, used to decide whether a
/// frame needs a settling pass.
#[derive(PartialEq)]
struct Signature {
    page: u8,
    detail: Option<PathBuf>,
    notice: Option<String>,
    sheet_notice: Option<String>,
    log_notice: Option<String>,
    log_len: usize,
    apps: usize,
    prefs: prefs::Preferences,
}

#[derive(Clone)]
struct Item {
    path: PathBuf,
    name: String,
    group: String,
    info: Arc<library::AppInfo>,
}

pub struct LauncherUi {
    data: Data,
    /// Logical width of the window, taken from the frame input. The grid is
    /// measured from this rather than `ui.available_width()`, because a scroll
    /// area can hand out an unbounded width.
    width: f32,
    /// Logical height and density of the window, also taken from the frame
    /// input, so the About section can state the real display it runs on.
    height: f32,
    density: f32,
    /// Kept across frames: egui memory holds scroll offsets and texture
    /// bookkeeping, and recreating it would reset both every frame.
    ctx: Context,
    prefs: prefs::Preferences,
    settings_file: PathBuf,
    apps: PathBuf,
    import: PathBuf,
    entries: Vec<library::Entry>,
    cache: BTreeMap<PathBuf, Arc<library::AppInfo>>,
    icons: icons::IconCache,
    page: Page,
    detail: Option<PathBuf>,
    notice: Option<String>,
    sheet_notice: Option<String>,
    log_text: Option<String>,
    log_notice: Option<String>,
    styled: Option<(usize, bool)>,
    pressed: Option<(PathBuf, Instant)>,
    pending: Option<Action>,
}

impl LauncherUi {
    pub fn new(data: Data) -> Self {
        let settings_file = data.paths.files.join("launcher.json");
        let prefs = match prefs::Preferences::load(&settings_file) {
            Ok(prefs) => prefs,
            Err(error) => {
                wlog!(data.log, "launcher settings unreadable: {error:#}");
                prefs::Preferences::default()
            }
        };
        let mut launcher = Self {
            apps: data.paths.apps.clone(),
            import: data.paths.import.clone(),
            data,
            ctx: Context::default(),
            prefs,
            settings_file,
            width: 360.0,
            height: 780.0,
            density: 3.0,
            entries: Vec::new(),
            cache: BTreeMap::new(),
            icons: icons::IconCache::default(),
            page: Page::Library,
            detail: None,
            notice: None,
            sheet_notice: None,
            log_text: None,
            log_notice: None,
            styled: None,
            pressed: None,
            pending: None,
        };
        launcher.rescan();
        launcher
    }

    /// Draws one launcher frame. Returns the context to paint with, the frame
    /// output, and an action the host should run after presenting the frame.
    pub fn frame(
        &mut self,
        raw: RawInput,
        size: [u32; 2],
        pixels_per_point: f32,
    ) -> (Context, FullOutput, Option<Action>) {
        let _ = size;
        let ctx = self.ctx.clone();
        ctx.set_pixels_per_point(pixels_per_point);
        let key = (self.prefs.accent, self.prefs.opaque);
        if self.styled != Some(key) {
            ctx.set_style(style(&self.prefs));
            self.styled = Some(key);
        }
        let screen_rect = raw.screen_rect;
        if let Some(rect) = screen_rect {
            self.width = rect.width();
            self.height = rect.height();
        } else if size[0] > 0 && pixels_per_point > 0.0 {
            self.width = size[0] as f32 / pixels_per_point;
            self.height = size[1] as f32 / pixels_per_point;
        }
        self.density = pixels_per_point;
        let time = raw.time;
        let mut input = Some(raw);
        let mut output: Option<FullOutput> = None;
        // The host presents a frame only when something happened, so a tap
        // that changes state must leave the UI already settled. When the state
        // changed during a pass, run one more pass without events and present
        // that instead, carrying the first pass's texture uploads with it.
        for pass in 0..3 {
            let before = self.signature();
            let prefs_was = self.prefs.clone();
            let palette = theme::Palette::new(self.prefs.accent, self.prefs.opaque);
            // egui rescales its input when the zoom factor changes on the first
            // frame, which can rewrite both the screen size and the pixel ratio.
            // Repeating the call per pass lets the second pass see the real
            // geometry, so the first presented frame is already correct.
            ctx.set_pixels_per_point(pixels_per_point);
            ctx.begin_frame(input.take().unwrap_or_else(|| RawInput {
                screen_rect,
                time,
                ..Default::default()
            }));
            egui::CentralPanel::default()
                .frame(egui::Frame::none())
                .show(&ctx, |ui| {
                    theme::backdrop(ui.painter(), ui.max_rect(), palette);
                    match self.page {
                        Page::Library => self.library(ui, palette),
                        Page::Settings => self.settings_page(ui, palette),
                        Page::Logs => self.logs_page(ui, palette),
                    }
                });
            if self.detail.is_some() {
                self.app_sheet(&ctx, palette);
            }
            if prefs_was != self.prefs {
                if let Err(error) = self.prefs.save(&self.settings_file) {
                    wlog!(self.data.log, "launcher settings: {error:#}");
                    self.notice = Some("Settings could not be saved — see the log.".into());
                }
            }
            let pass_output = ctx.end_frame();
            let geometry_ok = (ctx.pixels_per_point() - pixels_per_point).abs() < 0.01
                && screen_rect.is_none_or(|rect| {
                    let now = ctx.screen_rect();
                    (now.width() - rect.width()).abs() < 1.0
                        && (now.height() - rect.height()).abs() < 1.0
                });
            let settled = pass > 0 && geometry_ok && self.signature() == before;
            output = Some(match output.take() {
                Some(earlier) => {
                    let mut merged = pass_output;
                    let mut set = earlier.textures_delta.set;
                    set.extend(std::mem::take(&mut merged.textures_delta.set));
                    let mut free = earlier.textures_delta.free;
                    free.extend(std::mem::take(&mut merged.textures_delta.free));
                    merged.textures_delta.set = set;
                    merged.textures_delta.free = free;
                    merged
                }
                None => pass_output,
            });
            if settled {
                break;
            }
        }
        (
            ctx,
            output.expect("a frame always produces output"),
            self.pending.take(),
        )
    }

    /// Everything the launcher can visibly change in one pass.
    fn signature(&self) -> Signature {
        Signature {
            page: match self.page {
                Page::Library => 0,
                Page::Settings => 1,
                Page::Logs => 2,
            },
            detail: self.detail.clone(),
            notice: self.notice.clone(),
            sheet_notice: self.sheet_notice.clone(),
            log_notice: self.log_notice.clone(),
            log_len: self.log_text.as_ref().map_or(0, String::len),
            apps: self.entries.len(),
            prefs: self.prefs.clone(),
        }
    }

    /// Called when the host returns from a guest so the library re-scans.
    pub fn reloaded(&mut self) {
        if self.prefs.rescan_on_resume {
            wlog!(self.data.log, "resume: rescanning the library");
            self.rescan();
        } else {
            wlog!(self.data.log, "resume: rescan skipped, the setting is off");
        }
        if self.page == Page::Logs {
            self.load_log();
        }
    }

    /// Reports the result of the system document picker that the host opened
    /// for [`Action::ImportIpa`].
    ///
    /// The picker copies the chosen file into the drop folder first, so the
    /// import is complete once the library is rescanned; nothing large is
    /// copied here on the UI thread.
    pub fn pick_finished(&mut self, outcome: crate::intent::PickOutcome) {
        match outcome {
            crate::intent::PickOutcome::Imported(path) => {
                let name = path
                    .file_stem()
                    .map(|stem| stem.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "The app".into());
                wlog!(self.data.log, "import: picker delivered {}", path.display());
                self.rescan();
                self.notice = Some(format!("{name} is in the library. Tap it to launch."));
            }
            crate::intent::PickOutcome::Cancelled => {
                wlog!(self.data.log, "import: picker cancelled");
                self.notice = None;
            }
            crate::intent::PickOutcome::Failed(error) => {
                wlog!(self.data.log, "import: picker failed: {error}");
                self.notice = Some(format!("Import failed: {error}"));
            }
        }
    }

    fn rescan(&mut self) {
        let (entries, warnings) =
            library::scan(&self.apps, &self.import, &mut self.cache, &self.data.log);
        for warning in &warnings {
            wlog!(self.data.log, "library: {warning}");
        }
        if let Some(first) = warnings.first() {
            self.notice = Some(first.clone());
        }
        let alive: std::collections::HashSet<PathBuf> =
            entries.iter().map(|entry| entry.path.clone()).collect();
        self.icons.retain(&alive);
        wlog!(
            self.data.log,
            "library: rescanned, {} app(s)",
            entries.len()
        );
        self.entries = entries;
    }

    // ---------------------------------------------------------------- library

    fn library(&mut self, ui: &mut Ui, p: theme::Palette) {
        let mut launch = None;
        let mut info = None;
        let mut import = false;
        let mut settings = false;

        ui.add_space(12.0);
        ui.horizontal(|ui| {
            ui.add_space(theme::SIDE);
            ui.label(RichText::new("Library").size(29.0).color(p.text));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.add_space(theme::SIDE - 8.0);
                if theme::icon_button(ui, theme::Glyph::Gear, &p, "Settings").clicked() {
                    settings = true;
                }
                ui.add_space(8.0);
                if theme::pill(ui, "Import", &p, true).clicked() {
                    import = true;
                }
            });
        });
        ui.add_space(4.0);
        self.notice_bar(ui, &p);

        let items = self.visible_items();
        let groups = group_items(&items);
        let empty = groups.is_empty();

        ScrollArea::vertical()
            .auto_shrink([false, false])
            .drag_to_scroll(true)
            .show(ui, |ui| {
                ui.add_space(8.0);
                if empty {
                    self.empty_state(ui, &p);
                }
                for (index, (group, items)) in groups.iter().enumerate() {
                    if index > 0 {
                        ui.add_space(24.0);
                    }
                    ui.horizontal(|ui| {
                        ui.add_space(theme::SIDE + 2.0);
                        let (glyph, _) = ui.allocate_exact_size(Vec2::splat(13.0), Sense::hover());
                        theme::Glyph::Folder.paint(ui.painter(), glyph, p.faint);
                        ui.label(
                            RichText::new(group.to_uppercase())
                                .size(11.0)
                                .color(p.faint),
                        );
                    });
                    ui.add_space(8.0);
                    // Measured from the window, not from the scroll area, so a
                    // row can never be offered more width than the screen has.
                    let available = (self.width - 2.0 * theme::SIDE).max(1.0);
                    let columns = if available >= 330.0 {
                        self.prefs.columns.clamp(3, 5) as usize
                    } else {
                        3
                    };
                    let cell_width = available / columns as f32;
                    for row in items.chunks(columns) {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 0.0;
                            ui.add_space(theme::SIDE);
                            for item in row {
                                self.app_cell(ui, &p, item, cell_width, &mut launch, &mut info);
                            }
                        });
                        ui.add_space(12.0);
                    }
                }
                if !empty {
                    ui.add_space(24.0);
                }
                if ui.input(|i| i.pointer.any_released()) {
                    self.pressed = None;
                }
            });

        if import {
            wlog!(self.data.log, "import: opening the system document picker");
            self.pending = Some(Action::ImportIpa);
            self.notice = None;
        }
        if settings {
            self.page = Page::Settings;
            self.notice = None;
        }
        if let Some(path) = info {
            self.detail = Some(path);
            self.sheet_notice = None;
        }
        if let Some(path) = launch {
            self.start(&path);
        }
    }

    fn visible_items(&self) -> Vec<Item> {
        self.entries
            .iter()
            .filter(|entry| !self.prefs.is_hidden(&entry.path))
            .map(|entry| Item {
                path: entry.path.clone(),
                name: entry.info.name.clone(),
                group: entry.group.clone(),
                info: entry.info.clone(),
            })
            .collect()
    }

    fn app_cell(
        &mut self,
        ui: &mut Ui,
        p: &theme::Palette,
        item: &Item,
        cell_width: f32,
        launch: &mut Option<PathBuf>,
        info: &mut Option<PathBuf>,
    ) {
        let icon_side = (self.prefs.icon_size as f32)
            .min(cell_width - 18.0)
            .clamp(40.0, 80.0);
        let height = icon_side + 30.0;
        let (rect, response) = ui.allocate_exact_size(vec2(cell_width, height), Sense::click());
        response
            .widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, &item.name));
        if response.is_pointer_button_down_on() {
            ui.painter()
                .rect_filled(rect.shrink2(vec2(3.0, 1.0)), 16.0, p.glass);
        }
        let texture = self
            .icons
            .texture(ui.ctx(), &item.path, item.info.icon.as_ref());
        let icon_rect = Rect::from_center_size(
            pos2(rect.center().x, rect.top() + 2.0 + icon_side / 2.0),
            Vec2::splat(icon_side),
        );
        theme::app_icon(ui, icon_rect, texture.as_ref(), &item.name, p);
        // Measured against the cell, so a long name is shortened with an
        // ellipsis instead of being clipped by the screen edge.
        let font = FontId::proportional(12.5);
        let label = theme::elide_to(ui, &item.name, font.clone(), cell_width - 7.0);
        ui.painter().text(
            pos2(rect.center().x, rect.bottom() - 11.0),
            Align2::CENTER_CENTER,
            label,
            font,
            p.text,
        );

        if response.is_pointer_button_down_on()
            && self
                .pressed
                .as_ref()
                .is_none_or(|(held, _)| held != &item.path)
        {
            self.pressed = Some((item.path.clone(), Instant::now()));
        }
        if response.clicked() {
            let held = self.pressed.take().filter(|(held, _)| held == &item.path);
            let long = held.is_some_and(|(_, at)| at.elapsed().as_millis() >= 450);
            if long {
                *info = Some(item.path.clone());
            } else {
                *launch = Some(item.path.clone());
            }
        }
    }

    fn empty_state(&mut self, ui: &mut Ui, p: &theme::Palette) {
        ui.add_space(24.0);
        let width = (self.width - 2.0 * theme::SIDE - 4.0).max(120.0);
        ui.horizontal(|ui| {
            ui.add_space(theme::SIDE);
            ui.allocate_ui_with_layout(vec2(width, 0.0), Layout::top_down(Align::Min), |ui| {
                ui.add(
                    egui::Label::new(
                        RichText::new("No apps yet. Tap Import to add an .ipa file.")
                            .size(13.0)
                            .color(p.muted),
                    )
                    .wrap(),
                );
            });
        });
    }

    fn import_drop(&mut self) {
        match library::import_from_drop(&self.import, &self.apps) {
            Ok(report) => {
                for name in &report.copied {
                    wlog!(self.data.log, "import: copied {name}");
                }
                for name in &report.skipped {
                    wlog!(self.data.log, "import: {name} is already in the library");
                }
                for (name, error) in &report.failed {
                    wlog!(self.data.log, "import: {name} failed: {error}");
                }
                self.notice = Some(if !report.copied.is_empty() {
                    format!(
                        "Imported {} app{}. Tap the icon to launch.",
                        report.copied.len(),
                        if report.copied.len() == 1 { "" } else { "s" }
                    )
                } else if !report.failed.is_empty() {
                    "Import failed — see the log.".into()
                } else if !report.skipped.is_empty() {
                    "Already imported. Nothing to copy.".into()
                } else {
                    "No .ipa files in the import folder.".into()
                });
            }
            Err(error) => {
                wlog!(self.data.log, "import: {error:#}");
                self.notice = Some("Could not read the import folder — see the log.".into());
            }
        }
        self.rescan();
    }

    fn start(&mut self, path: &Path) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        self.prefs.mark_opened(path, now);
        self.pending = Some(Action::Launch(path.to_path_buf()));
    }

    // --------------------------------------------------------------- settings

    fn settings_page(&mut self, ui: &mut Ui, p: theme::Palette) {
        if self.back_header(ui, &p, "Settings") {
            self.page = Page::Library;
            return;
        }
        self.notice_bar(ui, &p);
        let mut open_logs = false;
        let mut import_drop = false;
        let mut restore = None;

        ScrollArea::vertical()
            .auto_shrink([false, false])
            .drag_to_scroll(true)
            .show(ui, |ui| {
                theme::section(ui, &p, "Appearance");
                theme::card(ui, &p, |ui| {
                    let icon = format!("{} dp", self.prefs.icon_size);
                    if theme::tap_row(ui, &p, true, "Icon size", Some(&icon)).clicked() {
                        self.prefs.icon_size = match self.prefs.icon_size {
                            48 => 56,
                            56 => 64,
                            64 => 72,
                            _ => 48,
                        };
                    }
                    let columns = format!("{} columns", self.prefs.columns);
                    if theme::tap_row(ui, &p, false, "Grid", Some(&columns)).clicked() {
                        self.prefs.columns = if self.prefs.columns >= 5 {
                            4
                        } else {
                            self.prefs.columns + 1
                        };
                    }
                });

                theme::section(ui, &p, "Folders");
                theme::card(ui, &p, |ui| {
                    theme::value_row(ui, &p, true, "Imported apps", &short_path(&self.apps));
                    theme::value_row(ui, &p, false, "Drop folder", &short_path(&self.import));
                    if theme::tap_row(ui, &p, false, "Import from drop folder", None).clicked() {
                        import_drop = true;
                    }
                    let mut rescan = self.prefs.rescan_on_resume;
                    if theme::toggle_row(ui, &p, false, "Rescan on resume", &mut rescan) {
                        self.prefs.rescan_on_resume = rescan;
                    }
                });

                let hidden: Vec<(PathBuf, String)> = self
                    .prefs
                    .hidden
                    .iter()
                    .map(|path| {
                        let name = self
                            .entries
                            .iter()
                            .find(|entry| &entry.path == path)
                            .map(|entry| entry.info.name.clone())
                            .unwrap_or_else(|| {
                                path.file_stem()
                                    .map(|s| s.to_string_lossy().into_owned())
                                    .unwrap_or_else(|| "App".into())
                            });
                        (path.clone(), name)
                    })
                    .collect();
                if !hidden.is_empty() {
                    theme::section(ui, &p, "Hidden apps");
                    theme::card(ui, &p, |ui| {
                        for (index, (path, name)) in hidden.iter().enumerate() {
                            let (rect, _) = ui.allocate_exact_size(
                                vec2(ui.available_width(), 52.0),
                                Sense::hover(),
                            );
                            theme::divider(ui, &p, rect.top(), index == 0);
                            ui.painter().text(
                                pos2(rect.left(), rect.center().y),
                                Align2::LEFT_CENTER,
                                library::elide(name, 20),
                                FontId::proportional(15.5),
                                p.text,
                            );
                            let button = Rect::from_center_size(
                                pos2(rect.right() - 46.0, rect.center().y),
                                vec2(72.0, 40.0),
                            );
                            let response = ui.interact(
                                button,
                                egui::Id::new(("restore", index)),
                                Sense::click(),
                            );
                            if response.is_pointer_button_down_on() {
                                ui.painter().rect_filled(button, 12.0, p.glass_strong);
                            }
                            ui.painter().text(
                                button.center(),
                                Align2::CENTER_CENTER,
                                "Restore",
                                FontId::proportional(14.0),
                                p.text,
                            );
                            if response.clicked() {
                                restore = Some(path.clone());
                            }
                        }
                    });
                }

                theme::section(ui, &p, "Logs");
                theme::card(ui, &p, |ui| {
                    if theme::tap_row(ui, &p, true, "View log", None).clicked() {
                        open_logs = true;
                    }
                });
                note(
                    ui,
                    &p,
                    "Read, copy, share or clear the launcher log inside the app.",
                );

                theme::section(ui, &p, "About");
                theme::card(ui, &p, |ui| {
                    theme::value_row(ui, &p, true, "Wineglass Android", env!("CARGO_PKG_VERSION"));
                    theme::value_row(ui, &p, false, "Commit", COMMIT);
                    theme::value_row(
                        ui,
                        &p,
                        false,
                        "Display",
                        &format!(
                            "{:.0} x {:.0} dp @ {:.2}x",
                            self.width, self.height, self.density
                        ),
                    );
                });
                ui.add_space(28.0);
            });

        if let Some(path) = restore {
            self.prefs.restore(&path);
            wlog!(self.data.log, "restored hidden app {}", path.display());
        }
        if import_drop {
            self.import_drop();
        }
        if open_logs {
            self.page = Page::Logs;
            self.log_notice = None;
            self.load_log();
        }
    }

    // ------------------------------------------------------------------- logs

    fn logs_page(&mut self, ui: &mut Ui, p: theme::Palette) {
        if self.back_header(ui, &p, "Log") {
            self.page = Page::Settings;
            return;
        }
        let mut copy = false;
        let mut share = false;
        let mut refresh = false;
        let mut clear = false;
        ui.horizontal(|ui| {
            ui.add_space(theme::SIDE);
            if theme::pill(ui, "Copy", &p, false).clicked() {
                copy = true;
            }
            ui.add_space(4.0);
            if theme::pill(ui, "Share", &p, false).clicked() {
                share = true;
            }
            ui.add_space(4.0);
            if theme::pill(ui, "Refresh", &p, false).clicked() {
                refresh = true;
            }
            ui.add_space(4.0);
            if theme::pill(ui, "Clear", &p, false).clicked() {
                clear = true;
            }
        });
        ui.add_space(2.0);
        ui.horizontal(|ui| {
            ui.add_space(theme::SIDE + 2.0);
            ui.label(
                RichText::new(format!(
                    "Showing the last {} KB of the log",
                    logview::TAIL_LIMIT / 1024
                ))
                .size(11.0)
                .color(p.faint),
            );
        });
        if let Some(note) = &self.log_notice {
            ui.horizontal(|ui| {
                ui.add_space(theme::SIDE + 2.0);
                ui.add(egui::Label::new(RichText::new(note).size(12.0).color(p.muted)).wrap());
            });
        }
        ui.add_space(4.0);

        let text = self.log_text.clone().unwrap_or_else(|| "Loading…".into());
        ScrollArea::vertical()
            .auto_shrink([false, false])
            .drag_to_scroll(true)
            .stick_to_bottom(true)
            .show(ui, |ui| {
                egui::Frame::none()
                    .inner_margin(Margin::symmetric(theme::SIDE, 10.0))
                    .show(ui, |ui| {
                        ui.add(
                            egui::Label::new(
                                RichText::new(&text).monospace().size(11.0).color(p.muted),
                            )
                            .wrap(),
                        );
                    });
            });

        if copy {
            wlog!(
                self.data.log,
                "log copy: handing {} characters to the clipboard bridge",
                text.chars().count()
            );
            self.pending = Some(Action::CopyText(text.clone()));
            self.log_notice = Some("Copying the log to the clipboard.".into());
        }
        if share {
            wlog!(
                self.data.log,
                "log share: handing {} characters to the share sheet bridge",
                text.chars().count()
            );
            self.pending = Some(Action::ShareText(text.clone()));
            self.log_notice = Some("Opening the share sheet for the log.".into());
        }
        if refresh {
            self.load_log();
            self.log_notice = None;
        }
        if clear {
            let path = self.data.paths.log_file();
            // The log writer appends, so emptying the file is enough to clear
            // it without touching the host's handle.
            match std::fs::write(&path, b"") {
                Ok(()) => {
                    wlog!(self.data.log, "log cleared from the in-app viewer");
                    self.load_log();
                    self.log_notice = Some("Log cleared.".into());
                }
                Err(error) => {
                    wlog!(self.data.log, "log clear: {error}");
                    self.log_notice = Some(format!("Could not clear the log: {error}"));
                }
            }
        }
    }

    fn load_log(&mut self) {
        let path = self.data.paths.log_file();
        match logview::read_tail(&path, logview::TAIL_LIMIT) {
            Ok(text) if text.trim().is_empty() => {
                self.log_text = Some("The log is empty.".into());
            }
            Ok(text) => self.log_text = Some(text),
            Err(error) => {
                wlog!(self.data.log, "log viewer: {error}");
                self.log_text = Some(format!("Could not read {}: {error}", path.display()));
            }
        }
    }

    // ------------------------------------------------------------------ sheet

    fn app_sheet(&mut self, ctx: &Context, p: theme::Palette) {
        let Some(path) = self.detail.clone() else {
            return;
        };
        let Some(entry) = self.entries.iter().find(|entry| entry.path == path) else {
            self.detail = None;
            return;
        };
        let info = entry.info.clone();
        let group = entry.group.clone();
        let opened = self.prefs.opened(&path);
        let screen = ctx.screen_rect();
        let mut close = false;
        let mut open = false;
        let mut hide = false;
        let mut clear = false;

        egui::Area::new(egui::Id::new("app-sheet-scrim"))
            .order(Order::Foreground)
            .fixed_pos(screen.min)
            .show(ctx, |ui| {
                let (rect, response) = ui.allocate_exact_size(screen.size(), Sense::click());
                ui.painter()
                    .rect_filled(rect, 0.0, Color32::from_black_alpha(156));
                if response.clicked() {
                    close = true;
                }
            });

        let width = (screen.width() - 48.0).clamp(260.0, 400.0);
        let max_height = (screen.height() - 80.0).max(240.0);
        egui::Area::new(egui::Id::new("app-sheet"))
            .order(Order::Foreground)
            .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                egui::Frame::none()
                    .fill(p.sheet)
                    .stroke(Stroke::new(1.0_f32, p.edge))
                    .rounding(Rounding::same(theme::CARD))
                    .inner_margin(Margin::same(18.0))
                    .show(ui, |ui| {
                        ui.set_width(width);
                        ScrollArea::vertical()
                            .max_height(max_height)
                            .auto_shrink([false, true])
                            .drag_to_scroll(true)
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.with_layout(Layout::right_to_left(Align::Min), |ui| {
                                        if theme::icon_button(ui, theme::Glyph::Close, &p, "Close")
                                            .clicked()
                                        {
                                            close = true;
                                        }
                                    });
                                });
                                ui.horizontal(|ui| {
                                    let (rect, _) =
                                        ui.allocate_exact_size(Vec2::splat(74.0), Sense::hover());
                                    let texture =
                                        self.icons.texture(ctx, &path, info.icon.as_ref());
                                    theme::app_icon(ui, rect, texture.as_ref(), &info.name, &p);
                                    ui.add_space(14.0);
                                    let room = (width - 74.0 - 14.0 - 12.0).max(80.0);
                                    ui.vertical(|ui| {
                                        ui.add_space(2.0);
                                        ui.label(
                                            RichText::new(theme::elide_to(
                                                ui,
                                                &info.name,
                                                FontId::proportional(19.0),
                                                room,
                                            ))
                                            .size(19.0)
                                            .color(p.text),
                                        );
                                        ui.add_space(2.0);
                                        ui.label(
                                            RichText::new(theme::elide_to(
                                                ui,
                                                &info.id,
                                                FontId::proportional(12.0),
                                                room,
                                            ))
                                            .size(12.0)
                                            .color(p.muted),
                                        );
                                        if !info.version.is_empty() {
                                            ui.label(
                                                RichText::new(format!("Version {}", info.version))
                                                    .size(12.0)
                                                    .color(p.muted),
                                            );
                                        }
                                    });
                                });
                                ui.add_space(10.0);
                                theme::value_row(ui, &p, false, "Source", &group);
                                theme::value_row(
                                    ui,
                                    &p,
                                    false,
                                    "File",
                                    &path.file_name().unwrap_or_default().to_string_lossy(),
                                );
                                theme::value_row(
                                    ui,
                                    &p,
                                    false,
                                    "Size",
                                    &library::size_label(info.bytes),
                                );
                                theme::value_row(
                                    ui,
                                    &p,
                                    false,
                                    "Last opened",
                                    &library::opened_label(opened),
                                );
                                ui.add_space(16.0);
                                if theme::wide_button(ui, "Open", &p, true).clicked() {
                                    open = true;
                                }
                                ui.add_space(8.0);
                                if theme::wide_button(ui, "Hide app", &p, false).clicked() {
                                    hide = true;
                                }
                                ui.add_space(6.0);
                                let clear_response = theme::text_action(ui, "Clear data", p.faint);
                                if clear_response.clicked() {
                                    clear = true;
                                }
                                if let Some(note) = &self.sheet_notice {
                                    ui.add_space(4.0);
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(note).size(11.5).color(p.muted),
                                        )
                                        .wrap(),
                                    );
                                }
                            });
                    });
            });

        if close {
            self.detail = None;
            self.sheet_notice = None;
        }
        if clear {
            wlog!(
                self.data.log,
                "clear data for {}: per-app data storage is not implemented in this build",
                info.name
            );
            self.sheet_notice = Some("Clear data is not available in this build. Logged.".into());
        }
        if hide {
            self.prefs.hide(&path);
            wlog!(self.data.log, "hid app {} ({})", info.name, path.display());
            self.detail = None;
            self.sheet_notice = None;
        }
        if open {
            self.start(&path);
            self.detail = None;
            self.sheet_notice = None;
        }
    }

    // ------------------------------------------------------------------ chrome

    fn back_header(&mut self, ui: &mut Ui, p: &theme::Palette, title: &str) -> bool {
        let mut back = false;
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.add_space(theme::SIDE - 6.0);
            if theme::icon_button(ui, theme::Glyph::Back, p, "Back").clicked() {
                back = true;
            }
            ui.add_space(8.0);
            ui.label(RichText::new(title).size(28.0).color(p.text));
        });
        ui.add_space(2.0);
        back
    }

    fn notice_bar(&self, ui: &mut Ui, p: &theme::Palette) {
        if let Some(note) = &self.notice {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.add_space(theme::SIDE + 2.0);
                ui.add(egui::Label::new(RichText::new(note).size(12.5).color(p.muted)).wrap());
            });
            ui.add_space(2.0);
        }
    }
}

/// Groups consecutive items by source folder. The scan already sorts by group,
/// so this preserves its order while collecting each folder's apps.
/// The last two components of a folder path. The absolute path inside the
/// app's sandbox is noise on a phone, and printing it leaks storage layout.
fn short_path(path: &Path) -> String {
    let mut parts: Vec<String> = path
        .components()
        .filter_map(|part| match part {
            std::path::Component::Normal(name) => Some(name.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    let parts = parts.split_off(parts.len().saturating_sub(2));
    if parts.is_empty() {
        return String::from("app storage");
    }
    parts.join("/")
}

/// A quiet line of explanation, aligned with the card content it belongs to.
fn note(ui: &mut Ui, p: &theme::Palette, text: &str) {
    ui.horizontal(|ui| {
        ui.add_space(theme::SIDE + 14.0);
        ui.add(egui::Label::new(RichText::new(text).size(11.5).color(p.faint)).wrap());
    });
}

fn group_items(items: &[Item]) -> Vec<(String, Vec<Item>)> {
    let mut groups: Vec<(String, Vec<Item>)> = Vec::new();
    for item in items {
        match groups.last_mut() {
            Some((group, bucket)) if group == &item.group => bucket.push(item.clone()),
            _ => groups.push((item.group.clone(), vec![item.clone()])),
        }
    }
    groups
}

fn style(prefs: &prefs::Preferences) -> egui::Style {
    let p = theme::Palette::new(prefs.accent, prefs.opaque);
    let mut style = egui::Style::default();
    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = Color32::TRANSPARENT;
    visuals.window_fill = p.base;
    visuals.extreme_bg_color = p.base;
    visuals.override_text_color = Some(p.text);
    visuals.widgets.noninteractive.bg_stroke = Stroke::NONE;
    visuals.widgets.inactive.bg_fill = p.glass;
    visuals.widgets.inactive.weak_bg_fill = p.glass;
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, p.text);
    visuals.selection.bg_fill = p.accent;
    visuals.selection.stroke = Stroke::new(1.0_f32, p.ink);
    style.visuals = visuals;
    style.spacing.item_spacing = vec2(8.0, 8.0);
    style.spacing.button_padding = vec2(12.0, 8.0);
    style.spacing.interact_size = vec2(theme::TAP, theme::TAP);
    style
}
