//! CoreGraphics path construction and filling into guest RGBA8 bitmaps.
//!
//! Covered call set (public Apple documentation semantics only):
//!   paths:      CGPathCreateMutable, CGPathMoveToPoint, CGPathAddLineToPoint,
//!               CGPathAddRect, CGPathAddEllipseInRect, CGPathCloseSubpath,
//!               CGPathRelease
//!   context:    CGContextBeginPath, CGContextMoveToPoint,
//!               CGContextAddLineToPoint, CGContextAddRect, CGContextClosePath,
//!               CGContextAddPath, CGContextFillPath, CGContextEOFillPath,
//!               CGContextSetRGBFillColor, CGContextSetGrayFillColor
//!   unsupported and logged: CGContextStrokePath, CGContextFillRects
//!
//! Documented behaviour implemented:
//!   - Filling closes open subpaths (Quartz closes them implicitly), so a
//!     move/line/line triangle fills as a triangle.
//!   - `CGContextFillPath` uses the non-zero winding rule; `CGContextEOFillPath`
//!     uses the even-odd rule, so a self-overlapping subpath leaves a hole under
//!     even-odd and stays solid under non-zero.
//!   - Fill colour components are 0...1 and are clamped; alpha composites over
//!     existing pixels source-over.
//!   - `CGBitmapContextCreate` storage here is premultiplied RGBA8 (the same
//!     convention the image-drawing path already reads), so compositing keeps
//!     `r,g,b <= a`.
//!
//! Known deviation, stated rather than hidden: Quartz antialiases edges. This
//! rasteriser averages 4 scanline sub-samples with exact horizontal coverage,
//! which matches Quartz for axis-aligned and pixel-aligned geometry and can
//! differ by a partial-coverage value on a diagonal edge. Stroking is not
//! implemented and says so.
//!
//! The `wg_core_only` cfg is set only by the standalone harness in the agent
//! log; it compiles the host-independent rasteriser without the crate glue.

#![allow(unexpected_cfgs)]

use std::collections::{BTreeMap, HashMap};

/// Vertical sub-samples per pixel row.
const SUBSAMPLES: usize = 4;
/// Throw-away guard so a hostile guest cannot grow a path without bound.
const MAX_EDGES: usize = 1 << 16;
/// Ellipse flattening: segments per quadrant.
const ELLIPSE_SEGMENTS: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Point {
    pub x: f64,
    pub y: f64,
}

impl Point {
    fn new(x: f64, y: f64) -> Self {
        Self { x, y }
    }

