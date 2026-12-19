use egui::{
    pos2, vec2, Color32, Painter, Pos2, Rect, Response, Sense, Shape, Stroke, Ui, Widget,
    WidgetInfo, WidgetType,
};

/// Application-owned symbols. They render as strokes, not Unicode glyphs, so
/// a Linux installation without Windows fonts doesn't show missing-glyph boxes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Icon {
    Appearance,
    Display,
    Input,
    Performance,
    Folder,
    Networking,
    Developer,
    Info,
    Search,
    Settings,
    Back,
    Minimize,
    Maximize,
    Close,
    Open,
    Trash,
    Hide,
}

impl Icon {
    pub(crate) fn paint(self, painter: &Painter, rect: Rect, color: Color32) {
        let scale = rect.width().min(rect.height()) / 16.0;
        let origin = rect.center() - vec2(8.0, 8.0) * scale;
        let p = |v: [f32; 2]| origin + vec2(v[0], v[1]) * scale;
        let s = Stroke::new(1.25_f32 * scale, color);
        let line = |pts: &[[f32; 2]]| {
            painter.add(Shape::line(pts.iter().copied().map(p).collect(), s));
        };
        let circle = |at, r: f32| {
            painter.circle_stroke(p(at), r * scale, s);
        };
        let outline = |a, b, r: f32| {
            painter.rect_stroke(Rect::from_min_max(p(a), p(b)), r * scale, s);
        };
        let point = |at| {
            painter.circle_filled(p(at), 0.9 * scale, color);
        };
        match self {
            Self::Appearance => {
                circle([7.4, 7.4], 5.4);
                circle([7.4, 7.4], 2.7);
                line(&[[12.0, 11.0], [14., 13.]]);
            }
            Self::Display => {
                outline([1.7, 2.4], [14.3, 11.0], 1.);
                line(&[[8., 11.0], [8., 13.8]]);
                line(&[[5., 13.8], [11., 13.8]]);
            }
            Self::Input => {
                outline([1.5, 4.0], [14.5, 12.0], 1.);
                for y in [6.4, 8.5] {
                    for x in [4.1, 6.7, 9.3, 11.9] {
                        point([x, y]);
                    }
                }
                line(&[[5.1, 10.2], [10.9, 10.2]]);
            }
            Self::Performance => line(&[
                [9., 1.5],
                [3.6, 8.9],
                [7.2, 8.9],
                [6.9, 14.4],
                [12.4, 6.7],
                [8.6, 6.7],
                [9., 1.5],
            ]),
            Self::Folder => line(&[
                [1.7, 4.2],
                [6.0, 4.2],
                [7.5, 5.7],
                [14.3, 5.7],
                [14.3, 12.8],
                [1.7, 12.8],
                [1.7, 4.2],
            ]),
            Self::Networking => {
                line(&[
                    [1.3, 5.5],
                    [3.6, 3.8],
                    [6.3, 3.0],
                    [9.7, 3.0],
                    [12.4, 3.8],
                    [14.7, 5.5],
                ]);
                line(&[[3.6, 8.0], [5.3, 6.9], [8., 6.4], [10.7, 6.9], [12.4, 8.0]]);
                line(&[[5.7, 10.3], [8., 9.2], [10.3, 10.3]]);
                point([8., 12.8]);
            }
            Self::Developer => {
                line(&[[5.6, 4.7], [2.2, 8.0], [5.6, 11.3]]);
                line(&[[10.4, 4.7], [13.8, 8.0], [10.4, 11.3]]);
                line(&[[9.1, 3.8], [6.9, 12.2]]);
            }
            Self::Info => {
                circle([8., 8.], 6.1);
                line(&[[8., 7.4], [8., 11.2]]);
                point([8., 5.2]);
            }
            Self::Search => {
                circle([6.7, 6.7], 4.4);
                line(&[[10., 10.], [14., 14.]]);
            }
            Self::Settings => {
                line(&[
                    [6.5, 2.1],
                    [9.5, 2.1],
                    [10., 3.7],
                    [11.5, 4.4],
                    [13.1, 4.1],
                    [14.5, 6.4],
                    [13.5, 7.6],
                    [13.5, 8.4],
                    [14.5, 9.6],
                    [13.1, 11.9],
                    [11.5, 11.6],
                    [10., 12.3],
                    [9.5, 13.9],
                    [6.5, 13.9],
                    [6., 12.3],
                    [4.5, 11.6],
                    [2.9, 11.9],
                    [1.5, 9.6],
                    [2.5, 8.4],
                    [2.5, 7.6],
                    [1.5, 6.4],
                    [2.9, 4.1],
                    [4.5, 4.4],
                    [6., 3.7],
                    [6.5, 2.1],
                ]);
                circle([8., 8.], 2.25);
            }
            Self::Back => {
                line(&[[11.8, 8.], [4.0, 8.]]);
                line(&[[7.1, 4.8], [3.9, 8.], [7.1, 11.2]]);
            }
            Self::Minimize => line(&[[3., 8.], [13., 8.]]),
            Self::Maximize => outline([3.2, 3.2], [12.8, 12.8], 0.),
            Self::Close => {
                line(&[[4.1, 4.1], [11.9, 11.9]]);
                line(&[[4.1, 11.9], [11.9, 4.1]]);
            }
            Self::Open => {
                line(&[
                    [6.3, 4.9],
                    [3.2, 4.9],
                    [3.2, 12.7],
                    [11.1, 12.7],
                    [11.1, 9.4],
                ]);
                line(&[[8.1, 3.3], [12.7, 3.3], [12.7, 7.9]]);
                line(&[[7.3, 8.7], [12.7, 3.3]]);
            }
            Self::Trash => {
                line(&[[2.6, 4.8], [13.4, 4.8]]);
                line(&[[6., 4.8], [6., 2.8], [10., 2.8], [10., 4.8]]);
                line(&[[4., 4.8], [4.8, 13.2], [11.2, 13.2], [12., 4.8]]);
            }
            Self::Hide => {
                line(&[
                    [1.7, 8.],
                    [4.0, 5.1],
                    [6.6, 4.3],
                    [9.4, 4.3],
                    [12., 5.1],
                    [14.3, 8.],
                    [12., 10.9],
                    [9.4, 11.7],
                    [6.6, 11.7],
                    [4., 10.9],
                    [1.7, 8.],
                ]);
                circle([8., 8.], 2.0);
                line(&[[2.8, 2.8], [13.2, 13.2]]);
            }
        }
    }

