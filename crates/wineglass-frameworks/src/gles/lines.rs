//! GLES aliased line geometry for the shared retained/on-texture pipeline.
//! Preserve the requested width in context state, then round/clamp only during
//! rasterization. Butt-ended quads approximate hardware diamond-exit coverage;
//! width is measured in the segment's minor pixel axis (not logical points).
use wineglass_graphics::scene::Vertex;

pub(super) const LINE_WIDTH: u32 = 0x0b21;
pub(super) const ALIASED_LINE_WIDTH_RANGE: u32 = 0x846e;
pub(super) const WIDTH_RANGE: [f32; 2] = [1., 64.];

pub(super) fn raster_width(requested: f32) -> f32 {
    requested.round().clamp(WIDTH_RANGE[0], WIDTH_RANGE[1])
}

#[derive(Clone, Copy)]
pub(super) struct Endpoint {
    pub(super) xyzw: [f32; 4],
    pub(super) uv: [f32; 2],
    pub(super) color: [u8; 4],
}

fn mix(a: f32, b: f32, t: f64) -> f32 {
    ((1. - t) * f64::from(a) + t * f64::from(b)) as f32
}

fn mix_color(a: [u8; 4], b: [u8; 4], t: f64) -> [u8; 4] {
    std::array::from_fn(|i| mix(a[i].into(), b[i].into(), t).round() as u8)
}

fn clip_centerline([a, b]: [Endpoint; 2]) -> Option<[Endpoint; 2]> {
    let (mut lo, mut hi): (f64, f64) = (0., 1.);
    for axis in 0..3 {
        for sign in [-1., 1.] {
            let distance = |p: Endpoint| f64::from(p.xyzw[3]) + sign * f64::from(p.xyzw[axis]);
            let (x, y) = (distance(a), distance(b));
            if x < 0. && y < 0. {
                return None;
            }
            if x < 0. {
                lo = lo.max(x / (x - y));
            } else if y < 0. {
                hi = hi.min(x / (x - y));
            }
        }
    }
    if lo >= hi {
        return None;
    }
    Some([lo, hi].map(|t| Endpoint {
        xyzw: std::array::from_fn(|i| mix(a.xyzw[i], b.xyzw[i], t)),
        uv: std::array::from_fn(|i| mix(a.uv[i], b.uv[i], t)),
        color: mix_color(a.color, b.color, t),
    }))
}

/// Normalized top-left clip rectangle, intersecting optional GL scissor with
/// the actual draw surface. GL scissor itself uses a bottom-left pixel origin.
#[derive(Clone, Copy)]
pub(super) struct PixelClip {
    limit: [[f32; 2]; 2],
}

impl PixelClip {
    pub(super) fn new((w, h): (f32, f32), scissor: Option<[i32; 4]>) -> Self {
        let Some([x, y, sw, sh]) = scissor else {
            return Self {
                limit: [[0., 1.]; 2],
            };
        };
        let norm = |value: i32, extent: f32| (value as f32 / extent).clamp(0., 1.);
        Self {
            limit: [
                [norm(x, w), norm(x.saturating_add(sw.max(0)), w)],
                [1. - norm(y.saturating_add(sh.max(0)), h), 1. - norm(y, h)],
            ],
        }
    }

