use crate::icons::Icon;
use crate::ui::{display_path, elide, row, toggle, Launcher, Page, ACCENTS, PAGES};
use egui::*;
use wineglass_launcher::{NetworkMode, PickKind, Theme};

pub fn settings(app: &mut Launcher, ui: &mut Ui) {
    let p = app.color;
    ui.horizontal_top(|ui| {
        ui.spacing_mut().item_spacing.x = 0.;
        let h = ui.available_height();
        Frame::none()
            .fill(p.pane)
            .inner_margin(Margin::symmetric(9., 18.))
            .show(ui, |ui| {
                ui.with_layout(Layout::top_down(Align::Min), |ui| {
                    ui.set_width(131.);
                    ui.set_height(h - 36.);
                    for (page, icon, title) in PAGES {
                        let (r, res) = ui.allocate_exact_size(vec2(131., 24.), Sense::click());
                        if app.page == page || res.hovered() {
                            ui.painter().rect_filled(r, 4., p.hover);
                        }
                        icon.at(ui, pos2(r.left() + 11., r.center().y), 13., p.muted);
                        ui.painter().text(
                            pos2(r.left() + 24., r.center().y),
                            Align2::LEFT_CENTER,
                            title,
                            FontId::proportional(11.),
                            p.text,
                        );
                        if res.clicked() {
                            app.page = page;
                        }
                    }
                });
            });
        let (line, _) = ui.allocate_exact_size(vec2(1., h), Sense::hover());
        ui.painter().rect_filled(line, 0., p.line);
        ui.with_layout(Layout::top_down(Align::Min), |ui| {
            ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    Frame::none()
                        .inner_margin(Margin {
                            left: 15.,
                            right: 15.,
                            top: 17.,
                            bottom: 6.,
                        })
                        .show(ui, |ui| {
                            let title = PAGES
                                .iter()
                                .find(|(page, _, _)| *page == app.page)
                                .map(|(_, _, name)| *name)
                                .unwrap_or("");
                            ui.label(RichText::new(title).size(12.).strong());
                            ui.add_space(12.);
                            match app.page {
                                Page::Appearance => appearance(app, ui),
                                Page::Display => display(app, ui),
                                Page::Performance => performance(app, ui),
                                Page::Folders => folders(app, ui),
                                Page::Networking => network(app, ui),
                                Page::Input => {
                                    ui.label(
                                        "The runtime sends mouse presses and drags as touch input.",
                                    );
                                    ui.label("F2 toggles the runtime debug overlay.");
                                }
                                Page::Developer => {
                                    developer(app, ui);
                                }
                                Page::About => {
                                    ui.label(RichText::new("Wineglass Launcher").strong());
                                    ui.label(wineglass_launcher::BUILD_TITLE);
                                    ui.label(
                                        RichText::new(format!(
                                            "Runtime: {}",
                                            display_path(&app.runtime)
                                        ))
                                        .color(p.muted)
                                        .size(10.),
                                    );
                                }
                                Page::Library => {}
                            }
                        });
                });
        });
    });
}

fn appearance(app: &mut Launcher, ui: &mut Ui) {
    let p = app.color;
    row(
        ui,
        p,
        "Theme",
        "Choose a light or dark launcher, or follow your system theme.",
        |ui| {
            ui.visuals_mut().selection.bg_fill = p.hover;
            ui.spacing_mut().item_spacing.x = 2.;
            for (name, t) in [
                ("Dark", Theme::Dark),
                ("Light", Theme::Light),
                ("System", Theme::System),
            ] {
                ui.selectable_value(&mut app.prefs.theme, t, RichText::new(name).size(10.));
            }
        },
    );
    row(
        ui,
        p,
        "Accent color",
        "Choose the highlight color for selected items and switches in the launcher.",
        |ui| {
            for i in (0..ACCENTS.len()).rev() {
                let (r, res) = ui.allocate_exact_size(vec2(18., 18.), Sense::click());
                ui.painter().circle_filled(r.center(), 7., ACCENTS[i]);
                if app.prefs.accent as usize == i {
                    ui.painter()
                        .circle_stroke(r.center(), 9., Stroke::new(1_f32, ACCENTS[i]));
                }
                if res.clicked() {
                    app.prefs.accent = i as u8;
                }
            }
        },
    );
    row(
        ui,
        p,
        "Status bar",
        "Show the iOS status bar when the app allows it. Takes effect on the next launch.",
        |ui| {
            toggle(ui, &mut app.prefs.status, p)
                .on_hover_text("Next launch; apps can still hide their own status bar");
        },
    );
    row(
        ui,
        p,
        "Clock 24-hour",
        "Use 24-hour time in the iOS status bar, such as 18:30 for 6:30 PM.",
        |ui| {
            toggle(ui, &mut app.prefs.clock24, p).on_hover_text("Next launch");
        },
    );
    row(
        ui,
        p,
        "Window scale",
        "Set the initial app window size as a percentage of the guest screen size.",
        |ui| {
            ui.label(RichText::new(format!("{}%", app.prefs.window_scale)).size(9.5));
            ui.spacing_mut().slider_width = 140.;
            ui.add(Slider::new(&mut app.prefs.window_scale, 50..=200).show_value(false))
                .on_hover_text("Next launch; changes the native app window");
        },
    );
    row(ui, p, "Vsync", "Sync frame presentation with your monitor to reduce tearing. Some drivers keep it enabled.", |ui| {
        toggle(ui, &mut app.prefs.vsync, p)
            .on_hover_text("Next launch; disabling depends on the display driver");
    });
}

