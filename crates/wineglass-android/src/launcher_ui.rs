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
pub(crate) mod library;
#[path = "launcher/logview.rs"]
mod logview;
#[path = "launcher/prefs.rs"]
mod prefs;
#[path = "launcher/theme.rs"]
mod theme;
/// Durable record of imports that failed, so a rejected file is still named
/// after the activity is recreated instead of vanishing with the notice bar.
#[path = "launcher/error_surface_for_failed_import.rs"]
mod import_failures;
/// Launcher chrome text: the catalogue of every string this file shows, the
/// locale it resolves against, and the persisted choice of language.
#[path = "launcher/localisation_scaffolding_for_launcher_strings.rs"]
mod strings;

/// Short build ID (`XXXX-XXXX`, e.g. `D231-76HV`) supplied by build.rs;
/// different on every build so the user can tell which engine is loaded.
/// Falls back to the raw revision when built without build.rs env.
const BUILD_ID: &str = match option_env!("WINEGLASS_BUILD_ID") {
    Some(id) => id,
    None => match option_env!("WINEGLASS_COMMIT") {
        Some(commit) => commit,
        None => "unavailable",
    },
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
    PickFolder,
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
    /// Failures the last scans reported, kept on disk so the notice survives a
    /// restart and repeated failures of one file merge instead of repeating.
    failures: import_failures::ImportFailureLog,
    failures_file: PathBuf,
    /// Translations for the text below, and the locale they resolve against.
    catalogue: strings::Catalogue,
    locale: strings::Locale,
}