    fn emit(self, quad: [Vertex; 4], out: &mut Vec<Vertex>) {
        if self.limit.into_iter().any(|[lo, hi]| lo >= hi) {
            return;
        }
        let inside = |v: &Vertex| {
            (0..2).all(|axis| (self.limit[axis][0]..=self.limit[axis][1]).contains(&v.pos[axis]))
        };
        if quad.iter().all(inside) {
            out.extend([0, 1, 2, 0, 2, 3].map(|i| quad[i].clone()));
            return;
        }
        let mut polygon = Vec::from(quad);
        let mut scratch = Vec::with_capacity(8);
        for (axis, [lo, hi]) in self.limit.into_iter().enumerate() {
            for (bound, sign) in [(lo, 1.), (hi, -1.)] {
                scratch.clear();
                let Some(mut a) = polygon.last() else { return };
                let distance = |v: &Vertex| f64::from(v.pos[axis] - bound) * sign;
                let mut d0 = distance(a);
                for b in &polygon {
                    let d1 = distance(b);
                    if (d0 < 0. && d1 > 0.) || (d0 > 0. && d1 < 0.) {
                        let t = d0 / (d0 - d1);
                        let mut v = Vertex {
                            pos: std::array::from_fn(|i| mix(a.pos[i], b.pos[i], t)),
                            uv: std::array::from_fn(|i| mix(a.uv[i], b.uv[i], t)),
                            color: mix_color(a.color, b.color, t),
                        };
                        v.pos[axis] = bound;
                        scratch.push(v);
                    }
                    if d1 >= 0. {
                        scratch.push(b.clone());
                    }
                    (a, d0) = (b, d1);
                }
                std::mem::swap(&mut polygon, &mut scratch);
            }
        }
        for i in 1..polygon.len().saturating_sub(1) {
            out.extend([0, i, i + 1].map(|j| polygon[j].clone()));
        }
    }
}

pub(super) fn push(
    endpoints: [Endpoint; 2],
    viewport: [f32; 4],
    (w, h): (f32, f32),
    clip: PixelClip,
    width: f32,
    out: &mut Vec<Vertex>,
    depths: Option<&mut Vec<[f32; 2]>>,
) -> Result<(), &'static str> {
    let Some(endpoints) = clip_centerline(endpoints) else {
        return Ok(());
    };
    let [wa, wb] = endpoints.map(|v| v.xyzw[3]);
    if wa <= 0.000001 || wb <= 0.000001 {
        return Ok(());
    }
    if depths.is_none() && (wa - wb).abs() > 1e-4 * wa.abs().max(wb.abs()).max(1.) {
        return Err("perspective interpolation is not supported");
    }
    let [a, b] = endpoints.map(
        |Endpoint {
             xyzw: [x, y, _, z],
             uv,
             color,
         }| Vertex {
            pos: super::draw::viewport_position([x / z, y / z], viewport, (w, h)),
            uv,
            color,
        },
    );
    let dx = (b.pos[0] - a.pos[0]) * w;
    let dy = (b.pos[1] - a.pos[1]) * h;
    if dx == 0. && dy == 0. {
        return Ok(());
    }
    let (axis, half) = if dx.abs() >= dy.abs() {
        (1, width / (2. * h))
    } else {
        (0, width / (2. * w))
    };
    let offset = |mut v: Vertex, sign| {
        v.pos[axis] += half * sign;
        v
    };
    let start = out.len();
    let origin = a.pos;
    let delta = b.pos[1 - axis] - origin[1 - axis];
    clip.emit(
        [
            offset(a.clone(), -1.),
            offset(b.clone(), -1.),
            offset(b, 1.),
            offset(a, 1.),
        ],
        out,
    );
    if let Some(depths) = depths {
        // The major axis is unchanged by line expansion, including clipped quads.
        let [za, zb] = [endpoints[0].xyzw[2] / wa, endpoints[1].xyzw[2] / wb];
        for v in &out[start..] {
            let t = ((v.pos[1 - axis] - origin[1 - axis]) / delta).clamp(0., 1.);
            depths.push([za + (zb - za) * t, (1. - t) / wa + t / wb]);
        }
    }
    Ok(())
}

#[test]
fn projected_edges_keep_depth_and_reciprocal_w_after_expansion() {
    let edge = |xyzw| Endpoint {
        xyzw,
        uv: [0.; 2],
        color: [255; 4],
    };
    let mut vertices = Vec::new();
    let mut depths = Vec::new();
    push(
        [edge([-0.5, 0., 0., 1.]), edge([1., 0., 1., 2.])],
        [0., 0., 16., 16.],
        (16., 16.),
        PixelClip::new((16., 16.), None),
        1.,
        &mut vertices,
        Some(&mut depths),
    )
    .unwrap();
    assert_eq!(vertices.len(), 6);
    assert_eq!(vertices.len(), depths.len());
    for (v, d) in vertices.iter().zip(depths) {
        assert_eq!(d, if v.pos[0] < 0.5 { [0., 1.] } else { [0.5, 0.5] });
    }
}