    pub(crate) fn at(self, ui: &Ui, center: Pos2, side: f32, color: Color32) {
        self.paint(
            ui.painter(),
            Rect::from_center_size(center, vec2(side, side)),
            color,
        );
    }

    pub(crate) fn button(self, label: &'static str) -> impl Widget {
        move |ui: &mut Ui| {
            let (r, response) = ui.allocate_exact_size(vec2(23., 23.), Sense::click());
            response
                .widget_info(|| WidgetInfo::labeled(WidgetType::Button, ui.is_enabled(), label));
            let ink = if response.hovered() {
                ui.visuals().widgets.hovered.fg_stroke.color
            } else {
                ui.visuals().text_color()
            };
            if response.hovered() || response.has_focus() {
                ui.painter()
                    .rect_filled(r, 4., ui.visuals().widgets.hovered.weak_bg_fill);
            }
            self.at(ui, r.center(), 13., ink);
            response
        }
    }

    pub(crate) fn menu(self, ui: &mut Ui, label: &str, color: Color32, enabled: bool) -> Response {
        // Keep the text as a native egui button for keyboard and screen-reader access.
        let response = ui.add_enabled(
            enabled,
            egui::Button::new(egui::RichText::new(format!("     {label}")).color(color)),
        );
        self.at(
            ui,
            pos2(response.rect.left() + 9., response.rect.center().y),
            12.,
            color,
        );
        response
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn launcher_icons_emit_geometry_and_never_request_font_glyphs() {
        let icons = [
            Icon::Appearance,
            Icon::Display,
            Icon::Input,
            Icon::Performance,
            Icon::Folder,
            Icon::Networking,
            Icon::Developer,
            Icon::Info,
            Icon::Search,
            Icon::Settings,
            Icon::Back,
            Icon::Minimize,
            Icon::Maximize,
            Icon::Close,
            Icon::Open,
            Icon::Trash,
            Icon::Hide,
        ];
        for icon in icons {
            let ctx = egui::Context::default();
            let out = ctx.run(egui::RawInput::default(), |ctx| {
                let p = ctx.layer_painter(egui::LayerId::background());
                icon.paint(
                    &p,
                    Rect::from_min_size(pos2(0., 0.), vec2(16., 16.)),
                    Color32::WHITE,
                );
            });
            assert!(!out.shapes.is_empty(), "{icon:?}");
            assert!(
                out.shapes
                    .iter()
                    .all(|s| !matches!(s.shape, Shape::Text(_))),
                "{icon:?}"
            );
            assert!(
                !ctx.tessellate(out.shapes, out.pixels_per_point).is_empty(),
                "{icon:?}"
            );
        }
    }
}