impl LauncherUi {
    pub fn new(data: Data) -> Self {
        let settings_file = data.paths.files.join("launcher.json");
        let failures_file = data.paths.files.join("import-failures.tsv");
        let (catalogue, string_warnings) = strings::load_catalogue(&data.paths.files);
        for warning in &string_warnings {
            wlog!(data.log, "strings: {warning}");
        }
        let (preferred, preference_warning) = strings::load_preference(&data.paths.files);
        if let Some(warning) = &preference_warning {
            wlog!(data.log, "strings: {warning}");
        }
        let locale = resolve_locale(&catalogue, preferred, data.locale.as_deref());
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
            ctx: Self::fresh_context(),
            prefs,
            settings_file,
            width: 360.0,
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
            failures: import_failures::ImportFailureLog::new(),
            failures_file,
            catalogue,
            locale,
        };
        let failures = launcher.load_failures();
        launcher.failures = failures;
        // A failure from a previous run is still news, so it shows until the
        // user acts on it; a scan that finds something newer says that instead.
        launcher.notice = launcher.failures.notice();
        launcher.rescan();
        launcher
    }

    /// Reads the persisted failure record, treating a missing or unreadable file
    /// as "nothing recorded yet" rather than losing the launcher over it.
    fn load_failures(&self) -> import_failures::ImportFailureLog {
        match import_failures::ImportFailureLog::load(&self.failures_file) {
            Ok(log) => log,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                import_failures::ImportFailureLog::new()
            }
            Err(error) => {
                wlog!(
                    self.data.log,
                    "import failures unreadable: {error} (starting a new record)"
                );
                import_failures::ImportFailureLog::new()
            }
        }
    }

    /// Writes the failure record, reporting a failure to write it to the log
    /// rather than the notice bar: losing the record is not the user's problem.
    fn save_failures(&self) {
        if let Err(error) = self.failures.save(&self.failures_file) {
            wlog!(self.data.log, "import failures not saved: {error}");
        }
    }

    /// The launcher's text for `key`, in the locale the user gets.
    ///
    /// The source catalogue is the launcher's own English, so a missing
    /// translation falls back to exactly the string this file used to hold.
    fn t<'a>(&'a self, key: &'a str) -> &'a str {
        self.catalogue
            .text(&self.locale, key)
            .map(|(text, _)| text)
            .or_else(|| strings::source_text(key))
            .unwrap_or(key)
    }

    /// [`t`](Self::t) with the call site's arguments filled into its `{0}`,
    /// `{1}` slots, so a translated string keeps its own word order.
    fn tf(&self, key: &str, args: &[&str]) -> String {
        strings::format(self.t(key), args)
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
        // Prefer the ratio the viewport reports. Overriding it here fights
        // egui's own zoom bookkeeping: the value only takes effect on the next
        // frame, so a multi pass frame laid some passes out at a different
        // scale, and a pass that saw no overflow reset every scroll offset.
        let scaled_by_viewport = raw
            .viewports
            .get(&egui::ViewportId::ROOT)
            .is_some_and(|viewport| viewport.native_pixels_per_point.is_some());
        if !scaled_by_viewport {
            ctx.set_pixels_per_point(pixels_per_point);
        }
        let key = (self.prefs.accent, self.prefs.opaque);
        if self.styled != Some(key) {
            ctx.set_style(style(&self.prefs));
            self.styled = Some(key);
        }
        let screen_rect = raw.screen_rect;
        if let Some(rect) = screen_rect {
            self.width = rect.width();
        } else if size[0] > 0 && pixels_per_point > 0.0 {
            self.width = size[0] as f32 / pixels_per_point;
        }
        let _ = pixels_per_point;
        let time = raw.time;
        // Extra passes must see exactly the same viewport as the first one. A
        // bare `RawInput` loses the viewport's native pixel ratio, which makes
        // egui lay the next pass out at 1x; on a phone that pass sees a display
        // several times taller than the content, so it clamps every scroll
        // offset back to zero and the launcher cannot scroll at all.
        let settled_input = RawInput {
            events: Vec::new(),
            ..raw.clone()
        };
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
            ctx.begin_frame(input.take().unwrap_or_else(|| settled_input.clone()));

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
                    self.notice = Some(self.t("settings.save_failed").into());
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

    /// Drops cached icon textures after the renderer behind them is gone. The
    /// host calls this when it recreates the Vulkan surface, otherwise the
    /// library draws placeholder tiles until the process restarts.
    pub fn forget_textures(&mut self) {
        self.icons.clear();
        // The font atlas is an egui texture too, and egui only sends a texture
        // the first time it is created. A renderer that is built after the
        // window comes back has no atlas, so egui_wgpu silently skips every
        // mesh that uses it and the app shows nothing but the clear colour.
        // A fresh context re-creates the atlas and uploads it again.
        self.ctx = Self::fresh_context();
        self.styled = None;
    }

    fn fresh_context() -> Context {
        let ctx = Context::default();
        // A finger drag over text was selecting it instead of scrolling the
        // page, so nothing in the launcher opts into selection.
        ctx.style_mut(|style| style.interaction.selectable_labels = false);
        ctx
    }

    /// The orientation the bundle asked for, so the host can turn the phone the
    /// way the app expects before the guest starts drawing.
    pub fn orientation_for(&self, path: &Path) -> library::LaunchOrientation {
        self.entries
            .iter()
            .find(|entry| entry.path == path)
            .map(|entry| entry.info.orientation)
            .unwrap_or_default()
    }

    /// Surfaces a host-side failure (a launch that could not start, storage
    /// trouble) in the same notice bar the import flow uses, so the reason is
    /// visible in the app instead of only in the log.
    pub fn failed(&mut self, message: impl Into<String>) {
        let message = message.into();
        wlog!(self.data.log, "notice: {message}");
        self.notice = Some(message);
    }

    /// The saved IPA folder to re-check, if the user picked one and left the
    /// "check on resume" setting on.
    pub fn folder_to_check(&self) -> Option<String> {
        if !self.prefs.rescan_on_resume {
            return None;
        }
        self.prefs.folder_tree.clone()
    }

    /// Called when the host returns from a guest so the library re-scans.
    pub fn reloaded(&mut self) {
        if self.prefs.rescan_on_resume {
            wlog!(self.data.log, "resume: rescanning the library");
            let _ = self.rescan();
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
                    .unwrap_or_else(|| self.t("app.fallback_name").to_owned());
                wlog!(self.data.log, "import: picker delivered {}", path.display());
                // Only a scan that found a problem says anything; a successful
                // import is visible as the new tile.
                let _ = self.rescan();
                let _ = name;
            }
            crate::intent::PickOutcome::Cancelled => {
                wlog!(self.data.log, "import: picker cancelled");
                self.notice = None;
            }
            crate::intent::PickOutcome::Failed(error) => {
                wlog!(self.data.log, "import: picker failed: {error}");
                self.notice = Some(self.tf("import.failed", &[&format!("{error}")]));
            }
            crate::intent::PickOutcome::Folder {
                imported,
                failed,
                label,
                tree,
                detail,
            } => {
                wlog!(
                    self.data.log,
                    "import: folder {label} delivered {imported} app(s), {failed} skipped: {detail}"
                );
                // Remember the folder so Settings shows it and the next resume
                // checks it again without anyone having to re-pick it.
                self.prefs.folder_label = Some(label.clone());
                self.prefs.folder_tree = Some(tree);
                let clean = self.rescan();
                // A good import is visible as the new tile, so it stays out of
                // the notice bar; only files that could not be read are worth
                // saying out loud.
                if failed > 0 || !clean {
                    self.notice = Some(format!(
                        "{label}: {failed} file(s) could not be read — see the log."
                    ));
                }
            }
        }
    }

    /// Rebuilds the library list. Returns whether the scan was clean, so a
    /// caller can decide between a success message and the reported problem.
    fn rescan(&mut self) -> bool {
        let (entries, warnings) =
            library::scan(&self.apps, &self.import, &mut self.cache, &self.data.log);
        for warning in &warnings {
            wlog!(self.data.log, "library: {warning}");
        }
        // A bundle the scan could not read is an import that failed with a name
        // attached, so it goes into the durable record: the notice bar alone
        // forgets it on the next frame that clears, and an activity restart used
        // to lose it entirely.
        let mut recorded = false;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_secs())
            .unwrap_or(0);
        for warning in &warnings {
            if let Some(path) = warning.strip_prefix("unreadable bundle: ") {
                let name = Path::new(path)
                    .file_name()
                    .map(|leaf| leaf.to_string_lossy().into_owned())
                    .unwrap_or_else(|| path.to_owned());
                // A rescan is not a retry: the same file being unreadable again
                // on the next scan is the same failure, so recording it once
                // keeps the count meaning "times the import was attempted"
                // instead of "times the launcher looked".
                if !self.failures.entries().iter().any(|known| known.name == name
                    && known.reason == "unreadable bundle")
                {
                    self.failures.record(&name, "unreadable bundle", now);
                    recorded = true;
                }
            }
        }
        if recorded {
            wlog!(self.data.log, "{}", self.failures.log_line());
            self.save_failures();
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
        warnings.is_empty()
    }

    // ---------------------------------------------------------------- library

    fn library(&mut self, ui: &mut Ui, p: theme::Palette) {
        let mut launch = None;
        let mut info = None;
        let mut import = false;
        let mut settings = false;

        ui.add_space(8.0);
        ui.horizontal(|ui| {
            ui.add_space(theme::SIDE);
            ui.label(RichText::new("Library").size(28.0).color(p.text));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.add_space(theme::SIDE - 8.0);
                if theme::icon_button(ui, theme::Glyph::Gear, &p, self.t("settings.title")).clicked() {
                    settings = true;
                }
                ui.add_space(8.0);
                if theme::pill(ui, "Import", &p, true).clicked() {
                    import = true;
                }
            });
        });
        ui.add_space(12.0);
        self.notice_bar(ui, &p);

        let items = self.visible_items();
        let groups = group_items(&items);
        let empty = groups.is_empty();

        ScrollArea::vertical()
            .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
            .id_source("library-scroll")
            .auto_shrink([false, false])
            // Touch scrolling is done by the host's gesture arbitration, which
            // ends the press as soon as the finger travels. Leaving egui's own
            // drag scrolling on makes it read that aborted press as a fling and
            // keep adding movement of its own after the finger is gone.
            .drag_to_scroll(false)
            .show(ui, |ui| {
                if empty {
                    self.empty_state(ui, &p);
                }
                for (index, (group, items)) in groups.iter().enumerate() {
                    if index > 0 {
                        ui.add_space(24.0);
                    }
                    ui.horizontal(|ui| {
                        ui.add_space(theme::SIDE + 2.0);
                        ui.label(
                            RichText::new(display_folder_name(group, self.t("apps.imported")))
                                .size(15.0)
                                .color(p.text),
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
            // Starting another import is the user acknowledging what failed last
            // time; the notice bar has no dismiss control of its own. The record
            // stays on disk, so the file is still named if it fails again.
            if !self.failures.is_acknowledged() {
                self.failures.acknowledge();
                self.save_failures();
            }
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
        // A consistent tile rhythm: icon, 8 dp breathing room, one label line.
        let height = icon_side + 28.0;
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
            pos2(rect.center().x, rect.top() + icon_side / 2.0),
            Vec2::splat(icon_side),
        );
        theme::app_icon(ui, icon_rect, texture.as_ref(), &item.name, p);
        // Measured against the cell, so a long name is shortened with an
        // ellipsis instead of being clipped by the screen edge.
        let font = FontId::proportional(12.0);
        let label = theme::elide_to(ui, &item.name, font.clone(), cell_width - 2.0);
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
        // Holding a tile opens the app menu without waiting for the finger to
        // lift, which is how a phone launcher is expected to behave.
        let held_long = self
            .pressed
            .as_ref()
            .filter(|(held, at)| held == &item.path && at.elapsed().as_millis() >= 450)
            .is_some();
        if held_long && response.is_pointer_button_down_on() {
            self.pressed = None;
            *info = Some(item.path.clone());
        }
        if response.clicked() {
            // A hold that already opened the sheet cleared `pressed`, so this
            // click is either a tap or a hold that lifted before a frame ran.
            if let Some((held, at)) = self.pressed.take() {
                if held.as_path() == item.path.as_path() {
                    if at.elapsed().as_millis() >= 450 {
                        *info = Some(item.path.clone());
                    } else {
                        *launch = Some(item.path.clone());
                    }
                }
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
                        RichText::new(self.t("apps.empty"))
                            .size(13.0)
                            .color(p.muted),
                    )
                    .wrap(),
                );
            });
        });
    }

    // --------------------------------------------------------------- settings

    fn settings_page(&mut self, ui: &mut Ui, p: theme::Palette) {
        let title = self.t("settings.title").to_owned();
        if self.back_header(ui, &p, &title) {
            self.page = Page::Library;
            return;
        }
        self.notice_bar(ui, &p);
        let mut open_logs = false;
        let mut pick_folder = false;
        let mut restore = None;

        ScrollArea::vertical()
            .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
            .id_source("settings-scroll")
            .auto_shrink([false, false])
            // Touch scrolling is done by the host's gesture arbitration, which
            // ends the press as soon as the finger travels. Leaving egui's own
            // drag scrolling on makes it read that aborted press as a fling and
            // keep adding movement of its own after the finger is gone.
            .drag_to_scroll(false)
            .show(ui, |ui| {
                theme::section(ui, &p, "Appearance");
                theme::card(ui, &p, |ui| {
                    let icon = format!("{} dp", self.prefs.icon_size);
                    if theme::tap_row(ui, &p, true, self.t("settings.icon_size"), Some(&icon), false).clicked() {
                        self.prefs.icon_size = match self.prefs.icon_size {
                            48 => 56,
                            56 => 64,
                            64 => 72,
                            _ => 48,
                        };
                    }
                    let columns = format!("{} columns", self.prefs.columns);
                    if theme::tap_row(ui, &p, false, "Grid", Some(&columns), false).clicked() {
                        self.prefs.columns = if self.prefs.columns >= 5 {
                            4
                        } else {
                            self.prefs.columns + 1
                        };
                    }
                });

                theme::section(ui, &p, "Folders");
                theme::card(ui, &p, |ui| {
                    // One row: the folder of IPAs to watch. The value shows the
                    // folder that is actually in use, so picking one visibly
                    // changes something instead of leaving the button saying
                    // the same thing forever.
                    let value = self
                        .prefs
                        .folder_label
                        .clone()
                        .unwrap_or_else(|| "Choose…".into());
                    if theme::tap_row(ui, &p, true, "IPA folder", Some(&value), false).clicked() {
                        pick_folder = true;
                    }
                    let mut rescan = self.prefs.rescan_on_resume;
                    if theme::toggle_row(ui, &p, false, self.t("settings.rescan"), &mut rescan)
                    {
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
                    theme::section(ui, &p, self.t("settings.hidden"));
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
                    if theme::tap_row(ui, &p, true, self.t("settings.log"), None, true).clicked() {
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
                    theme::value_row(ui, &p, false, "Build ID", BUILD_ID);
                });
                ui.add_space(28.0);
            });

        if let Some(path) = restore {
            self.prefs.restore(&path);
            wlog!(self.data.log, "restored hidden app {}", path.display());
        }
        if pick_folder {
            wlog!(self.data.log, "import: opening the folder picker");
            self.pending = Some(Action::PickFolder);
            self.notice = None;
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
                RichText::new(self.tf(
                    "log.tail",
                    &[&(logview::TAIL_LIMIT / 1024).to_string()],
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
            .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
            .id_source("log-scroll")
            .auto_shrink([false, false])
            // Touch scrolling is done by the host's gesture arbitration, which
            // ends the press as soon as the finger travels. Leaving egui's own
            // drag scrolling on makes it read that aborted press as a fling and
            // keep adding movement of its own after the finger is gone.
            .drag_to_scroll(false)
            .stick_to_bottom(true)
            .show(ui, |ui| {
                egui::Frame::none()
                    .inner_margin(Margin::symmetric(theme::SIDE, 10.0))
                    .show(ui, |ui| {
                        ui.add(
                            egui::Label::new(
                                RichText::new(&text).monospace().size(11.0).color(p.text),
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
            self.log_notice = None;
        }
        if share {
            wlog!(
                self.data.log,
                "log share: handing {} characters to the share sheet bridge",
                text.chars().count()
            );
            self.pending = Some(Action::ShareText(text.clone()));
            self.log_notice = None;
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
                    self.log_notice = None;
                }
                Err(error) => {
                    wlog!(self.data.log, "log clear: {error}");
                    self.log_notice = Some(self.tf("log.clear_failed", &[&format!("{error}")]));
                }
            }
        }
    }

    fn load_log(&mut self) {
        let path = self.data.paths.log_file();
        match logview::read_tail(&path, logview::TAIL_LIMIT) {
            Ok(text) if text.trim().is_empty() => {
                self.log_text = Some(self.t("log.empty").into());
            }
            Ok(text) => self.log_text = Some(text),
            Err(error) => {
                wlog!(self.data.log, "log viewer: {error}");
                self.log_text = Some(self.tf(
                        "log.read_failed",
                        &[&path.display().to_string(), &format!("{error}")],
                    ));
            }
        }
    }

    // ------------------------------------------------------------------ sheet

    /// Starts a bundle and remembers that it was opened.
    fn start(&mut self, path: &Path) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        self.prefs.mark_opened(path, now);
        self.pending = Some(Action::Launch(path.to_path_buf()));
    }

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
        let mut remove = false;
        let sheet_notice = self.sheet_notice.clone();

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

        let width = (screen.width() - 16.0).clamp(260.0, 480.0);
        let content_width = width - 2.0 * theme::SIDE;
        let max_height = (screen.height() - 48.0).max(220.0);
        // Frame padding, the gap above the actions and the action row are fixed
        // heights, so the details scroll gets exactly what is left. Deriving it
        // instead of picking a constant keeps the action row on screen when the
        // display is short.
        let details_max =
            (max_height - 2.0 * theme::SIDE - 16.0 - 2.0 * theme::TAP - 8.0 - 24.0).max(96.0);
        egui::Area::new(egui::Id::new("app-sheet"))
            .order(Order::Foreground)
            .anchor(Align2::CENTER_BOTTOM, vec2(0.0, -12.0))
            .show(ctx, |ui| {
                egui::Frame::none()
                    .fill(p.sheet)
                    .stroke(Stroke::new(1.0_f32, p.edge))
                    .rounding(Rounding::same(theme::CARD))
                    .inner_margin(Margin::same(theme::SIDE))
                    .show(ui, |ui| {
                        ui.set_width(content_width);
                        ScrollArea::vertical()
                            .scroll_bar_visibility(
                                egui::scroll_area::ScrollBarVisibility::AlwaysHidden,
                            )
                            .id_source("app-details")
                            .max_height(details_max)
                            .auto_shrink([false, true])
                            // Touch scrolling is done by the host's gesture arbitration, which
                            // ends the press as soon as the finger travels. Leaving egui's own
                            // drag scrolling on makes it read that aborted press as a fling and
                            // keep adding movement of its own after the finger is gone.
                            .drag_to_scroll(false)
                            .show(ui, |ui| {
                                ui.set_width(content_width);
                                ui.horizontal(|ui| {
                                    let (rect, _) =
                                        ui.allocate_exact_size(Vec2::splat(56.0), Sense::hover());
                                    let texture =
                                        self.icons.texture(ctx, &path, info.icon.as_ref());
                                    theme::app_icon(ui, rect, texture.as_ref(), &info.name, &p);
                                    ui.add_space(12.0);
                                    let room = (content_width - 56.0 - 68.0).max(80.0);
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
                                        ui.add_space(4.0);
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
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        if theme::icon_button(ui, theme::Glyph::Close, &p, "Close")
                                            .clicked()
                                        {
                                            close = true;
                                        }
                                    });
                                });
                                ui.add_space(12.0);
                                theme::value_row(
                                    ui,
                                    &p,
                                    false,
                                    "Source",
                                    &display_folder_name(&group, self.t("apps.imported")),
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
                                    self.t("common.last_opened"),
                                    &library::opened_label(opened),
                                );
                            });
                        ui.add_space(16.0);
                        if let Some(note) = &sheet_notice {
                            ui.label(RichText::new(note).size(12.0).color(p.muted));
                            ui.add_space(8.0);
                        }
                        // Actions are outside the details scroll: they remain
                        // visible and reachable on any portrait display.
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 12.0;
                            if theme::wide_button(ui, "Open", &p, true).clicked() {
                                open = true;
                            }
                        });
                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 12.0;
                            let half = (content_width - 12.0) / 2.0;
                            ui.allocate_ui_with_layout(
                                vec2(half, theme::TAP),
                                Layout::top_down(Align::Min),
                                |ui| {
                                    if theme::outlined_button(ui, self.t("detail.hide"), &p).clicked() {
                                        hide = true;
                                    }
                                },
                            );
                            ui.allocate_ui_with_layout(
                                vec2(half, theme::TAP),
                                Layout::top_down(Align::Min),
                                |ui| {
                                    if theme::outlined_button(ui, "Remove", &p).clicked() {
                                        remove = true;
                                    }
                                },
                            );
                        });
                    });
            });

        if close {
            self.detail = None;
            self.sheet_notice = None;
        }
        if remove {
            if self.sheet_notice.as_deref() == Some(self.t("remove.confirm")) {
                match std::fs::remove_file(&path) {
                    Ok(()) => {
                        wlog!(
                            self.data.log,
                            "removed app {} ({})",
                            info.name,
                            path.display()
                        );
                        self.prefs.forget(&path);
                        self.detail = None;
                        self.sheet_notice = None;
                        // The tile disappearing is the confirmation; nothing to
                        // announce.
                        let _ = self.rescan();
                    }
                    Err(error) => {
                        wlog!(
                            self.data.log,
                            "remove failed for {} ({}): {error}",
                            info.name,
                            path.display()
                        );
                        let message = self.tf("remove.failed", &[&info.name, &format!("{error}")]);
                        self.sheet_notice = Some(message.clone());
                        self.notice = Some(message);
                    }
                }
            } else {
                wlog!(
                    self.data.log,
                    "remove: waiting for confirmation on {}",
                    info.name
                );
                self.sheet_notice = Some(self.t("remove.confirm").into());
            }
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

/// Picks the locale the launcher's text resolves against: the language the user
/// chose, else the device's, matched against the translations actually installed
/// by RFC 4647 lookup, and the source language when nothing matches.
fn resolve_locale(
    catalogue: &strings::Catalogue,
    preferred: Option<strings::Locale>,
    system: Option<&str>,
) -> strings::Locale {
    let source = strings::Locale::parse(strings::SOURCE_LOCALE).expect("the source tag parses");
    let mut available = catalogue.translated_locales();
    if !available.iter().any(|locale| *locale == source) {
        available.push(source.clone());
    }
    preferred
        .or_else(|| system.and_then(strings::Locale::parse))
        .as_ref()
        .and_then(|range| strings::lookup(range, &available))
        .cloned()
        .unwrap_or(source)
}

/// Groups consecutive items by source folder. The scan already sorts by group,
/// so this preserves its order while collecting each folder's apps.
fn display_folder_name(name: &str, fallback: &str) -> String {
    let leaf = Path::new(name)
        .file_name()
        .unwrap_or_default()
        .to_string_lossy();
    if leaf.is_empty() {
        fallback.to_owned()
    } else {
        leaf.into_owned()
    }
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
    visuals.selection.bg_fill = p.glass_strong;
    visuals.selection.stroke = Stroke::new(1.0_f32, p.text);
    style.visuals = visuals;
    style.spacing.item_spacing = vec2(8.0, 8.0);
    style.spacing.button_padding = vec2(12.0, 8.0);
    style.spacing.interact_size = vec2(theme::TAP, theme::TAP);
    style
}
