//! The launcher's visual language: monochrome and quiet.
//!
//! Near-black background, white and neutral gray type, hairline gray edges.
//! There is no gradient, no glow and no colour in the chrome: the only colour on
//! screen comes from the app icons, so any icon set sits on it without clashing.
//! A single accent colour is allowed, and only for the one primary action,
//! importing an IPA.
//!
//! Everything here is measured in logical points on the 4/8/12/16/24/32 scale.
//! The host divides touch coordinates by `pixels_per_point` before handing them
//! to egui, so a 44 point control is a 44 dp target on every density.

use egui::{
    pos2, vec2, Align2, Color32, FontId, Margin, Painter, Rect, Response, Rounding, Sense, Shape,
    Stroke, Ui, Vec2, WidgetInfo, WidgetType,
};

/// Side margin for page content.
pub(crate) const SIDE: f32 = 16.0;
/// Smallest touch target the launcher ever allocates.
pub(crate) const TAP: f32 = 44.0;
/// Rounding for panels and sheets.
pub(crate) const CARD: f32 = 16.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Accent {
    pub name: &'static str,
    pub rgb: (u8, u8, u8),
}

pub(crate) const ACCENTS: [Accent; 4] = [
    Accent {
        name: "Glacier",
        rgb: (108, 176, 255),
    },
    Accent {
        name: "Mint",
        rgb: (104, 214, 178),
    },
    Accent {
        name: "Lilac",
        rgb: (170, 152, 255),
    },
    Accent {
        name: "Amber",
        rgb: (255, 194, 120),
    },
];

#[derive(Clone, Copy)]
pub(crate) struct Palette {
    pub base: Color32,
    pub text: Color32,
    pub muted: Color32,
    pub faint: Color32,
    pub glass: Color32,
    pub glass_strong: Color32,
    pub sheet: Color32,
    pub edge: Color32,
    pub hairline: Color32,
    pub accent: Color32,
    pub ink: Color32,
}

impl Palette {
    pub(crate) fn new(accent: usize, opaque: bool) -> Self {
        let rgb = Color32::from_rgb;
        let a = ACCENTS[accent.min(ACCENTS.len() - 1)].rgb;
        let accent = rgb(a.0, a.1, a.2);
        // Everything here is an opaque neutral. Translucent white over a sRGB
        // target composites in linear space and lands far lighter than the
        // alpha suggests, which is what made the first pass look grey.
        let (glass, glass_strong) = if opaque {
            (rgb(28, 28, 28), rgb(38, 38, 38))
        } else {
            (rgb(21, 21, 21), rgb(32, 32, 32))
        };
        let sheet = Color32::from_rgba_unmultiplied(17, 17, 17, 250);
        Self {
            base: rgb(10, 10, 10),
            text: rgb(245, 245, 245),
            muted: rgb(163, 163, 163),
            faint: rgb(120, 120, 120),
            glass,
            glass_strong,
            sheet,
            edge: rgb(46, 46, 46),
            hairline: rgb(33, 33, 33),
            accent,
            ink: rgb(10, 10, 10),
        }
    }
}

/// A flat near-black background. No gradient, no glow, no tint: the icons are
/// the only colour on the screen.
pub(crate) fn backdrop(painter: &Painter, rect: Rect, p: Palette) {
    painter.rect_filled(rect, 0.0, p.base);
}

fn mix(a: Color32, b: Color32, percent: u8) -> Color32 {
    let t = percent as u32;
    let f = |x: u8, y: u8| ((x as u32 * (100 - t) + y as u32 * t) / 100) as u8;
    Color32::from_rgb(f(a.r(), b.r()), f(a.g(), b.g()), f(a.b(), b.b()))
}