    fn finite(self) -> bool {
        self.x.is_finite() && self.y.is_finite()
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct Subpath {
    pub points: Vec<Point>,
    pub closed: bool,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct Path {
    pub subpaths: Vec<Subpath>,
}

impl Path {
    pub(super) fn move_to(&mut self, x: f64, y: f64) {
        let p = Point::new(x, y);
        if !p.finite() || self.edge_count() >= MAX_EDGES {
            return;
        }
        self.subpaths.push(Subpath {
            points: vec![p],
            closed: false,
        });
    }

    pub(super) fn line_to(&mut self, x: f64, y: f64) {
        let p = Point::new(x, y);
        if !p.finite() {
            return;
        }
        match self.subpaths.last_mut() {
            Some(sub) if sub.points.len() < MAX_EDGES => sub.points.push(p),
            // Quartz starts a new subpath at the point when there is none.
            _ => self.move_to(x, y),
        }
    }

    pub(super) fn close(&mut self) {
        if let Some(sub) = self.subpaths.last_mut() {
            sub.closed = true;
        }
    }

    /// `CGPathAddRect` appends a closed rectangular subpath.
    pub(super) fn add_rect(&mut self, x: f64, y: f64, w: f64, h: f64) {
        if !(x.is_finite() && y.is_finite() && w.is_finite() && h.is_finite()) {
            return;
        }
        // Quartz normalises a negative-sized rect instead of dropping it.
        let (x0, x1) = if w < 0.0 { (x + w, x) } else { (x, x + w) };
        let (y0, y1) = if h < 0.0 { (y + h, y) } else { (y, y + h) };
        if x0 == x1 || y0 == y1 {
            return;
        }
        self.subpaths.push(Subpath {
            points: vec![
                Point::new(x0, y0),
                Point::new(x1, y0),
                Point::new(x1, y1),
                Point::new(x0, y1),
            ],
            closed: true,
        });
    }

    /// `CGPathAddEllipseInRect` flattens the ellipse into line segments; the
    /// rect is the bounding box, as documented.
    pub(super) fn add_ellipse(&mut self, x: f64, y: f64, w: f64, h: f64) {
        if !(x.is_finite() && y.is_finite() && w.is_finite() && h.is_finite()) {
            return;
        }
        if w == 0.0 || h == 0.0 {
            return;
        }
        let (cx, cy) = (x + w / 2.0, y + h / 2.0);
        let (rx, ry) = (w.abs() / 2.0, h.abs() / 2.0);
        let steps = ELLIPSE_SEGMENTS * 4;
        let mut points = Vec::with_capacity(steps);
        for i in 0..steps {
            let t = std::f64::consts::TAU * i as f64 / steps as f64;
            points.push(Point::new(cx + rx * t.cos(), cy + ry * t.sin()));
        }
        self.subpaths.push(Subpath {
            points,
            closed: true,
        });
    }

    /// Appends another path's subpaths (CGContextAddPath copies the geometry).
    pub(super) fn append(&mut self, other: &Path) {
        for sub in &other.subpaths {
            if self.edge_count() + sub.points.len() > MAX_EDGES {
                return;
            }
            self.subpaths.push(sub.clone());
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.subpaths.iter().all(|s| s.points.len() < 2)
    }

    fn edge_count(&self) -> usize {
        self.subpaths
            .iter()
            .map(|s| s.points.len().saturating_sub(1))
            .sum()
    }

    /// Fill edges. Filling closes every open subpath, which is what Quartz
    /// documents, so the closing segment is included here.
    pub(super) fn edges(&self) -> Vec<(Point, Point)> {
        let mut out = Vec::with_capacity(self.edge_count() + self.subpaths.len());
        for sub in &self.subpaths {
            if sub.points.len() < 2 {
                continue;
            }
            for pair in sub.points.windows(2) {
                out.push((pair[0], pair[1]));
            }
            if sub.points.len() > 2 || sub.closed {
                out.push((sub.points[sub.points.len() - 1], sub.points[0]));
            }
        }
        out
    }
}

/// Coverage (0 = untouched, 255 = fully covered) for a fill of `path` into a
/// `width` x `height` surface, using the non-zero winding rule or even-odd.
pub(super) fn coverage(path: &Path, width: usize, height: usize, even_odd: bool) -> Vec<u8> {
    let mut acc = vec![0u32; width.saturating_mul(height)];
    if width == 0 || height == 0 {
        return Vec::new();
    }
    let edges = path.edges();
    if edges.is_empty() {
        return vec![0u8; width * height];
    }
    let mut xs: Vec<(f64, i32)> = Vec::with_capacity(edges.len());
    // Weight of one sub-sample row in 1/255 units.
    let row_weight = 255.0 / SUBSAMPLES as f64;
    for py in 0..height {
        for s in 0..SUBSAMPLES {
            let y = py as f64 + (s as f64 + 0.5) / SUBSAMPLES as f64;
            xs.clear();
            for (a, b) in &edges {
                // Half-open test so a vertex shared by two edges counts once.
                if (a.y <= y) == (b.y <= y) || a.y == b.y {
                    continue;
                }
                let t = (y - a.y) / (b.y - a.y);
                let x = a.x + t * (b.x - a.x);
                if !x.is_finite() {
                    continue;
                }
                xs.push((x, if b.y > a.y { 1 } else { -1 }));
            }
            if xs.len() < 2 {
                continue;
            }
            xs.sort_by(|p, q| p.0.total_cmp(&q.0));
            let mut winding = 0i32;
            let mut parity = 0u32;
            let mut span_start: Option<f64> = None;
            for (x, dir) in xs.iter() {
                let was_inside = if even_odd {
                    parity % 2 == 1
                } else {
                    winding != 0
                };
                winding += *dir;
                parity = parity.wrapping_add(1);
                let inside = if even_odd {
                    parity % 2 == 1
                } else {
                    winding != 0
                };
                match (was_inside, inside) {
                    (false, true) => span_start = Some(*x),
                    (true, false) => {
                        if let Some(start) = span_start.take() {
                            add_span(&mut acc, width, py, start, *x, row_weight);
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    acc.iter().map(|v| (*v).min(255) as u8).collect()
}

/// Add one horizontal span with exact horizontal pixel coverage.
fn add_span(acc: &mut [u32], width: usize, row: usize, start: f64, end: f64, row_weight: f64) {
    let a = start.max(0.0);
    let b = end.min(width as f64);
    if !(b > a) {
        return;
    }
    let base = row * width;
    let first = a.floor() as usize;
    let last = (b.ceil() as usize).min(width).saturating_sub(1);
    if first > last {
        return;
    }
    for px in first..=last {
        let left = (px as f64).max(a);
        let right = ((px + 1) as f64).min(b);
        if right <= left {
            continue;
        }
        let add = (right - left) * row_weight;
        acc[base + px] = (acc[base + px] as f64 + add).round() as u32;
    }
}

/// Fill colour, components 0...1 as `CGContextSetRGBFillColor:` takes them.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Fill {
    pub r: f64,
    pub g: f64,
    pub b: f64,
    pub a: f64,
}

impl Default for Fill {
    /// Quartz starts a context with a black fill colour.
    fn default() -> Self {
        Self {
            r: 0.0,
            g: 0.0,
            b: 0.0,
            a: 1.0,
        }
    }
}

fn unit(v: f64) -> f64 {
    if v.is_nan() {
        0.0
    } else {
        v.max(0.0).min(1.0)
    }
}

impl Fill {
    pub(super) fn rgb(r: f64, g: f64, b: f64, a: f64) -> Self {
        Self {
            r: unit(r),
            g: unit(g),
            b: unit(b),
            a: unit(a),
        }
    }

    pub(super) fn gray(v: f64, a: f64) -> Self {
        let v = unit(v);
        Self::rgb(v, v, v, a)
    }
}

/// Source-over composite of a premultiplied RGBA8 destination pixel with a fill
/// at `coverage` (0...255). Keeps the premultiplied invariant `rgb <= alpha`.
pub(super) fn blend(dst: [u8; 4], fill: Fill, coverage: u8) -> [u8; 4] {
    if coverage == 0 {
        return dst;
    }
    let src_a = fill.a * (coverage as f64 / 255.0);
    if src_a <= 0.0 {
        return dst;
    }
    let inv = 1.0 - src_a;
    // Premultiplied source-over: src_component * alpha * coverage + dst * (1-a).
    let mix =
        |s: f64, d: u8| -> u8 { (s * src_a + d as f64 * inv).round().clamp(0.0, 255.0) as u8 };
    let r = mix(fill.r * 255.0, dst[0]);
    let g = mix(fill.g * 255.0, dst[1]);
    let b = mix(fill.b * 255.0, dst[2]);
    let a = mix(255.0, dst[3]);
    // Premultiplied storage: never let a colour channel exceed alpha.
    let clamp = |c: u8, a: u8| c.min(a);
    [clamp(r, a), clamp(g, a), clamp(b, a), a]
}

/// Why a CoreGraphics entry point is not honoured.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Unsupported {
    /// Quartz stroking needs join/cap/dash geometry this rasteriser lacks.
    Stroke = 4,
    /// Filling a rect array would add a second fill entry point with its own
    /// coverage rules; not implemented yet.
    FillRects = 2,
}

impl Unsupported {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Stroke => "cg-stroke-not-implemented",
            Self::FillRects => "cg-fill-rects-not-implemented",
        }
    }

    fn weight(self) -> u64 {
        self as u64
    }
}

#[derive(Debug, Default, Clone)]
struct MissingEntry {
    calls: u64,
    selectors: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct MissingNote {
    pub rank: usize,
    pub impact: u64,
    pub calls: u64,
    pub reason: &'static str,
}

/// Per-session path and fill state. `Default` is what `FrameworkState::new`
/// needs, and `Clone` because `FrameworkState` is cloned.
#[derive(Debug, Default, Clone)]
pub(super) struct Paths {
    standalone: HashMap<u64, Path>,
    current: HashMap<u64, Path>,
    fills: HashMap<u64, Fill>,
    missing: BTreeMap<u8, MissingEntry>,
}

impl Paths {
    pub(super) fn create_path(&mut self, object: u64) -> bool {
        if self.standalone.len() >= 4096 {
            return false;
        }
        self.standalone.insert(object, Path::default());
        true
    }

    pub(super) fn path_mut(&mut self, object: u64) -> Option<&mut Path> {
        self.standalone.get_mut(&object)
    }

    pub(super) fn release_path(&mut self, object: u64) {
        self.standalone.remove(&object);
    }

    /// The pending path for a context; created on first mutation.
    pub(super) fn current_mut(&mut self, context: u64) -> &mut Path {
        self.current.entry(context).or_default()
    }

    pub(super) fn take_current(&mut self, context: u64) -> Path {
        self.current.remove(&context).unwrap_or_default()
    }

    pub(super) fn fill(&mut self, context: u64) -> Fill {
        self.fills.get(&context).copied().unwrap_or_default()
    }

    pub(super) fn set_fill(&mut self, context: u64, fill: Fill) {
        self.fills.insert(context, fill);
    }

    pub(super) fn note(&mut self, kind: Unsupported, selector: &str) -> Option<MissingNote> {
        let entry = self.missing.entry(kind.weight() as u8).or_default();
        entry.calls += 1;
        let impact = kind.weight() * entry.calls;
        let calls = entry.calls;
        if entry.selectors.iter().any(|s| s == selector) {
            return None;
        }
        entry.selectors.push(selector.to_string());
        let rank = self.ranked().iter().position(|(k, _)| *k == kind)? + 1;
        Some(MissingNote {
            rank,
            impact,
            calls,
            reason: kind.label(),
        })
    }

    pub(super) fn ranked(&self) -> Vec<(Unsupported, u64)> {
        let mut v: Vec<(Unsupported, u64)> = self
            .missing
            .iter()
            .filter_map(|(w, e)| {
                let kind = if *w == Unsupported::Stroke.weight() as u8 {
                    Unsupported::Stroke
                } else {
                    Unsupported::FillRects
                };
                (e.calls > 0).then_some((kind, kind.weight() * e.calls))
            })
            .collect();
        v.sort_by(|a, b| {
            b.1.cmp(&a.1)
                .then(b.0.weight().cmp(&a.0.weight()))
                .then(a.0.label().cmp(b.0.label()))
        });
        v
    }
}

#[cfg(not(wg_core_only))]
mod host {
    use super::*;
    use crate::FrameworkState;
    use std::sync::{Arc, Mutex};
    use wineglass_runtime::memory::GuestMemory;
    use wineglass_runtime::stubs::{stub_handler, StubOutcome, StubRegistry};

    fn log_missing(selector: &str, note: Option<MissingNote>) {
        let Some(note) = note else {
            return;
        };
        eprintln!(
            "[wineglass:cg-path] missing-api rank=#{} [sel] {selector} impact={} calls={} \
             reason={}",
            note.rank, note.impact, note.calls, note.reason
        );
    }

    /// Fill the context's pending path into its premultiplied RGBA8 storage.
    fn fill_context(g: &mut FrameworkState, mem: &mut GuestMemory, context: u64, even_odd: bool) {
        let path = g.cg_paths.take_current(context);
        if path.is_empty() {
            return;
        }
        let Some(bitmap) = g.bitmaps.get(&context) else {
            return;
        };
        let (ptr, width, height, stride) = bitmap.surface();
        if width == 0 || height == 0 {
            return;
        }
        let fill = g.cg_paths.fill(context);
        let cov = coverage(&path, width, height, even_odd);
        // Bitmap storage is bottom-up: row 0 of the path is the last row.
        for y in 0..height {
            let start = y * width;
            let Some(slice) = cov.get(start..start + width) else {
                break;
            };
            if slice.iter().all(|c| *c == 0) {
                continue;
            }
            let offset = ptr + ((height - 1 - y) * stride) as u64;
            let Ok(mut row) = mem.read_bytes(offset, width * 4) else {
                break;
            };
            for (x, coverage) in slice.iter().enumerate() {
                if *coverage == 0 {
                    continue;
                }
                let i = x * 4;
                let dst = [row[i], row[i + 1], row[i + 2], row[i + 3]];
                let out = blend(dst, fill, *coverage);
                row[i..i + 4].copy_from_slice(&out);
            }
            if mem.write_bytes(offset, &row).is_err() {
                break;
            }
        }
    }

    pub(crate) fn install(reg: &mut StubRegistry, state: Arc<Mutex<FrameworkState>>) {
        for op in [
            "CGPathCreateMutable",
            "CGPathMoveToPoint",
            "CGPathAddLineToPoint",
            "CGPathAddRect",
            "CGPathAddEllipseInRect",
            "CGPathCloseSubpath",
            "CGPathRelease",
            "CGContextBeginPath",
            "CGContextMoveToPoint",
            "CGContextAddLineToPoint",
            "CGContextAddRect",
            "CGContextClosePath",
            "CGContextAddPath",
            "CGContextFillPath",
            "CGContextEOFillPath",
            "CGContextSetRGBFillColor",
            "CGContextSetGrayFillColor",
            "CGContextStrokePath",
            "CGContextFillRects",
        ] {
            let st = state.clone();
            reg.register(
                op,
                stub_handler(move |a, mem, _| {
                    let [obj, first, ..] = a.args;
                    let fp = a.fp;
                    let mut g = st.lock().unwrap();
                    let result = match op {
                        "CGPathCreateMutable" => {
                            let id = g.objc.alloc_object("CGMutablePath");
                            if g.cg_paths.create_path(id) {
                                id
                            } else {
                                0
                            }
                        }
                        "CGPathMoveToPoint" | "CGPathAddLineToPoint" => {
                            let (x, y) = (f64::from_bits(fp[0]), f64::from_bits(fp[1]));
                            if let Some(path) = g.cg_paths.path_mut(obj) {
                                if op == "CGPathMoveToPoint" {
                                    path.move_to(x, y);
                                } else {
                                    path.line_to(x, y);
                                }
                            }
                            0
                        }
                        "CGPathAddRect" | "CGPathAddEllipseInRect" => {
                            let c = [
                                f64::from_bits(fp[0]),
                                f64::from_bits(fp[1]),
                                f64::from_bits(fp[2]),
                                f64::from_bits(fp[3]),
                            ];
                            if let Some(path) = g.cg_paths.path_mut(obj) {
                                if op == "CGPathAddRect" {
                                    path.add_rect(c[0], c[1], c[2], c[3]);
                                } else {
                                    path.add_ellipse(c[0], c[1], c[2], c[3]);
                                }
                            }
                            0
                        }
                        "CGPathCloseSubpath" => {
                            if let Some(path) = g.cg_paths.path_mut(obj) {
                                path.close();
                            }
                            0
                        }
                        "CGPathRelease" => {
                            g.cg_paths.release_path(obj);
                            0
                        }
                        "CGContextBeginPath" => {
                            g.cg_paths.current_mut(obj).subpaths.clear();
                            0
                        }
                        "CGContextMoveToPoint" | "CGContextAddLineToPoint" => {
                            let (x, y) = (f64::from_bits(fp[0]), f64::from_bits(fp[1]));
                            let path = g.cg_paths.current_mut(obj);
                            if op == "CGContextMoveToPoint" {
                                path.move_to(x, y);
                            } else {
                                path.line_to(x, y);
                            }
                            0
                        }
                        "CGContextAddRect" => {
                            let c = [
                                f64::from_bits(fp[0]),
                                f64::from_bits(fp[1]),
                                f64::from_bits(fp[2]),
                                f64::from_bits(fp[3]),
                            ];
                            g.cg_paths.current_mut(obj).add_rect(c[0], c[1], c[2], c[3]);
                            0
                        }
                        "CGContextClosePath" => {
                            g.cg_paths.current_mut(obj).close();
                            0
                        }
                        "CGContextAddPath" => {
                            let source = g
                                .cg_paths
                                .path_mut(first)
                                .map(|p| p.clone())
                                .unwrap_or_default();
                            g.cg_paths.current_mut(obj).append(&source);
                            0
                        }
                        "CGContextFillPath" | "CGContextEOFillPath" => {
                            fill_context(&mut g, mem, obj, op == "CGContextEOFillPath");
                            0
                        }
                        "CGContextSetRGBFillColor" => {
                            let fill = Fill::rgb(
                                f64::from_bits(fp[0]),
                                f64::from_bits(fp[1]),
                                f64::from_bits(fp[2]),
                                f64::from_bits(fp[3]),
                            );
                            g.cg_paths.set_fill(obj, fill);
                            0
                        }
                        "CGContextSetGrayFillColor" => {
                            let fill = Fill::gray(f64::from_bits(fp[0]), f64::from_bits(fp[1]));
                            g.cg_paths.set_fill(obj, fill);
                            0
                        }
                        "CGContextStrokePath" | "CGContextFillRects" => {
                            let kind = if op == "CGContextStrokePath" {
                                Unsupported::Stroke
                            } else {
                                Unsupported::FillRects
                            };
                            let note = g.cg_paths.note(kind, op);
                            log_missing(op, note);
                            // A stroke leaves the current path consumed on iOS.
                            if op == "CGContextStrokePath" {
                                g.cg_paths.take_current(obj);
                            }
                            0
                        }
                        _ => 0,
                    };
                    StubOutcome::Return(result)
                }),
            );
        }
    }
}

#[cfg(not(wg_core_only))]
pub(crate) use host::install;

#[cfg(test)]
mod tests {
    use super::*;

    fn rect_path(x: f64, y: f64, w: f64, h: f64) -> Path {
        let mut p = Path::default();
        p.add_rect(x, y, w, h);
        p
    }

    fn cov_at(cov: &[u8], width: usize, x: usize, y: usize) -> u8 {
        cov[y * width + x]
    }

    #[test]
    fn rect_fill_covers_exactly_its_pixels() {
        // Hand-computed: a 10x10 rect at the origin of a 12x12 surface covers
        // pixels 0..9 in both axes fully and nothing else.
        let cov = coverage(&rect_path(0.0, 0.0, 10.0, 10.0), 12, 12, false);
        for y in 0..12 {
            for x in 0..12 {
                let expect = if x < 10 && y < 10 { 255 } else { 0 };
                assert_eq!(cov_at(&cov, 12, x, y), expect, "pixel ({x},{y})");
            }
        }
    }

    #[test]
    fn rect_fill_handles_fractional_edges() {
        // A rect from x=0.5 to x=3.0 covers pixel 0 at half and pixels 1..2
        // fully: 128 / 255 / 255.
        let cov = coverage(&rect_path(0.5, 0.0, 2.5, 4.0), 6, 6, false);
        assert_eq!(cov_at(&cov, 6, 0, 0), 128);
        assert_eq!(cov_at(&cov, 6, 1, 0), 255);
        assert_eq!(cov_at(&cov, 6, 2, 0), 255);
        assert_eq!(cov_at(&cov, 6, 3, 0), 0);
        assert_eq!(cov_at(&cov, 6, 0, 3), 128, "coverage repeats on every row");
    }

    #[test]
    fn filling_closes_an_open_subpath() {
        // move/line/line is a triangle once the implicit closing edge is added.
        let mut p = Path::default();
        p.move_to(0.0, 0.0);
        p.line_to(8.0, 0.0);
        p.line_to(0.0, 8.0);
        assert_eq!(p.edges().len(), 3, "open subpath is closed for filling");
        let cov = coverage(&p, 10, 10, false);
        assert_eq!(cov_at(&cov, 10, 0, 0), 255, "corner inside the triangle");
        // Pixel (7,0) meets the hypotenuse x+y=8: over the four sub-rows the
        // inside width is 0.875, 0.625, 0.375, 0.125 -> 1/2 coverage -> 128.
        assert_eq!(
            cov_at(&cov, 10, 7, 0),
            128,
            "half-covered by the hypotenuse"
        );
        assert_eq!(cov_at(&cov, 10, 1, 0), 255, "well inside the top edge");
        assert_eq!(cov_at(&cov, 10, 7, 7), 0, "outside the hypotenuse");
        assert_eq!(cov_at(&cov, 10, 9, 9), 0);
    }

    #[test]
    fn winding_rule_decides_the_overlap_hole() {
        // Two overlapping 4x4 squares: 0..4 and 2..6. The shared 2x2 region is
        // filled under non-zero winding and left empty under even-odd.
        let mut p = Path::default();
        p.add_rect(0.0, 0.0, 4.0, 4.0);
        p.add_rect(2.0, 2.0, 4.0, 4.0);
        let nonzero = coverage(&p, 8, 8, false);
        let even_odd = coverage(&p, 8, 8, true);
        assert_eq!(cov_at(&nonzero, 8, 3, 3), 255, "non-zero keeps the overlap");
        assert_eq!(
            cov_at(&even_odd, 8, 3, 3),
            0,
            "even-odd punches the overlap out"
        );
        assert_eq!(cov_at(&nonzero, 8, 0, 0), 255);
        assert_eq!(cov_at(&even_odd, 8, 0, 0), 255);
        assert_eq!(cov_at(&nonzero, 8, 5, 5), 255);
        assert_eq!(cov_at(&even_odd, 8, 5, 5), 255);
        assert_eq!(cov_at(&nonzero, 8, 7, 7), 0);
    }

    #[test]
    fn ellipse_fill_is_round() {
        // A 20x20 circle centred in a 24x24 surface: the centre and the middle
        // of each axis are covered, the bounding-box corners are not.
        let mut circle = Path::default();
        circle.add_ellipse(2.0, 2.0, 20.0, 20.0);
        let cov = coverage(&circle, 24, 24, false);
        assert_eq!(cov_at(&cov, 24, 12, 12), 255, "centre pixel");
        assert_eq!(cov_at(&cov, 24, 12, 3), 255, "top of the circle");
        assert_eq!(cov_at(&cov, 24, 3, 3), 0, "bounding-box corner is outside");
        assert_eq!(cov_at(&cov, 24, 21, 21), 0);
    }

    #[test]
    fn blend_is_source_over_and_keeps_premultiplied_alpha() {
        // Opaque red over transparent leaves red; half coverage over black
        // leaves half red.
        let red = Fill::rgb(1.0, 0.0, 0.0, 1.0);
        assert_eq!(blend([0, 0, 0, 0], red, 255), [255, 0, 0, 255]);
        let half = blend([0, 0, 0, 0], red, 128);
        assert_eq!(half[0], 128);
        assert!(
            half[0] <= half[3],
            "premultiplied channel never exceeds alpha"
        );
        // Zero coverage and zero alpha are no-ops.
        assert_eq!(blend([10, 20, 30, 40], red, 0), [10, 20, 30, 40]);
        assert_eq!(
            blend([10, 20, 30, 40], Fill::rgb(1.0, 1.0, 1.0, 0.0), 255),
            [10, 20, 30, 40]
        );
        // An opaque fill replaces the destination exactly.
        assert_eq!(
            blend([10, 20, 30, 40], Fill::rgb(0.0, 1.0, 0.0, 1.0), 255),
            [0, 255, 0, 255]
        );
    }

    #[test]
    fn fill_components_clamp_and_default_is_black() {
        assert_eq!(Fill::default(), Fill::rgb(0.0, 0.0, 0.0, 1.0));
        let f = Fill::rgb(2.0, -1.0, f64::NAN, 5.0);
        assert_eq!((f.r, f.g, f.b, f.a), (1.0, 0.0, 0.0, 1.0));
        let gray = Fill::gray(0.5, 1.0);
        assert_eq!((gray.r, gray.g, gray.b), (0.5, 0.5, 0.5));
    }

    #[test]
    fn path_state_tracks_contexts_and_releases_paths() {
        let mut paths = Paths::default();
        assert!(paths.create_path(0x100));
        paths.path_mut(0x100).unwrap().add_rect(0.0, 0.0, 1.0, 1.0);
        assert_eq!(paths.path_mut(0x100).unwrap().subpaths.len(), 1);
        // A context path starts empty, accumulates, and is consumed by a fill.
        paths.current_mut(0x200).add_rect(0.0, 0.0, 2.0, 2.0);
        let taken = paths.take_current(0x200);
        assert_eq!(taken.subpaths.len(), 1);
        assert!(
            paths.take_current(0x200).is_empty(),
            "fill consumes the path"
        );
        paths.set_fill(0x200, Fill::rgb(0.0, 0.0, 1.0, 1.0));
        assert_eq!(paths.fill(0x200).b, 1.0);
        assert_eq!(
            paths.fill(0x300),
            Fill::default(),
            "contexts do not share a fill"
        );
        paths.release_path(0x100);
        assert!(paths.path_mut(0x100).is_none());
    }

    #[test]
    fn append_copies_geometry_without_aliasing() {
        let mut source = Path::default();
        source.add_rect(0.0, 0.0, 2.0, 2.0);
        let mut target = Path::default();
        target.append(&source);
        target.subpaths[0].points[0].x = 99.0;
        assert_eq!(source.subpaths[0].points[0].x, 0.0, "geometry was copied");
    }

    #[test]
    fn unsupported_paths_rank_by_impact_and_log_once() {
        let mut p = Paths::default();
        let stroke = p.note(Unsupported::Stroke, "CGContextStrokePath").unwrap();
        assert_eq!((stroke.rank, stroke.impact), (1, 4));
        assert!(p.note(Unsupported::Stroke, "CGContextStrokePath").is_none());
        let rects = p
            .note(Unsupported::FillRects, "CGContextFillRects")
            .unwrap();
        assert_eq!(rects.rank, 2, "stroking outranks the rect-array fill");
        assert_eq!(p.ranked()[0].0, Unsupported::Stroke);
        assert_eq!(p.ranked()[1].1, 2);
        assert_eq!(p.ranked()[0].0.label(), "cg-stroke-not-implemented");
    }
}
