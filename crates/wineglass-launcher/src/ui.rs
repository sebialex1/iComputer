use crate::icons::Icon;
use egui::*;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    process::Child,
    sync::{mpsc, Arc},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use wineglass_launcher::{
    read_ipa, scan_folder, AppInfo, LaunchPlan, LogTarget, Preferences, Theme,
};
use wineglass_launcher::{validate_local_path, Folder, PickKind, Picker};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Page {
    Library,
    Appearance,
    Display,
    Input,
    Performance,
    Folders,
    Networking,
    Developer,
    About,
}
pub(crate) const PAGES: [(Page, Icon, &str); 8] = [
    (Page::Appearance, Icon::Appearance, "Appearance"),
    (Page::Display, Icon::Display, "Display"),
    (Page::Input, Icon::Input, "Input"),
    (Page::Performance, Icon::Performance, "Performance"),
    (Page::Folders, Icon::Folder, "Folders"),
    (Page::Networking, Icon::Networking, "Networking"),
    (Page::Developer, Icon::Developer, "Developer"),
    (Page::About, Icon::Info, "About"),
];
pub const ACCENTS: [Color32; 7] = [
    Color32::from_rgb(59, 190, 219),
    Color32::from_rgb(62, 132, 243),
    Color32::from_rgb(145, 86, 217),
    Color32::from_rgb(230, 75, 96),
    Color32::from_rgb(79, 181, 111),
    Color32::from_rgb(241, 161, 67),
    Color32::from_rgb(255, 179, 54),
];
#[derive(Default)]
pub struct WindowAction {
    pub close: bool,
    pub minimize: bool,
    pub toggle_max: bool,
    pub drag: bool,
}
#[derive(Clone, Copy)]
pub struct Colors {
    pub base: Color32,
    pub bottom: Color32,
    pub top: Color32,
    pub pane: Color32,
    pub popup: Color32,
    pub edge: Color32,
    pub line: Color32,
    pub text: Color32,
    pub muted: Color32,
    pub hover: Color32,
    pub field: Color32,
    pub accent: Color32,
    pub red: Color32,
}
impl Colors {
    fn new(light: bool, accent: u8) -> Self {
        let v = Color32::from_rgb;
        let g = Color32::from_gray;
        let accent = ACCENTS[usize::from(accent).min(6)];
        if light {
            Self {
                base: v(240, 243, 245),
                bottom: v(226, 240, 244),
                top: v(245, 248, 249),
                pane: v(229, 234, 236),
                popup: g(249),
                edge: g(170),
                line: g(206),
                text: g(27),
                muted: g(84),
                hover: v(213, 225, 230),
                field: g(231),
                accent,
                red: v(180, 49, 61),
            }
        } else {
            Self {
                base: v(29, 31, 34),
                bottom: v(22, 33, 38),
                top: v(31, 32, 35),
                pane: v(26, 30, 34),
                popup: v(40, 44, 48),
                edge: v(65, 69, 76),
                line: v(48, 53, 57),
                text: v(232, 233, 235),
                muted: v(153, 157, 162),
                hover: v(50, 53, 58),
                field: v(45, 47, 51),
                accent,
                red: v(222, 107, 115),
            }
        }
    }
}
type IndexReply = (Vec<(String, Arc<AppInfo>)>, Option<String>);
struct Tile {
    group: String,
    app: Arc<AppInfo>,
    icon: Option<TextureHandle>,
}
pub struct Launcher {
    pub page: Page,
    pub prefs: Preferences,
    pub color: Colors,
    pub runtime: PathBuf,
    pub network_text: String,
    settings_file: Option<PathBuf>,
    index: Vec<Tile>,
    scan: Option<mpsc::Receiver<IndexReply>>,
    next_scan: Instant,
    search: String,
    detail: Option<PathBuf>,
    notice: Option<(String, bool)>,
    child: Option<Child>,
    close_link: Option<crate::console_close::CloseLink>,
    os_light: bool,
    capture_menu: bool,
    initially_selected: Option<PathBuf>,
    picker: Picker,
    paste_path: Option<String>,
    paste_focus: bool,
}
impl Launcher {
    pub fn new(settings_file: Option<PathBuf>, runtime: PathBuf, ipa: Option<PathBuf>) -> Self {
        let loaded = settings_file.as_deref().map(Preferences::load).transpose();
        let notice = loaded.as_ref().err().map(|e| (e.to_string(), true));
        let mut prefs = loaded.ok().flatten().unwrap_or_default();
        let initially_selected = ipa.and_then(|p| p.canonicalize().ok());
        if let Some(p) = initially_selected.as_ref() {
            if !prefs.files.contains(p) {
                prefs.files.push(p.clone());
            }
            if let Some(f) = &settings_file {
                let _ = prefs.save(f);
            }
        }
        Self {
            page: Page::Library,
            color: Colors::new(false, prefs.accent),
            network_text: prefs.public_hosts.join("\n"),
            prefs,
            runtime,
            settings_file,
            index: vec![],
            scan: None,
            next_scan: Instant::now(),
            search: String::new(),
            detail: None,
            notice,
            child: None,
            close_link: None,
            os_light: false,
            capture_menu: false,
            initially_selected,
            picker: Picker::default(),
            paste_path: None,
            paste_focus: false,
        }
    }
    pub fn set_system_light(&mut self, light: bool) {
        self.os_light = light;
    }
    pub fn invalidate(&mut self, ctx: &Context) {
        self.next_scan = Instant::now();
        ctx.request_repaint();
    }
    pub fn capture_ready(&mut self, ctx: &Context) {
        let (items, error) = collect_index(&self.prefs, &BTreeMap::new());
        self.set_index(ctx, items, error);
        self.next_scan = Instant::now() + Duration::from_secs(60);
    }
    pub fn capture_screen(&mut self, screen: &str) {
        self.page = match screen {
            "appearance" => Page::Appearance,
            "folders" => Page::Folders,
            _ => Page::Library,
        };
        self.detail = if screen == "info" {
            self.index.first().map(|t| t.app.path.clone())
        } else {
            None
        };
        self.capture_menu = screen == "library";
    }
    fn set_index(
        &mut self,
        ctx: &Context,
        items: Vec<(String, Arc<AppInfo>)>,
        error: Option<String>,
    ) {
        let old: BTreeMap<_, _> = self
            .index
            .drain(..)
            .map(|t| (t.app.path.clone(), (t.app, t.icon)))
            .collect();
        self.index = items
            .into_iter()
            .map(|(group, app)| {
                let icon = if let Some((_, icon)) =
                    old.get(&app.path).filter(|(r, _)| Arc::ptr_eq(r, &app))
                {
                    icon.clone()
                } else {
                    app.icon.as_ref().map(|i| {
                        ctx.load_texture(
                            format!("icon {}", app.path.display()),
                            ColorImage::from_rgba_unmultiplied([i.width, i.height], &i.rgba),
                            TextureOptions::LINEAR,
                        )
                    })
                };
                Tile { group, app, icon }
            })
            .collect();
        if let Some(e) = error {
            self.notice = Some((e, true));
        }
    }
    pub fn picker_notice(&self) -> Option<&str> {
        self.notice
            .as_ref()
            .and_then(|(text, bad)| bad.then_some(text.as_str()))
    }