/// A full-width primary or secondary button.
pub(crate) fn wide_button(ui: &mut Ui, text: &str, p: &Palette, primary: bool) -> Response {
    let (rect, response) =
        ui.allocate_exact_size(vec2(ui.available_width(), TAP + 4.0), Sense::click());
    paint_button(ui, rect, 16.0, p, primary, &response);
    let color = if primary { p.ink } else { p.text };
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        text,
        FontId::proportional(16.0),
        color,
    );
    response
}

/// A compact labelled button. Height is always a full touch target.
pub(crate) fn pill(ui: &mut Ui, text: &str, p: &Palette, primary: bool) -> Response {
    let font = FontId::proportional(15.0);
    let width = ui.fonts(|f| {
        f.layout_no_wrap(text.to_owned(), font.clone(), p.text)
            .size()
            .x
    }) + 34.0;
    let (rect, response) = ui.allocate_exact_size(vec2(width.max(TAP), TAP), Sense::click());
    // The visible chrome is shorter than the touch target so the pill sits on
    // the same optical line as the square icon buttons beside it.
    let chrome = Rect::from_center_size(rect.center(), vec2(rect.width(), 32.0));
    paint_button(ui, chrome, 14.0, p, primary, &response);
    let color = if primary { p.ink } else { p.text };
    ui.painter()
        .text(chrome.center(), Align2::CENTER_CENTER, text, font, color);
    response
}

/// A square icon control. The visible chrome is inset; the touch target is not.
pub(crate) fn icon_button(ui: &mut Ui, glyph: Glyph, p: &Palette, label: &str) -> Response {
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(TAP), Sense::click());
    response.widget_info(|| WidgetInfo::labeled(WidgetType::Button, true, label));
    let chrome = Rect::from_center_size(rect.center(), Vec2::splat(38.0));
    paint_button(ui, chrome, 13.0, p, false, &response);
    glyph.paint(
        ui.painter(),
        Rect::from_center_size(chrome.center(), Vec2::splat(19.0)),
        p.text,
    );
    response
}

fn paint_button(ui: &Ui, rect: Rect, radius: f32, p: &Palette, primary: bool, response: &Response) {
    let pressed = response.is_pointer_button_down_on();
    if primary {
        // Unslop: the primary action is monochrome. A solid white plate with
        // near-black text is the strongest affordance on the screen without
        // spending the one accent on chrome. Colour belongs to app icons only.
        let fill = if pressed {
            mix(p.text, Color32::BLACK, 12)
        } else {
            p.text
        };
        ui.painter().rect_filled(rect, radius, fill);
    } else {
        // Secondary controls are chrome-free: the glyph or word is the control,
        // and only a press shows anything behind it.
        if pressed {
            ui.painter().rect_filled(rect, radius, p.glass_strong);
        }
    }
}

/// A tappable settings row with a label, an optional value and a chevron.
pub(crate) fn tap_row(
    ui: &mut Ui,
    p: &Palette,
    first: bool,
    label: &str,
    value: Option<&str>,
) -> Response {
    let (rect, response) = ui.allocate_exact_size(vec2(ui.available_width(), 52.0), Sense::click());
    divider(ui, p, rect.top(), first);
    if response.is_pointer_button_down_on() {
        ui.painter()
            .rect_filled(rect.shrink2(vec2(8.0, 4.0)), 12.0, p.glass_strong);
    }
    ui.painter().text(
        pos2(rect.left(), rect.center().y),
        Align2::LEFT_CENTER,
        label,
        FontId::proportional(16.0),
        p.text,
    );
    Glyph::Chevron.paint(
        ui.painter(),
        Rect::from_center_size(
            pos2(rect.right() - 10.0, rect.center().y),
            Vec2::splat(16.0),
        ),
        p.faint,
    );
    if let Some(value) = value {
        let font = FontId::proportional(14.0);
        let room = rect.right() - rect.left() - 40.0;
        let text = elide_to(ui, value, font.clone(), room);
        let galley = ui.fonts(|f| f.layout_no_wrap(text, font, p.muted));
        let at = pos2(
            rect.right() - 26.0 - galley.size().x,
            rect.center().y - galley.size().y / 2.0,
        );
        ui.painter().galley(at, galley, p.muted);
    }
    response
}

