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
//! import from the drop folder, launch through the host, show bundle details,
//! hide and restore apps, and read the log. What it cannot: show a system file
//! picker, clear per-app data, or reach the clipboard and share sheet. Those
//! three are explicit stubs that write a line to the log rather than pretend.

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

pub enum Action {
    Launch(PathBuf),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Library,
    Settings,
    Logs,
}

/// One drawable library item, cloned out of the scan so the grid can hold
/// `&mut self` while painting.
#[derive(Clone)]
struct Item {
    path: PathBuf,
    name: String,
    group: String,
    info: Arc<library::AppInfo>,
}

pub struct LauncherUi {
    data: Data,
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
        let before = self.prefs.clone();
        let palette = theme::Palette::new(self.prefs.accent, self.prefs.opaque);

        ctx.begin_frame(raw);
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
        if before != self.prefs {
            if let Err(error) = self.prefs.save(&self.settings_file) {
                wlog!(self.data.log, "launcher settings: {error:#}");
                self.notice = Some("Settings could not be saved — see the log.".into());
            }
        }
        let output = ctx.end_frame();
        (ctx, output, self.pending.take())
    }

    /// Called when the host returns from a guest so the library re-scans.
    pub fn reloaded(&mut self) {
        self.rescan();
        if self.page == Page::Logs {
            self.load_log();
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
                if theme::pill(ui, "Import", &p, false).clicked() {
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
                for (group, items) in &groups {
                    ui.horizontal(|ui| {
                        ui.add_space(theme::SIDE + 2.0);
                        theme::Glyph::Folder.paint(
                            ui.painter(),
                            Rect::from_min_size(ui.cursor().min, Vec2::splat(14.0)),
                            p.faint,
                        );
                        ui.add_space(18.0);
                        ui.label(
                            RichText::new(group.to_uppercase())
                                .size(11.0)
                                .color(p.faint),
                        );
                    });
                    ui.add_space(8.0);
                    let available = (ui.available_width() - 2.0 * theme::SIDE).max(1.0);
                    let columns = ((available / 78.0).floor() as usize).clamp(3, 5);
                    let cell_width = available / columns as f32;
                    for row in items.chunks(columns) {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 0.0;
                            ui.add_space(theme::SIDE);
                            for item in row {
                                self.app_cell(ui, &p, item, cell_width, &mut launch, &mut info);
                            }
                        });
                        ui.add_space(10.0);
                    }
                }
                if !empty {
                    ui.add_space(2.0);
                    ui.vertical_centered(|ui| {
                        ui.label(
                            RichText::new("Touch and hold an app for details")
                                .size(11.0)
                                .color(p.faint),
                        );
                    });
                    ui.add_space(18.0);
                }
                if ui.input(|i| i.pointer.any_released()) {
                    self.pressed = None;
                }
            });

        if import {
            self.import_drop();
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
        let icon_side = (cell_width - 14.0).clamp(46.0, 62.0);
        let height = icon_side + 32.0;
        let (rect, response) = ui.allocate_exact_size(vec2(cell_width, height), Sense::click());
        response
            .widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, &item.name));
        if response.is_pointer_button_down_on() {
            ui.painter()
                .rect_filled(rect.shrink2(vec2(4.0, 2.0)), 16.0, p.glass);
        }
        let texture = self
            .icons
            .texture(ui.ctx(), &item.path, item.info.icon.as_ref());
        let icon_rect = Rect::from_center_size(
            pos2(rect.center().x, rect.top() + icon_side / 2.0 + 2.0),
            Vec2::splat(icon_side),
        );
        theme::app_icon(ui, icon_rect, texture.as_ref(), &item.name, p);
        let budget = ((cell_width - 6.0) / 6.4) as usize;
        let label = library::elide(&item.name, budget.clamp(5, 20));
        ui.painter().text(
            pos2(rect.center().x, rect.bottom() - 13.0),
            Align2::CENTER_CENTER,
            label,
            FontId::proportional(12.0),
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
        ui.add_space(28.0);
        ui.vertical_centered(|ui| {
            let (rect, _) = ui.allocate_exact_size(Vec2::splat(64.0), Sense::hover());
            ui.painter().circle_filled(rect.center(), 30.0, p.glass);
            ui.painter()
                .circle_stroke(rect.center(), 30.0, Stroke::new(1.0_f32, p.edge));
            theme::Glyph::Import.paint(
                ui.painter(),
                Rect::from_center_size(rect.center(), Vec2::splat(26.0)),
                p.muted,
            );
            ui.add_space(16.0);
            ui.label(RichText::new("No apps yet").size(18.0).color(p.text));
            ui.add_space(6.0);
            ui.add(
                egui::Label::new(
                    RichText::new("Copy .ipa files into the import folder, then tap Import.")
                        .size(13.0)
                        .color(p.muted),
                )
                .wrap(),
            );
            ui.add_space(8.0);
            ui.add(
                egui::Label::new(
                    RichText::new(library::elide(&self.import.display().to_string(), 64))
                        .size(11.0)
                        .monospace()
                        .color(p.faint),
                )
                .wrap(),
            );
        });
        ui.add_space(24.0);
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
        let mut restore = None;
        let mut accent = self.prefs.accent;

        ScrollArea::vertical()
            .auto_shrink([false, false])
            .drag_to_scroll(true)
            .show(ui, |ui| {
                theme::section(ui, &p, "Appearance");
                theme::card(ui, &p, |ui| {
                    self.accent_row(ui, &p, accent, &mut accent);
                    let mut opaque = self.prefs.opaque;
                    if theme::toggle_row(ui, &p, false, "Reduce transparency", &mut opaque) {
                        self.prefs.opaque = opaque;
                    }
                });

                theme::section(ui, &p, "Library");
                theme::card(ui, &p, |ui| {
                    theme::value_row(
                        ui,
                        &p,
                        true,
                        "Import folder",
                        &self.import.display().to_string(),
                    );
                });
                ui.horizontal(|ui| {
                    ui.add_space(theme::SIDE + 14.0);
                    ui.add(
                        egui::Label::new(
                            RichText::new("Files copied here appear in the library after Import.")
                                .size(11.5)
                                .color(p.faint),
                        )
                        .wrap(),
                    );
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
                            ui.painter().rect_filled(button, 12.0, p.glass);
                            ui.painter()
                                .rect_stroke(button, 12.0, Stroke::new(1.0_f32, p.edge));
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

                theme::section(ui, &p, "Activity");
                theme::card(ui, &p, |ui| {
                    if theme::tap_row(ui, &p, true, "View log", None).clicked() {
                        open_logs = true;
                    }
                });

                theme::section(ui, &p, "About");
                theme::card(ui, &p, |ui| {
                    theme::value_row(ui, &p, true, "Wineglass Android", env!("CARGO_PKG_VERSION"));
                    theme::value_row(ui, &p, false, "Accent", p.accent_name());
                });
                ui.add_space(28.0);
            });

        if accent != self.prefs.accent {
            self.prefs.accent = accent;
        }
        if let Some(path) = restore {
            self.prefs.restore(&path);
            wlog!(self.data.log, "restored hidden app {}", path.display());
        }
        if open_logs {
            self.page = Page::Logs;
            self.log_notice = None;
            self.load_log();
        }
    }

    fn accent_row(&mut self, ui: &mut Ui, p: &theme::Palette, current: usize, chosen: &mut usize) {
        let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 64.0), Sense::hover());
        theme::divider(ui, p, rect.top(), true);
        ui.painter().text(
            pos2(rect.left(), rect.center().y),
            Align2::LEFT_CENTER,
            "Accent",
            FontId::proportional(15.5),
            p.text,
        );
        for (index, accent) in theme::ACCENTS.iter().enumerate() {
            let center = pos2(
                rect.right() - 24.0 - (theme::ACCENTS.len() - 1 - index) as f32 * 44.0,
                rect.center().y,
            );
            let target = Rect::from_center_size(center, Vec2::splat(theme::TAP));
            let response = ui.interact(target, egui::Id::new(("accent", index)), Sense::click());
            let color = Color32::from_rgb(accent.rgb.0, accent.rgb.1, accent.rgb.2);
            ui.painter().circle_filled(center, 13.0, color);
            if current == index {
                ui.painter()
                    .circle_stroke(center, 17.0, Stroke::new(1.5_f32, p.text));
            }
            if response.clicked() {
                *chosen = index;
            }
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
                "log copy: the clipboard bridge is pending, nothing was copied"
            );
            self.log_notice =
                Some("Copy needs the clipboard bridge, which is pending. Logged.".into());
        }
        if share {
            wlog!(
                self.data.log,
                "log share: the share sheet bridge is pending, nothing was shared"
            );
            self.log_notice =
                Some("Share needs the share sheet bridge, which is pending. Logged.".into());
        }
        if refresh {
            self.load_log();
            self.log_notice = None;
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
                                    ui.vertical(|ui| {
                                        ui.add_space(2.0);
                                        ui.label(
                                            RichText::new(library::elide(&info.name, 22))
                                                .size(19.0)
                                                .color(p.text),
                                        );
                                        ui.add_space(2.0);
                                        ui.label(
                                            RichText::new(library::elide(&info.id, 34))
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
                                theme::value_row(ui, &p, true, "Source", &group);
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
        ui.add_space(10.0);
        ui.horizontal(|ui| {
            ui.add_space(theme::SIDE - 6.0);
            if theme::icon_button(ui, theme::Glyph::Back, p, "Back").clicked() {
                back = true;
            }
            ui.add_space(8.0);
            ui.label(RichText::new(title).size(26.0).color(p.text));
        });
        ui.add_space(4.0);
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