    pub fn picker_busy(&self) -> bool {
        self.picker.busy()
    }

    pub fn browse(&mut self, kind: PickKind, ctx: &Context) {
        self.start_picker(kind, ctx, move || {
            pick(kind)
                .as_deref()
                .map(|p| validate_local_path(kind, p))
                .transpose()
        });
    }

    fn start_picker(
        &mut self,
        kind: PickKind,
        ctx: &Context,
        job: impl FnOnce() -> Result<Option<PathBuf>, String> + Send + 'static,
    ) {
        let wake = ctx.clone();
        match self.picker.begin(kind, job, move || wake.request_repaint()) {
            Ok(()) => self.notice = None,
            Err(e) => self.notice = Some((e, true)),
        }
    }

    fn poll(&mut self, ctx: &Context) {
        if let Some((kind, choice)) = self.picker.poll() {
            match choice {
                Ok(Some(path)) => {
                    match kind {
                        PickKind::Ipa => {
                            if !self.prefs.files.contains(&path) {
                                self.prefs.files.push(path.clone());
                            }
                            self.initially_selected = Some(path);
                            self.paste_path = None;
                        }
                        PickKind::Folder => {
                            if self.prefs.folders.len() < 32
                                && !self.prefs.folders.iter().any(|f| f.path == path)
                            {
                                let name = path
                                    .file_name()
                                    .unwrap_or(path.as_os_str())
                                    .to_string_lossy()
                                    .into_owned();
                                self.prefs.folders.push(Folder { name, path });
                            }
                        }
                    }
                    self.invalidate(ctx);
                }
                Ok(None) => {}
                Err(e) => self.notice = Some((e, true)),
            }
        }
        if let Some(rx) = &self.scan {
            match rx.try_recv() {
                Ok((items, e)) => {
                    self.scan = None;
                    self.set_index(ctx, items, e);
                }
                Err(mpsc::TryRecvError::Disconnected) => self.scan = None,
                Err(mpsc::TryRecvError::Empty) => return,
            }
        }
        if Instant::now() >= self.next_scan {
            self.next_scan = Instant::now()
                + Duration::from_secs(if self.prefs.watch_folders {
                    5
                } else {
                    24 * 3600
                });
            let (tx, rx) = mpsc::channel();
            let prefs = self.prefs.clone();
            let cache = self
                .index
                .iter()
                .map(|t| (t.app.path.clone(), t.app.clone()))
                .collect();
            let wake = ctx.clone();
            std::thread::spawn(move || {
                let _ = tx.send(collect_index(&prefs, &cache));
                wake.request_repaint();
            });
            self.scan = Some(rx);
        }
        if self.prefs.watch_folders || self.child.is_some() {
            ctx.request_repaint_after(Duration::from_secs(1));
        }
        if let Some(child) = self.child.as_mut() {
            if let Ok(Some(outcome)) = child.try_wait() {
                self.child = None;
                self.close_link = None;
                if !outcome.success() {
                    self.notice = Some((
                        format!("Wineglass exited ({outcome}). See its runtime log."),
                        true,
                    ));
                }
            }
        }
    }
    fn launch(&mut self, path: &Path) {
        if self.child.is_some() {
            self.notice = Some((
                "Close the running game before starting another.".into(),
                true,
            ));
            return;
        }
        let started = SystemTime::now();
        let show_console = cfg!(any(windows, target_os = "linux")) && self.prefs.game_log_console;
        let close_link = (cfg!(windows) && show_console)
            .then(crate::console_close::CloseLink::new)
            .transpose();
        let close_warning = close_link.as_ref().err().is_some();
        let close_link = close_link.ok().flatten();
        match crate::distribution::verify_runtime(&self.runtime)
            .and_then(|_| LaunchPlan::new(&self.runtime, path, &self.prefs))
            .and_then(|p| {
                let mut cmd = p.command();
                if let Some(link) = &close_link {
                    link.configure(&mut cmd);
                }
                cmd.spawn().map_err(anyhow::Error::from)
            }) {
            Ok(child) => {
                let target = LogTarget::enabled(show_console, child.id(), started);
                self.child = Some(child);
                self.close_link = close_link;
                self.detail = None;
                self.prefs.last_opened.insert(path.to_owned(), now());
                self.notice = Some(("Wineglass started".into(), false));
                if close_warning {
                    self.notice = Some((
                        "Game launched; console close link unavailable.".into(),
                        true,
                    ));
                }
                if let Some(target) = target {
                    if let Err(e) = crate::log_console::open(
                        target,
                        self.close_link.as_ref().and_then(|link| link.name()),
                    ) {
                        self.notice = Some((
                            format!("Game launched, but the log viewer did not open: {e}"),
                            true,
                        ));
                    }
                }
            }
            Err(e) => self.notice = Some((format!("{e:#}"), true)),
        }
    }
    pub fn paint(&mut self, ctx: &Context) -> WindowAction {
        let before = self.prefs.clone();
        self.poll(ctx);
        let light = self.prefs.theme == Theme::Light
            || (self.prefs.theme == Theme::System && self.os_light);
        let p = Colors::new(light, self.prefs.accent);
        self.color = p;
        let mut v = if light {
            Visuals::light()
        } else {
            Visuals::dark()
        };
        v.override_text_color = Some(p.text);
        v.extreme_bg_color = p.field;
        v.widgets.inactive.bg_fill = p.field;
        v.widgets.inactive.weak_bg_fill = p.field;
        v.widgets.hovered.bg_fill = p.hover;
        v.widgets.hovered.weak_bg_fill = p.hover;
        v.widgets.noninteractive.bg_stroke = Stroke::new(1_f32, p.line);
        v.selection.bg_fill = p.accent;
        v.window_fill = p.popup;
        v.window_stroke = Stroke::new(1_f32, p.edge);
        ctx.set_visuals(v);
        let mut action = WindowAction::default();
        CentralPanel::default()
            .frame(Frame::none())
            .show(ctx, |ui| {
                let r = ui.max_rect();
                let mut m = Mesh::default();
                for (v, c) in [
                    (r.left_top(), p.top),
                    (r.right_top(), p.base),
                    (r.right_bottom(), p.bottom),
                    (r.left_bottom(), p.base),
                ] {
                    m.colored_vertex(v, c);
                }
                m.add_triangle(0, 1, 2);
                m.add_triangle(0, 2, 3);
                ui.painter().add(Shape::mesh(m));
                ui.painter()
                    .rect_stroke(r.shrink(0.5), 10., Stroke::new(1_f32, p.edge));
                self.title(ui, &mut action);
                if self.page == Page::Library {
                    self.library(ui);
                } else {
                    crate::settings::settings(self, ui);
                }
            });
        if let Some(path) = self.detail.clone() {
            self.show_info(ctx, &path);
        }
        if self.capture_menu && self.index.first().is_some() {
            Area::new(Id::new("capture-context"))
                .fixed_pos(pos2(78., 111.))
                .show(ctx, |ui| {
                    Frame::popup(ui.style()).show(ui, |ui| {
                        ui.set_min_width(105.);
                        for (icon, title, color, enabled) in [
                            (Icon::Open, "Open", p.text, true),
                            (Icon::Folder, "Open file location", p.text, true),
                            (Icon::Info, "Info", p.text, true),
                            (Icon::Trash, "Clear data", p.muted, false),
                            (Icon::Hide, "Hide app", p.red, true),
                        ] {
                            icon.menu(ui, title, color, enabled);
                        }
                    });
                });
        }
        if before != self.prefs {
            if let Some(path) = &self.settings_file {
                if let Err(e) = self.prefs.save(path) {
                    self.notice = Some((format!("{e:#}"), true));
                }
            }
        }
        action
    }
    fn title(&mut self, ui: &mut Ui, a: &mut WindowAction) {
        let p = self.color;
        let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 40.), Sense::hover());
        ui.painter().rect_filled(
            r,
            Rounding {
                nw: 10.,
                ne: 10.,
                sw: 0.,
                se: 0.,
            },
            p.top,
        );
        ui.painter()
            .hline(r.x_range(), r.bottom(), Stroke::new(1_f32, p.line));
        let control =
            |x: f32| Rect::from_min_size(pos2(r.right() - x, r.top() + 8.), vec2(23., 23.));
        a.close = ui
            .put(control(34.), Icon::Close.button("Close"))
            .on_hover_text("Close")
            .clicked();
        a.toggle_max = ui
            .put(control(60.), Icon::Maximize.button("Maximize"))
            .on_hover_text("Maximize or restore")
            .clicked();
        a.minimize = ui
            .put(control(86.), Icon::Minimize.button("Minimize"))
            .on_hover_text("Minimize")
            .clicked();
        let library = self.page == Page::Library;
        let (left, right) = if library {
            if ui
                .put(control(122.), Icon::Settings.button("Settings"))
                .on_hover_text("Settings")
                .clicked()
            {
                self.page = Page::Appearance;
            }
            let end = r.right() - 132.;
            let search = Rect::from_min_max(
                pos2(end - (r.width() - 365.).clamp(125., 215.), r.top() + 8.),
                pos2(end, r.top() + 31.),
            );
            ui.put(
                search,
                TextEdit::singleline(&mut self.search)
                    .hint_text("Search apps...")
                    .font(FontId::proportional(11.))
                    .margin(Margin {
                        left: 23.,
                        right: 8.,
                        top: 4.,
                        bottom: 4.,
                    }),
            );
            Icon::Search.at(
                ui,
                pos2(search.left() + 12., search.center().y),
                11.,
                p.muted,
            );
            glass(ui, pos2(r.left() + 17., r.top() + 11.), p.text);
            (r.left() + 36., search.left())
        } else {
            if ui
                .put(
                    Rect::from_min_size(pos2(r.left() + 8., r.top() + 8.), vec2(23., 23.)),
                    Icon::Back.button("Back to library"),
                )
                .on_hover_text("Back to library")
                .clicked()
            {
                self.page = Page::Library;
            }
            (r.left() + 36., r.right() - 91.)
        };
        ui.painter().text(
            pos2(left, r.center().y),
            Align2::LEFT_CENTER,
            if library {
                wineglass_launcher::BUILD_TITLE
            } else {
                "Wineglass Settings"
            },
            FontId::proportional(12.),
            p.text,
        );
        let bar = ui.interact(
            Rect::from_min_max(pos2(left, r.top()), pos2(right, r.bottom())),
            Id::new("title-drag"),
            Sense::click_and_drag(),
        );
        a.toggle_max |= bar.double_clicked();
        a.drag = bar.drag_started();
    }
    fn library(&mut self, ui: &mut Ui) {
        let p = self.color;
        let q = self.search.trim().to_ascii_lowercase();
        let items: Vec<_> = self
            .index
            .iter()
            .filter(|t| !self.prefs.hidden.contains(&t.app.path))
            .filter(|t| {
                q.is_empty()
                    || t.app.name.to_ascii_lowercase().contains(&q)
                    || t.app.id.to_ascii_lowercase().contains(&q)
            })
            .map(|t| (t.group.clone(), t.app.clone(), t.icon.clone()))
            .collect();
        let mut call = None;
        let mut info = None;
        let mut hide = None;
        let mut folder = None;
        ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                Frame::none()
                    .inner_margin(Margin::symmetric(13., 20.))
                    .show(ui, |ui| {
                        let mut groups = Vec::new();
                        for (g, _, _) in &items {
                            if !groups.contains(g) {
                                groups.push(g.clone());
                            }
                        }
                        for g in groups {
                            ui.label(RichText::new(g.to_uppercase()).color(p.muted).size(9.));
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing = vec2(0., 2.);
                                for (_, app, icon) in items.iter().filter(|(k, _, _)| k == &g) {
                                    let (r, res) =
                                        ui.allocate_exact_size(vec2(82., 63.), Sense::click());
                                    if res.hovered()
                                        || res.has_focus()
                                        || self.initially_selected.as_ref() == Some(&app.path)
                                    {
                                        ui.painter().rect_filled(r, 5., p.hover);
                                    }
                                    draw_icon(
                                        ui,
                                        Rect::from_center_size(
                                            pos2(r.center().x, r.top() + 23.),
                                            vec2(34., 34.),
                                        ),
                                        icon.as_ref(),
                                        &app.name,
                                        p,
                                    );
                                    ui.painter().text(
                                        pos2(r.center().x, r.top() + 50.),
                                        Align2::CENTER_CENTER,
                                        elide(&app.name, 15),
                                        FontId::proportional(10.5),
                                        p.text,
                                    );
                                    if res.double_clicked()
                                        || (res.has_focus()
                                            && ui.input(|i| i.key_pressed(Key::Enter)))
                                    {
                                        call = Some(app.path.clone());
                                    }
                                    if res.clicked() {
                                        res.request_focus();
                                        self.initially_selected = None;
                                    }
                                    res.context_menu(|ui| {
                                        ui.set_min_width(116.);
                                        if Icon::Open.menu(ui, "Open", p.text, true).clicked() {
                                            call = Some(app.path.clone());
                                            ui.close_menu();
                                        }
                                        if Icon::Folder
                                            .menu(ui, "Open file location", p.text, true)
                                            .clicked()
                                        {
                                            folder = app.path.parent().map(Path::to_owned);
                                            ui.close_menu();
                                        }
                                        if Icon::Info.menu(ui, "Info", p.text, true).clicked() {
                                            info = Some(app.path.clone());
                                            ui.close_menu();
                                        }
                                        ui.separator();
                                        Icon::Trash
                                            .menu(ui, "Clear data", p.muted, false)
                                            .on_disabled_hover_text("Not supported in this build");
                                        if Icon::Hide.menu(ui, "Hide app", p.red, true).clicked() {
                                            hide = Some(app.path.clone());
                                            ui.close_menu();
                                        }
                                    });
                                }
                            });
                            ui.add_space(9.);
                        }
                        if items.is_empty() {
                            ui.add_space(9.);
                            ui.label(if q.is_empty() {
                                "No apps in your library"
                            } else {
                                "No matching apps"
                            });
                        }
                        ui.horizontal(|ui| {
                            if ui
                                .add_enabled(
                                    cfg!(windows) && !self.picker_busy(),
                                    Button::new("+ Add IPA").small(),
                                )
                                .clicked()
                            {
                                self.browse(PickKind::Ipa, ui.ctx());
                            }
                            if ui
                                .add_enabled(
                                    !self.picker_busy(),
                                    Button::new("Paste IPA path").small(),
                                )
                                .clicked()
                            {
                                self.paste_path = Some(String::new());
                                self.paste_focus = true;
                            }
                            if self.picker_busy() {
                                ui.spinner();
                            }
                            if let Some(path) = self.initially_selected.as_deref() {
                                if let Some((_, app, _)) =
                                    items.iter().find(|(_, a, _)| a.path == path)
                                {
                                    if ui.small_button("Open").clicked() {
                                        call = Some(app.path.clone());
                                    }
                                }
                            }
                            if self.prefs.status {
                                ui.label(
                                    RichText::new(format!("{} apps", items.len()))
                                        .size(9.)
                                        .color(p.muted),
                                );
                            }
                        });
                        self.paste_entry(ui);
                        if let Some((text, bad)) = &self.notice {
                            ui.label(RichText::new(text).size(10.).color(if *bad {
                                p.red
                            } else {
                                p.muted
                            }));
                        }
                    });
            });
        if let Some(path) = call {
            self.launch(&path);
        }
        if let Some(path) = info {
            self.detail = Some(path);
        }
        if let Some(path) = hide {
            self.prefs.hidden.push(path);
        }
        if let Some(path) = folder {
            let cmd = if cfg!(windows) {
                "explorer.exe"
            } else {
                "xdg-open"
            };
            if let Err(e) = std::process::Command::new(cmd)
                .arg(display_path(&path))
                .spawn()
            {
                self.notice = Some((e.to_string(), true));
            }
        }
    }
    fn paste_entry(&mut self, ui: &mut Ui) {
        let Some(text) = self.paste_path.as_mut() else {
            return;
        };
        let focus = std::mem::take(&mut self.paste_focus);
        let mut submit = false;
        let mut cancel = false;
        let ready = !self.picker.busy();
        ui.horizontal(|ui| {
            let field = ui.add(
                TextEdit::singleline(text)
                    .id_source("ipa-path-entry")
                    .hint_text("C:\\folder\\My App.ipa")
                    .char_limit(4096)
                    .desired_width((ui.available_width() - 100.).max(80.)),
            );
            if focus {
                field.request_focus();
            }
            let enter = field.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
            submit =
                ready && (ui.add_enabled(ready, Button::new("Add").small()).clicked() || enter);
            cancel = ui.small_button("Cancel").clicked();
        });
        if cancel {
            self.paste_path = None;
            return;
        }
        if submit {
            let text = text.trim();
            let text = text
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .unwrap_or(text);
            let path = PathBuf::from(text);
            self.start_picker(PickKind::Ipa, ui.ctx(), move || {
                validate_local_path(PickKind::Ipa, &path).map(Some)
            });
        }
    }

    fn show_info(&mut self, ctx: &Context, path: &Path) {
        let Some(t) = self.index.iter().find(|x| x.app.path == path) else {
            self.detail = None;
            return;
        };
        let app = t.app.clone();
        let icon = t.icon.clone();
        let p = self.color;
        let mut close = ctx.input(|i| i.key_pressed(Key::Escape));
        let mut open = false;
        Area::new(Id::new("info-scrim"))
            .order(Order::Foreground)
            .fixed_pos(ctx.screen_rect().min)
            .show(ctx, |ui| {
                let (r, res) = ui.allocate_exact_size(ctx.screen_rect().size(), Sense::click());
                ui.painter()
                    .rect_filled(r, 8., Color32::from_black_alpha(112));
                close |= res.clicked();
            });
        let last = match self
            .prefs
            .last_opened
            .get(path)
            .map(|t| now().saturating_sub(*t))
        {
            None => "Never".into(),
            Some(t) if t < 60 => "Just now".into(),
            Some(t) if t < 3600 => format!("{} min ago", t / 60),
            Some(t) if t < 86400 => format!("{} h ago", t / 3600),
            Some(t) => format!("{} d ago", t / 86400),
        };
        Area::new(Id::new("info"))
            .order(Order::Foreground)
            .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                Frame::none()
                    .fill(Color32::from_rgba_unmultiplied(
                        p.popup.r(),
                        p.popup.g(),
                        p.popup.b(),
                        246,
                    ))
                    .stroke(Stroke::new(1_f32, p.edge))
                    .rounding(8.)
                    .inner_margin(Margin::same(14.))
                    .show(ui, |ui| {
                        ui.set_width(293.);
                        ui.horizontal_top(|ui| {
                            let (r, _) = ui.allocate_exact_size(vec2(49., 49.), Sense::hover());
                            draw_icon(ui, r, icon.as_ref(), &app.name, p);
                            ui.vertical(|ui| {
                                ui.label(RichText::new(elide(&app.name, 26)).size(12.).strong());
                                ui.label(RichText::new(elide(&app.id, 34)).size(9.).color(p.muted));
                                ui.label(
                                    RichText::new(format!("v{}", app.version))
                                        .size(9.)
                                        .color(p.muted),
                                );
                            });
                            ui.with_layout(Layout::right_to_left(Align::Min), |ui| {
                                if ui.add(Icon::Close.button("Close information")).clicked() {
                                    close = true;
                                }
                            });
                        });
                        ui.add_space(4.);
                        let values = [
                            (
                                "Source folder",
                                display_path(path.parent().unwrap_or(Path::new(""))),
                            ),
                            (
                                "File",
                                path.file_name()
                                    .unwrap_or_default()
                                    .to_string_lossy()
                                    .into_owned(),
                            ),
                            (
                                "Size",
                                if app.bytes > 999_999_999 {
                                    format!("{:.1} GB", app.bytes as f64 / 1e9)
                                } else {
                                    format!("{:.1} MB", app.bytes as f64 / 1e6)
                                },
                            ),
                            ("Data", "Not indexed".into()),
                            ("Last opened", last),
                        ];
                        for (label, value) in values {
                            row_h(ui, p, label, 28., |ui| {
                                ui.label(RichText::new(elide(&value, 40)).size(9.5))
                                    .on_hover_text(&value);
                            });
                        }
                        ui.separator();
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui
                                .add(
                                    Button::new(
                                        RichText::new("Open")
                                            .size(10.)
                                            .color(Color32::from_rgb(9, 43, 53)),
                                    )
                                    .fill(p.accent),
                                )
                                .clicked()
                            {
                                open = true;
                            }
                        });
                    });
            });
        if close {
            self.detail = None;
        }
        if open {
            self.launch(path);
        }
    }
}
fn collect_index(prefs: &Preferences, cache: &BTreeMap<PathBuf, Arc<AppInfo>>) -> IndexReply {
    let mut paths = Vec::new();
    let mut warning = None;
    for f in prefs.folders.iter().take(32) {
        match scan_folder(&f.path) {
            Ok(ps) => paths.extend(ps.into_iter().take(500).map(|p| (f.name.clone(), p))),
            Err(e) => warning = Some(format!("{}: {e}", f.name)),
        }
    }
    paths.extend(
        prefs
            .files
            .iter()
            .take(500)
            .map(|p| ("Games".into(), p.clone())),
    );
    let mut done = BTreeSet::new();
    let mut apps = Vec::new();
    for (g, path) in paths.into_iter().take(500) {
        let Ok(path) = path.canonicalize() else {
            continue;
        };
        if !done.insert(path.clone()) {
            continue;
        }
        let hit = cache.get(&path).filter(|a| {
            std::fs::metadata(&path)
                .is_ok_and(|m| m.modified().ok() == a.modified && m.len() == a.bytes)
        });
        match hit
            .map(|a| Ok(a.clone()))
            .unwrap_or_else(|| read_ipa(&path).map(Arc::new))
        {
            Ok(a) => apps.push((g, a)),
            Err(e) => {
                warning = Some(format!(
                    "{}: {e}",
                    path.file_name().unwrap_or_default().to_string_lossy()
                ))
            }
        }
    }
    (apps, warning)
}
pub fn row(ui: &mut Ui, p: Colors, label: &str, help: &str, content: impl FnOnce(&mut Ui)) {
    row_h(ui, p, label, 32., content).on_hover_text(help);
}
pub fn row_h(
    ui: &mut Ui,
    p: Colors,
    label: &str,
    height: f32,
    content: impl FnOnce(&mut Ui),
) -> Response {
    let at = ui.cursor().min;
    ui.painter().hline(
        at.x..=ui.max_rect().right(),
        at.y,
        Stroke::new(1_f32, p.line),
    );
    ui.allocate_ui_with_layout(
        vec2(ui.available_width(), height),
        Layout::left_to_right(Align::Center),
        |ui| {
            let name = ui.label(RichText::new(label).size(10.5));
            ui.with_layout(Layout::right_to_left(Align::Center), content);
            name
        },
    )
    .inner
}
pub fn toggle(ui: &mut Ui, b: &mut bool, p: Colors) -> Response {
    let (r, mut res) = ui.allocate_exact_size(vec2(28., 15.), Sense::click());
    if res.clicked() {
        *b = !*b;
        res.mark_changed();
    }
    ui.painter()
        .rect_filled(r, 8., if *b { p.accent } else { p.hover });
    ui.painter().circle_filled(
        pos2(
            if *b { r.right() - 7.5 } else { r.left() + 7.5 },
            r.center().y,
        ),
        5.5,
        if *b { p.base } else { p.muted },
    );
    res
}
fn glass(ui: &Ui, at: Pos2, c: Color32) {
    let q = |x, y| at + vec2(x, y);
    ui.painter().add(Shape::line(
        vec![
            q(1., 0.),
            q(9., 0.),
            q(9., 5.),
            q(7., 8.),
            q(3., 8.),
            q(1., 5.),
            q(1., 0.),
        ],
        Stroke::new(1_f32, c),
    ));
    for (a, b) in [
        (q(5., 8.), q(5., 14.)),
        (q(2., 14.), q(8., 14.)),
        (q(1., 5.), q(9., 5.)),
    ] {
        ui.painter().line_segment([a, b], Stroke::new(1_f32, c));
    }
}
fn draw_icon(ui: &Ui, r: Rect, icon: Option<&TextureHandle>, name: &str, p: Colors) {
    if let Some(t) = icon {
        Image::new((t.id(), r.size())).rounding(6.).paint_at(ui, r);
    } else {
        ui.painter().rect_filled(r, 6., p.field);
        ui.painter().rect_stroke(r, 6., Stroke::new(1_f32, p.edge));
        ui.painter().text(
            r.center(),
            Align2::CENTER_CENTER,
            name.chars().next().unwrap_or('?'),
            FontId::proportional(r.height() * 0.43),
            p.accent,
        );
    }
}
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
pub fn elide(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.into()
    } else {
        s.chars().take(n - 1).chain(std::iter::once('…')).collect()
    }
}
pub fn display_path(path: &Path) -> String {
    let v = path.display().to_string();
    let prefix = concat!("\\", "\\", "?", "\\");
    v.strip_prefix(prefix).unwrap_or(&v).into()
}
#[cfg(windows)]
fn pick(kind: PickKind) -> Option<PathBuf> {
    let d = rfd::FileDialog::new();
    match kind {
        PickKind::Ipa => d
            .set_title("Add a local IPA")
            .add_filter("iOS Apps", &["ipa"])
            .pick_file(),
        PickKind::Folder => d.set_title("Add an IPA source folder").pick_folder(),
    }
}