/// A borderless full-width tap target for a destructive or secondary action.
pub(crate) fn text_action(ui: &mut Ui, text: &str, color: Color32) -> Response {
    let (rect, response) = ui.allocate_exact_size(vec2(ui.available_width(), TAP), Sense::click());
    response.widget_info(|| WidgetInfo::labeled(WidgetType::Button, true, text));
    let color = if response.is_pointer_button_down_on() {
        Color32::WHITE
    } else {
        color
    };
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        text,
        FontId::proportional(14.0),
        color,
    );
    response
}

/// A read-only label/value row, used by the app information sheet.
pub(crate) fn value_row(ui: &mut Ui, p: &Palette, first: bool, label: &str, value: &str) {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 52.0), Sense::hover());
    divider(ui, p, rect.top(), first);
    ui.painter().text(
        pos2(rect.left(), rect.center().y),
        Align2::LEFT_CENTER,
        label,
        FontId::proportional(16.0),
        p.text,
    );
    let font = FontId::proportional(14.0);
    let text = elide_to(ui, value, font.clone(), rect.width() * 0.58);
    let galley = ui.fonts(|f| f.layout_no_wrap(text, font, p.text));
    ui.painter().galley(
        pos2(
            rect.right() - galley.size().x,
            rect.center().y - galley.size().y / 2.0,
        ),
        galley,
        p.text,
    );
}

/// A row holding a label and a switch, returning whether it was toggled.
pub(crate) fn toggle_row(
    ui: &mut Ui,
    p: &Palette,
    first: bool,
    label: &str,
    on: &mut bool,
) -> bool {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 52.0), Sense::hover());
    divider(ui, p, rect.top(), first);
    ui.painter().text(
        pos2(rect.left(), rect.center().y),
        Align2::LEFT_CENTER,
        label,
        FontId::proportional(16.0),
        p.text,
    );
    let target =
        Rect::from_center_size(pos2(rect.right() - 22.0, rect.center().y), vec2(44.0, TAP));
    let response = ui.interact(target, ui.id().with(("toggle", label)), Sense::click());
    let changed = response.clicked();
    if changed {
        *on = !*on;
    }
    let track =
        Rect::from_center_size(pos2(rect.right() - 22.0, rect.center().y), vec2(44.0, 26.0));
    ui.painter()
        .rect_filled(track, 13.0, if *on { p.text } else { p.glass_strong });
    if !*on {
        ui.painter()
            .rect_stroke(track, 13.0, Stroke::new(1.0_f32, p.edge));
    }
    let knob = if *on {
        track.right() - 13.0
    } else {
        track.left() + 13.0
    };
    ui.painter().circle_filled(
        pos2(knob, track.center().y),
        10.0,
        if *on { p.base } else { p.muted },
    );
    changed
}

pub(crate) fn divider(ui: &Ui, p: &Palette, y: f32, first: bool) {
    if !first {
        ui.painter().hline(
            ui.max_rect().left()..=ui.max_rect().right(),
            y.floor() + 0.5,
            Stroke::new(1.0_f32, p.hairline),
        );
    }
}

/// Keeps text inside a pixel budget by eliding with an ellipsis.
pub(crate) fn elide_to(ui: &Ui, text: &str, font: FontId, width: f32) -> String {
    let fits = |s: &str| {
        ui.fonts(|f| {
            f.layout_no_wrap(s.to_owned(), font.clone(), Color32::WHITE)
                .size()
                .x
        }) <= width
    };
    if fits(text) {
        return text.to_owned();
    }
    let chars: Vec<char> = text.chars().collect();
    let mut end = chars.len();
    while end > 0 {
        end -= 1;
        let candidate: String = chars[..end].iter().collect::<String>() + "…";
        if fits(&candidate) {
            return candidate;
        }
    }
    "…".to_owned()
}