fn folders(app: &mut Launcher, ui: &mut Ui) {
    let p = app.color;
    let mut remove = None;
    for (i, f) in app.prefs.folders.iter().enumerate() {
        ui.separator();
        ui.horizontal(|ui| {
            let (r, _) = ui.allocate_exact_size(vec2(17., 17.), Sense::hover());
            Icon::Folder.at(ui, r.center(), 16., p.muted);
            ui.vertical(|ui| {
                ui.label(RichText::new(&f.name).size(11.));
                ui.label(
                    RichText::new(elide(&display_path(&f.path), 46))
                        .color(p.muted)
                        .size(9.),
                );
            });
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui
                    .add(Icon::Close.button("Stop indexing this folder"))
                    .on_hover_text("Stop indexing this folder")
                    .clicked()
                {
                    remove = Some(i);
                }
            });
        });
        ui.add_space(4.);
    }
    if let Some(i) = remove {
        app.prefs.folders.remove(i);
        app.invalidate(ui.ctx());
    }
    if app.prefs.folders.is_empty() {
        ui.label(
            RichText::new("Your selected source folders will appear here.")
                .color(p.muted)
                .size(10.),
        );
    }
    ui.separator();
    ui.add_space(4.);
    if ui
        .add_enabled(
            cfg!(windows) && !app.picker_busy(),
            Button::new("+ Add folder").small(),
        )
        .clicked()
    {
        app.browse(PickKind::Folder, ui.ctx());
    }
    ui.add_space(12.);
    row(
        ui,
        p,
        "Watch folders for new apps",
        "Automatically check your library folders for new IPA files while the launcher is open.",
        |ui| {
            if toggle(ui, &mut app.prefs.watch_folders, p).changed() {
                app.invalidate(ui.ctx());
            }
        },
    );
    if let Some(error) = app.picker_notice() {
        ui.label(RichText::new(error).size(10.).color(p.red));
    }
    if !app.prefs.hidden.is_empty() && ui.small_button("Restore hidden apps").clicked() {
        app.prefs.hidden.clear();
    }
}

fn display(app: &mut Launcher, ui: &mut Ui) {
    let p = app.color;
    row(
        ui,
        p,
        "Guest screen",
        "Choose the screen size and aspect ratio the app sees. This can change its layout.",
        |ui| {
            ComboBox::from_id_source("guest-screen")
                .selected_text(&app.prefs.screen)
                .show_ui(ui, |ui| {
                    for (label, value) in [
                        ("Default · 844×390", "844x390"),
                        ("16:9 · 720×405", "720x405"),
                        ("16:9 · 960×540", "960x540"),
                    ] {
                        ui.selectable_value(&mut app.prefs.screen, value.into(), label);
                    }
                });
        },
    );
    row(ui, p, "2× guest render density", "Request twice as many pixels in each direction for sharper graphics. This can lower frame rates.", |ui| {
        toggle(ui, &mut app.prefs.high_density, p);
    });
    row(ui, p, "Open maximized", "Start the next app with its window expanded to fill the desktop. The guest screen size stays the same.", |ui| {
        toggle(ui, &mut app.prefs.maximized, p);
    });
    ui.label(
        RichText::new(
            "Applies to the next app you open. The app still chooses portrait or landscape.",
        )
        .color(p.muted)
        .size(10.),
    );
}