#[cfg(not(windows))]
fn pick(_: PickKind) -> Option<PathBuf> {
    None
}
#[cfg(test)]
mod tests {
    use super::*;
    fn frame(app: &mut Launcher, ctx: &Context, events: Vec<Event>) {
        let _ = ctx.run(
            RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(580., 315.))),
                events,
                ..Default::default()
            },
            |ctx| {
                app.paint(ctx);
            },
        );
    }
    fn click(app: &mut Launcher, ctx: &Context, at: Pos2) {
        frame(
            app,
            ctx,
            vec![
                Event::PointerMoved(at),
                Event::PointerButton {
                    pos: at,
                    button: PointerButton::Primary,
                    pressed: true,
                    modifiers: Modifiers::NONE,
                },
            ],
        );
        frame(
            app,
            ctx,
            vec![Event::PointerButton {
                pos: at,
                button: PointerButton::Primary,
                pressed: false,
                modifiers: Modifiers::NONE,
            }],
        );
    }
    #[test]
    fn hovering_display_label_explains_maximizing_without_toggling() {
        let mut app = Launcher::new(None, PathBuf::new(), None);
        app.page = Page::Display;
        let before = app.prefs.maximized;
        let ctx = Context::default();
        let mut events = vec![];
        let mut found = false;
        for i in 0..12 {
            let out = ctx.run(
                RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(580., 315.))),
                    time: Some(i as f64 * 0.25),
                    events: std::mem::take(&mut events),
                    ..Default::default()
                },
                |ctx| {
                    app.paint(ctx);
                },
            );
            for shape in out.shapes {
                if let Shape::Text(t) = shape.shape {
                    if t.galley.text() == "Open maximized" && i == 1 {
                        events.push(Event::PointerMoved(t.pos + t.galley.size() * 0.5));
                    }
                    if t.galley.text().contains("expanded to fill the desktop") {
                        assert!(i > 1);
                        found = true;
                    }
                }
            }
        }
        assert!(found);
        assert_eq!(app.prefs.maximized, before);
    }
    #[test]
    fn settings_sidebar_navigation_opens_folders_and_returns_to_library() {
        let mut app = Launcher::new(None, PathBuf::new(), None);
        let ctx = Context::default();
        app.next_scan = Instant::now() + Duration::from_secs(60);
        frame(&mut app, &ctx, vec![]);
        click(&mut app, &ctx, pos2(469., 19.));
        assert!(app.page == Page::Appearance);
        frame(&mut app, &ctx, vec![]);
        click(&mut app, &ctx, pos2(68., 178.));
        assert!(app.page == Page::Folders);
        click(&mut app, &ctx, pos2(19., 19.));
        assert!(app.page == Page::Library);
    }
}