/// A settings section caption above a glass card.
pub(crate) fn section(ui: &mut Ui, p: &Palette, title: &str) {
    ui.add_space(24.0);
    // Painted rather than laid out as a widget: a label widget inside a
    // horizontal row inherits the touch height and opens a 40 point hole
    // between the header and its card.
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 17.0), Sense::hover());
    ui.painter().text(
        pos2(rect.left() + SIDE + 2.0, rect.center().y),
        Align2::LEFT_CENTER,
        title.to_uppercase(),
        FontId::proportional(13.0),
        p.muted,
    );
}

/// Wraps a group of rows in one glass card.
pub(crate) fn card<R>(ui: &mut Ui, p: &Palette, add: impl FnOnce(&mut Ui) -> R) -> R {
    egui::Frame::none()
        .fill(p.glass)
        .rounding(Rounding::same(16.0))
        .outer_margin(Margin::symmetric(SIDE - 4.0, 0.0))
        .inner_margin(Margin::symmetric(16.0, 0.0))
        .show(ui, add)
        .inner
}

/// Paints an application icon, or a legible placeholder when there is none.
pub(crate) fn app_icon(
    ui: &Ui,
    rect: Rect,
    texture: Option<&egui::TextureHandle>,
    name: &str,
    p: &Palette,
) {
    let radius = (rect.width() * 0.23).min(16.0);
    if let Some(texture) = texture {
        egui::Image::new((texture.id(), rect.size()))
            .rounding(Rounding::same(radius))
            .paint_at(ui, rect);
    } else {
        ui.painter().rect_filled(rect, radius, p.glass_strong);
        ui.painter()
            .rect_stroke(rect, radius, Stroke::new(1.0_f32, p.edge));
        ui.painter().text(
            rect.center(),
            Align2::CENTER_CENTER,
            name.chars()
                .next()
                .unwrap_or('?')
                .to_uppercase()
                .to_string(),
            FontId::proportional(rect.height() * 0.42),
            p.muted,
        );
    }
}

/// Application-owned symbols, drawn as strokes so no font glyph is required.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Glyph {
    Gear,
    Back,
    Close,
    Chevron,
    Folder,
}

impl Glyph {
    pub(crate) fn paint(self, painter: &Painter, rect: Rect, color: Color32) {
        let scale = rect.width().min(rect.height()) / 16.0;
        let origin = rect.center() - vec2(8.0, 8.0) * scale;
        let p = |v: [f32; 2]| origin + vec2(v[0], v[1]) * scale;
        let stroke = Stroke::new(1.35 * scale, color);
        let line = |pts: &[[f32; 2]]| {
            painter.add(Shape::line(pts.iter().copied().map(p).collect(), stroke));
        };
        match self {
            Self::Gear => {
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
                painter.circle_stroke(p([8., 8.]), 2.3 * scale, stroke);
            }
            Self::Back => {
                line(&[[10.2, 3.4], [5.6, 8.], [10.2, 12.6]]);
            }
            Self::Close => {
                line(&[[4.6, 4.6], [11.4, 11.4]]);
                line(&[[4.6, 11.4], [11.4, 4.6]]);
            }
            Self::Chevron => {
                line(&[[6.4, 4.2], [10.2, 8.], [6.4, 11.8]]);
            }
            Self::Folder => {
                line(&[
                    [1.9, 4.4],
                    [6.1, 4.4],
                    [7.6, 5.9],
                    [14.1, 5.9],
                    [14.1, 12.6],
                    [1.9, 12.6],
                    [1.9, 4.4],
                ]);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn palette_clamps_the_accent_index() {
        let p = Palette::new(99, false);
        assert_eq!(p.accent, Color32::from_rgb(255, 194, 120));
    }
}