fn performance(app: &mut Launcher, ui: &mut Ui) {
    let p = app.color;
    row(
        ui,
        p,
        "Audio",
        "Play sound from the next app you open.",
        |ui| {
            toggle(ui, &mut app.prefs.audio, p);
        },
    );
    if cfg!(windows) {
        row(ui, p, "Windows audio backend", "Choose how Windows plays app audio. Try the other option if sound crackles or cuts out.", |ui| {
            ui.add_enabled_ui(app.prefs.audio, |ui| {
                ui.selectable_value(&mut app.prefs.wasapi, true, "WASAPI");
                ui.selectable_value(&mut app.prefs.wasapi, false, "WinMM");
            });
        });
    }
    ui.label(
        RichText::new("Applies to the next app you open.")
            .color(p.muted)
            .size(10.),
    );
}

const NETWORK_MODES: [(NetworkMode, &str); 3] = [
    (NetworkMode::Offline, "Offline"),
    (NetworkMode::ApprovedHosts, "Approved hosts"),
    (NetworkMode::AllPublicHosts, "All hosts"),
];

fn network(app: &mut Launcher, ui: &mut Ui) {
    let p = app.color;
    row(ui, p, "Network access", "Block network requests, allow approved public hosts, or allow all public hosts. Local devices stay blocked.", |ui| {
        // The row controls are right-to-left, so render these in reverse.
        for (mode, label) in NETWORK_MODES.into_iter().rev() {
            ui.selectable_value(&mut app.prefs.network_mode, mode, label);
        }
    });
    let text = match app.prefs.network_mode {
        NetworkMode::Offline => "No network access.",
        NetworkMode::ApprovedHosts => "Only public hosts you approve below.",
        NetworkMode::AllPublicHosts => "Public internet only. Apps can contact public endpoints they request, not local devices.",
    };
    ui.label(RichText::new(text).color(p.muted).size(10.));
    if app.prefs.network_mode == NetworkMode::ApprovedHosts {
        let r = ui.add(
            TextEdit::multiline(&mut app.network_text)
                .hint_text("example.com or example.com:443")
                .desired_rows(3)
                .desired_width(f32::INFINITY)
                .char_limit(4096),
        );
        if r.changed() {
            app.prefs.public_hosts = app
                .network_text
                .lines()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect();
        }
        ui.label(
            RichText::new("One host per line. Host-only rules use port 443.")
                .color(p.muted)
                .size(10.),
        );
    }
    ui.label(
        RichText::new("Applies to the next app you open.")
            .color(p.muted)
            .size(10.),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn networking_exposes_only_the_three_requested_choices() {
        assert_eq!(
            NETWORK_MODES.map(|(_, label)| label),
            ["Offline", "Approved hosts", "All hosts"]
        );
    }
}
fn developer(app: &mut Launcher, ui: &mut Ui) {
    if cfg!(any(windows, target_os = "linux")) {
        row(ui, app.color, "Game log console", "Open a separate read-only window showing live runtime messages when you launch an app.", |ui| {
            toggle(ui, &mut app.prefs.game_log_console, app.color)
                .on_hover_text("Open a separate read-only log window on the next launch");
        });
    }
    let p = app.color;
    row(
        ui,
        p,
        "Debug logging",
        "Record extra timing and status details for troubleshooting. This can slow down the app.",
        |ui| {
            toggle(ui, &mut app.prefs.debug_logging, p).on_hover_text(
                "Adds timing and status details on the next launch. May affect performance.",
            );
        },
    );
    ui.label(
        RichText::new("Applies next launch. Debug logging may affect performance.")
            .color(p.muted)
            .size(10.),
    );
    row(ui, p, "Startup budget", "Limit how many instructions the app can run during startup. Raise it if an app hits the limit while loading.", |ui| {
        if app.prefs.startup_steps.is_some() {
            if ui.small_button("Use default").clicked() {
                app.prefs.startup_steps = None;
            }
            if let Some(steps) = app.prefs.startup_steps.as_mut() {
                ui.add(
                    DragValue::new(steps)
                        .range(1..=500_000_000)
                        .speed(1_000_000.),
                );
            }
        } else if ui
            .small_button("Wineglass default")
            .on_hover_text("Click to set a custom startup step limit")
            .clicked()
        {
            app.prefs.startup_steps = Some(500_000_000);
        }
    });
    ui.label(
        RichText::new(
            "Maximum emulated steps during app startup. Applies to the next app you open.",
        )
        .color(p.muted)
        .size(10.),
    );
}
