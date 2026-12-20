//! Retained scene-graph model shared by the shell and (later) the real
//! UIKit/CoreAnimation translation. Phase 1 renders this model with the
//! shell's egui/wgpu pass; phase 3 maps UIView/CALayer onto the same nodes.

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}
impl Rect {
    pub fn contains(&self, px: f32, py: f32) -> bool {
        px >= self.x && px < self.x + self.width && py >= self.y && py < self.y + self.height
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ColorRgba(pub f32, pub f32, pub f32, pub f32);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextAlign {
    Left,
    Center,
    Right,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Texture {
    pub size: [usize; 2],
    pub rgba: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TextureWrap {
    ClampToEdge,
    Repeat,
    MirrorRepeat,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TextureFilter {
    Nearest,
    Linear,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TextureSampler {
    /// GLES axes S (horizontal) and T (vertical), kept independent.
    pub wrap: [TextureWrap; 2],
    pub min: TextureFilter,
    pub mag: TextureFilter,
}

impl TextureSampler {
    pub const LEGACY: Self = Self {
        wrap: [TextureWrap::ClampToEdge; 2],
        min: TextureFilter::Linear,
        mag: TextureFilter::Linear,
    };
}

#[derive(Debug, Clone, PartialEq)]
pub struct Vertex {
    pub pos: [f32; 2],
    pub uv: [f32; 2],
    pub color: [u8; 4],
}

#[derive(Debug, Clone, PartialEq)]
pub struct Draw {
    pub vertices: Vec<Vertex>,
    pub texture: Option<std::sync::Arc<Texture>>,
    /// A GPU view generated on the window device. texture remains the fallback
    /// for host registration failure, device change or non-window consumers.
    pub resident: Option<std::sync::Arc<crate::resident_present::ResidentGuestImage>>,
    /// Snapshot from the guest draw, unaffected by later texture parameters.
    pub sampler: Option<TextureSampler>,
    /// Color-only line draws using GLES SRC_ALPHA, ONE.
    pub additive: bool,
}

impl Draw {
    /// Resolve a CPU image only for a consumer that cannot use the resident view.
    pub fn cpu_texture(&self) -> Option<&std::sync::Arc<Texture>> {
        self.texture
            .as_ref()
            .or_else(|| self.resident.as_ref()?.cpu_fallback())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum SceneNode {
    Surface {
        frame: Rect,
        clear: [f32; 4],
        draws: std::sync::Arc<Vec<Draw>>,
    },
    View {
        frame: Rect,
        background: ColorRgba,
        corner_radius: f32,
        children: Vec<SceneNode>,
    },
    Label {
        frame: Rect,
        text: String,
        font_size: f32,
        color: ColorRgba,
        align: TextAlign,
    },
    Button {
        frame: Rect,
        title: String,
        font_size: f32,
        corner_radius: f32,
        background: ColorRgba,
        text_color: ColorRgba,
        align_left_circle: bool,
        action: String,
    },
    Image {
        frame: Rect,
        name: String,
    },
}

impl SceneNode {
    pub fn frame(&self) -> &Rect {
        match self {
            Self::View { frame, .. } => frame,
            Self::Label { frame, .. } => frame,
            Self::Button { frame, .. } => frame,
            Self::Surface { frame, .. } | Self::Image { frame, .. } => frame,
        }
    }
    /// Depth-first hit test for buttons (touch target resolution).
    pub fn hit_button(&self, px: f32, py: f32) -> Option<&str> {
        match self {
            Self::Button { frame, action, .. } => {
                if frame.contains(px, py) {
                    Some(action.as_str())
                } else {
                    None
                }
            }
            Self::View {
                frame, children, ..
            } => children
                .iter()
                .rev()
                .find_map(|c| c.hit_button(px - frame.x, py - frame.y)),
            _ => None,
        }
    }
}

/// Minimal hello scene: the text the guest wrote, rendered as a label.
pub fn hello_scene(text: &str) -> SceneNode {
    SceneNode::View {
        frame: Rect {
            x: 0.0,
            y: 0.0,
            width: 390.0,
            height: 844.0,
        },
        background: ColorRgba(0.0, 0.0, 0.0, 1.0),
        corner_radius: 0.0,
        children: vec![SceneNode::Label {
            frame: Rect {
                x: 24.0,
                y: 380.0,
                width: 342.0,
                height: 60.0,
            },
            text: if text.trim().is_empty() {
                "(no guest output)".to_string()
            } else {
                text.trim().to_string()
            },
            font_size: 34.0,
            color: ColorRgba(1.0, 1.0, 1.0, 1.0),
            align: TextAlign::Left,
        }],
    }
}

// ---------------------------------------------------------------------------
// Calculator core — pure logic for Compatibility Target 001
// (StandardCalculator, clean-room rebuild in everettjf/copyapp).
// This logic is exercised today by the shell's calculator preview; later the
// guest app's own buttons drive the same operations through UIKit stubs.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CalcKey {
    Digit(u8),
    Clear,
    Sign,
    Percent,
    Decimal,
    Add,
    Subtract,
    Multiply,
    Divide,
    Equals,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CalcCore {
    display: String,
    accumulator: Option<f64>,
    pending_op: Option<CalcKey>,
    entering: bool,
    error: bool,
}

impl Default for CalcCore {
    fn default() -> Self {
        Self::new()
    }
}

impl CalcCore {
    pub fn new() -> Self {
        Self {
            display: "0".to_string(),
            accumulator: None,
            pending_op: None,
            entering: false,
            error: false,
        }
    }
    pub fn display(&self) -> &str {
        &self.display
    }
    pub fn pending_op(&self) -> Option<CalcKey> {
        self.pending_op
    }
    pub fn is_entering(&self) -> bool {
        self.entering
    }

    pub fn press(&mut self, key: CalcKey) {
        if self.error && !matches!(key, CalcKey::Clear) {
            return;
        }
        match key {
            CalcKey::Clear => *self = Self::new(),
            CalcKey::Digit(d) => {
                if !self.entering {
                    self.display = d.to_string();
                    self.entering = true;
                } else if self.display == "0" {
                    self.display = d.to_string();
                } else if self.display == "-0" {
                    self.display = format!("-{d}");
                } else if self.display.chars().filter(|c| c.is_ascii_digit()).count() < 9 {
                    self.display.push_str(&d.to_string());
                }
            }
            CalcKey::Decimal => {
                if !self.entering {
                    self.display = "0.".to_string();
                    self.entering = true;
                } else if !self.display.contains('.') {
                    self.display.push('.');
                }
            }
            CalcKey::Sign => {
                if let Ok(v) = self.parse() {
                    self.display = format_value(-v);
                    self.entering = true;
                }
            }
            CalcKey::Percent => {
                if let Ok(v) = self.parse() {
                    self.display = format_value(v / 100.0);
                    self.entering = true;
                }
            }
            CalcKey::Add | CalcKey::Subtract | CalcKey::Multiply | CalcKey::Divide => {
                self.commit_pending();
                if self.error {
                    return;
                }
                self.accumulator = self.parse().ok();
                self.pending_op = Some(key);
                self.entering = false;
            }
            CalcKey::Equals => {
                self.commit_pending();
                self.pending_op = None;
                self.accumulator = None;
                self.entering = false;
            }
        }
    }

    fn parse(&self) -> Result<f64, ()> {
        self.display.parse::<f64>().map_err(|_| ())
    }

    fn commit_pending(&mut self) {
        if let (Some(acc), Some(op)) = (self.accumulator, self.pending_op) {
            if let Ok(rhs) = self.parse() {
                if matches!(op, CalcKey::Divide) && rhs == 0.0 {
                    self.display = "Error".to_string();
                    self.error = true;
                    self.entering = false;
                    return;
                }
                let r = match op {
                    CalcKey::Add => acc + rhs,
                    CalcKey::Subtract => acc - rhs,
                    CalcKey::Multiply => acc * rhs,
                    CalcKey::Divide => acc / rhs,
                    _ => rhs,
                };
                self.display = format_value(r);
                self.accumulator = Some(r);
            }
        }
    }
}

/// iOS-calculator-like formatting: integers without `.0`, up to 9 sig digits.
pub fn format_value(v: f64) -> String {
    if v == 0.0 {
        return "0".to_string();
    }
    if v.fract() == 0.0 && v.abs() < 1e15 {
        return format!("{}", v as i64);
    }
    let mut s = format!("{v:.8}");
    while s.contains('.') && s.ends_with('0') {
        s.pop();
    }
    if s.ends_with('.') {
        s.pop();
    }
    s
}

/// Layout of the StandardCalculator-style button grid (titles + actions),
/// shared by the preview UI and the phase-3 UIKit mapping tests.
pub const CALC_BUTTONS: [[(&str, CalcKey); 4]; 5] = [
    [
        ("AC", CalcKey::Clear),
        ("-/+", CalcKey::Sign),
        ("%", CalcKey::Percent),
        ("÷", CalcKey::Divide),
    ],
    [
        ("7", CalcKey::Digit(7)),
        ("8", CalcKey::Digit(8)),
        ("9", CalcKey::Digit(9)),
        ("×", CalcKey::Multiply),
    ],
    [
        ("4", CalcKey::Digit(4)),
        ("5", CalcKey::Digit(5)),
        ("6", CalcKey::Digit(6)),
        ("−", CalcKey::Subtract),
    ],
    [
        ("1", CalcKey::Digit(1)),
        ("2", CalcKey::Digit(2)),
        ("3", CalcKey::Digit(3)),
        ("+", CalcKey::Add),
    ],
    [
        ("0", CalcKey::Digit(0)),
        (".", CalcKey::Decimal),
        ("=", CalcKey::Equals),
        ("=", CalcKey::Equals),
    ],
];

#[cfg(test)]
mod tests {
    use super::*;

    fn seq(keys: &[CalcKey]) -> String {
        let mut c = CalcCore::new();
        for k in keys {
            c.press(*k);
        }
        c.display().to_string()
    }

    #[test]
    fn calculator_arithmetic() {
        use CalcKey::*;
        assert_eq!(seq(&[Digit(1), Digit(2), Add, Digit(3), Equals]), "15");
        assert_eq!(seq(&[Digit(9), Subtract, Digit(4), Equals]), "5");
        assert_eq!(seq(&[Digit(6), Multiply, Digit(7), Equals]), "42");
        assert_eq!(seq(&[Digit(8), Divide, Digit(2), Equals]), "4");
        assert_eq!(seq(&[Digit(1), Digit(0), Divide, Digit(4), Equals]), "2.5");
        assert_eq!(seq(&[Digit(5), Divide, Digit(0), Equals]), "Error");
        assert_eq!(seq(&[Digit(5), Digit(0), Percent]), "0.5");
        assert_eq!(seq(&[Digit(5), Sign]), "-5");
        assert_eq!(
            seq(&[
                Digit(1),
                Decimal,
                Digit(5),
                Add,
                Digit(2),
                Decimal,
                Digit(5),
                Equals
            ]),
            "4"
        );
        assert_eq!(seq(&[Digit(9), Clear]), "0");
        // Chained: 2 + 3 + 4 =
        assert_eq!(seq(&[Digit(2), Add, Digit(3), Add, Digit(4), Equals]), "9");
    }

    #[test]
    fn scene_hit_test() {
        let s = hello_scene("hello from iOS");
        assert_eq!(s.frame().width, 390.0);
        let t = SceneNode::View {
            frame: Rect {
                x: 0.0,
                y: 0.0,
                width: 100.0,
                height: 100.0,
            },
            background: ColorRgba(0.0, 0.0, 0.0, 1.0),
            corner_radius: 0.0,
            children: vec![SceneNode::Button {
                frame: Rect {
                    x: 10.0,
                    y: 10.0,
                    width: 40.0,
                    height: 40.0,
                },
                title: "OK".into(),
                font_size: 16.0,
                corner_radius: 8.0,
                background: ColorRgba(1.0, 0.0, 0.0, 1.0),
                text_color: ColorRgba(1.0, 1.0, 1.0, 1.0),
                align_left_circle: false,
                action: "ok".into(),
            }],
        };
        assert_eq!(t.hit_button(20.0, 20.0), Some("ok"));
        assert_eq!(t.hit_button(90.0, 90.0), None);
    }
}
