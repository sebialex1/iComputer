//! Color rasterization for checked level-zero RGB(A) framebuffer textures.
//! Share the retained renderer's validated affine vertices; pixels written here
//! remain ordinary GLES texture data (v=0 is the bottom row for these targets).
use wineglass_graphics::scene::{Texture, Vertex};

const OP: u32 = 0x502;
const OOM: u32 = 0x505;
const MAX_PIXEL_TESTS: usize = 16 * 1024 * 1024;
type DrawError = (u32, &'static str);

#[derive(Clone, Copy, Debug)]
pub(super) struct ShockLine {
    pub time: f32,
    pub edges: [f32; 4],
    pub waves: f32,
    pub strength: [f32; 2],
    pub center: f32,
    pub max_distance: f32,
    pub axis_y: bool,
    pub dual: bool,
    pub reverse: bool,
    pub scale_inv: [f32; 2],
    pub aspect: f32,
    pub aspect_inv: f32,
}

impl ShockLine {
    pub(super) fn identity() -> Self {
        Self {
            time: 0.,
            edges: [0., 1., 0., 1.],
            waves: 0.,
            strength: [0.; 2],
            center: 0.,
            max_distance: 0.,
            axis_y: false,
            dual: false,
            reverse: false,
            scale_inv: [1.; 2],
            aspect: 1.,
            aspect_inv: 1.,
        }
    }

    fn offset(self, coord: f32) -> [f32; 2] {
        let axis = usize::from(self.axis_y);
        let mut d = (coord * self.scale_inv[axis] - self.center)
            * if self.axis_y { self.aspect } else { 1. };
        let falloff = (1. - d.abs() * self.max_distance).clamp(0., 1.);
        if self.dual {
            d = d.abs();
        }
        if self.reverse {
            d = 1. - d;
        }
        let smooth = |lo: f32, hi: f32| {
            let t = ((d - lo) / (hi - lo)).clamp(0., 1.);
            t * t * (3. - 2. * t)
        };
        let [a, b, c, e] = self.edges;
        let band = (smooth(a, b) - smooth(c, e)).clamp(0., 1.);
        let wave = falloff * band * (d * self.waves - self.time).sin();
        [
            wave * self.strength[0],
            wave * self.strength[1] * self.aspect_inv,
        ]
    }

    fn map(self, uv: [f32; 2]) -> [f32; 2] {
        let [dx, dy] = self.offset(uv[usize::from(self.axis_y)]);
        [uv[0] + dx, uv[1] + dy]
    }
}

#[derive(Clone, Copy)]
pub(super) struct Sampler<'a> {
    pub texture: &'a Texture,
    pub wrap: [u32; 2],
    pub min: u32,
    pub mag: u32,
    pub shock_line: Option<ShockLine>,
    pub chromatic: [f32; 2],
    pub invert_color: [f32; 3],
}

fn apply_invert_color(mut color: [f32; 4], invert: [f32; 3]) -> [f32; 4] {
    for (channel, strength) in color[..3].iter_mut().zip(invert) {
        let v = *channel;
        *channel = v * (1. - strength) + (1. - v) * strength;
    }
    color
}

impl Sampler<'_> {
    fn filter(self, texels_per_pixel: f32) -> Result<u32, DrawError> {
        if self
            .wrap
            .into_iter()
            .any(|w| !matches!(w, 0x812f | 0x2901 | 0x8370))
        {
            return Err((OP, "offscreen texture wrap mode is unsupported"));
        }
        let filter = if texels_per_pixel > 1. {
            self.min
        } else {
            self.mag
        };
        match filter {
            0x2600 | 0x2601 => Ok(filter),
            _ => Err((
                OP,
                "offscreen texture filtering requires unsupported mipmaps",
            )),
        }
    }

    fn sample(self, uv: [f32; 2], filter: u32) -> [f32; 4] {
        let uv = self.shock_line.map_or(uv, |wave| wave.map(uv));
        self.sample_channels(uv, filter)
    }

    fn sample_channels(self, uv: [f32; 2], filter: u32) -> [f32; 4] {
        let color = self.sample_chromatic(uv, filter);
        if self.invert_color == [0.; 3] {
            color
        } else {
            apply_invert_color(color, self.invert_color)
        }
    }

    fn sample_chromatic(self, uv: [f32; 2], filter: u32) -> [f32; 4] {
        let center = self.raw_sample(uv, filter);
        let [u, v] = self.chromatic;
        if u == 0. && v == 0. {
            return center;
        }
        let red = self.raw_sample([uv[0] + u, uv[1] + v], filter);
        let blue = self.raw_sample([uv[0] - u, uv[1] - v], filter);
        [
            red[0],
            center[1],
            blue[2],
            red[3].max(center[3]).max(blue[3]),
        ]
    }

    /// Retained egui draws have a single sampled texture. Evaluate the proven
    /// shader at level-zero texel centers, keeping the resulting image local to
    /// this draw (the guest texture itself is not modified). The native sampler
    /// can interpolate this image when drawable and source resolutions differ.
    pub(super) fn bake_retained(self) -> Result<Texture, DrawError> {
        let [w, h] = self.texture.size;
        let pixels = w
            .checked_mul(h)
            .filter(|n| *n <= 4 * 1024 * 1024)
            .ok_or((OOM, "screen effect texture exceeds bake budget"))?;
        if pixels == 0 || self.texture.rgba.len() != pixels * 4 {
            return Err((OP, "invalid screen-effect texture backing"));
        }
        let filter = self.filter(1.)?;
        // Pure RGB inversion is affine and is evaluated at texel centers.
        // Skip redundant resampling in the software fallback; copy alpha.
        if self.shock_line.is_none() && self.chromatic == [0.; 2] && self.invert_color != [0.; 3] {
            let mut out = self.texture.clone();
            for pixel in out.rgba.chunks_exact_mut(4) {
                for (channel, strength) in pixel[..3].iter_mut().zip(self.invert_color) {
                    let v = f32::from(*channel);
                    *channel = (v * (1. - strength) + (255. - v) * strength).round() as u8;
                }
            }
            return Ok(out);
        }
        let axis = self.shock_line.map(|wave| usize::from(wave.axis_y));
        // Shock-line phase depends on just one UV axis: one sin per row or
        // column, not per pixel. The chromatic taps share the same displacement.
        let offsets = self.shock_line.map(|wave| {
            let n = if wave.axis_y { h } else { w };
            (0..n)
                .map(|i| wave.offset((i as f32 + 0.5) / n as f32))
                .collect::<Vec<_>>()
        });
        let mut rgba = Vec::with_capacity(pixels * 4);
        if self.invert_color == [0.; 3]
            && self.wrap == [0x812f; 2]
            && filter == 0x2601
            && axis != Some(0)
        {
            // Fixed Y coordinates and a common fractional X shift per row/tap.
            // Work directly in source texels to avoid three general sampler calls.
            let [du, dv] = self.chromatic;
            let source = &self.texture.rgba;
            for y in 0..h {
                let [dx, dy] = offsets.as_ref().map_or([0.; 2], |v| v[y]);
                let row = |u: f32, v: f32| {
                    let shift = u * w as f32;
                    let shift_floor = shift.floor();
                    let sy = (y as f32 + v * h as f32).clamp(0., (h - 1) as f32);
                    let j = sy as usize;
                    (
                        shift_floor as i32,
                        shift - shift_floor,
                        j * w * 4,
                        (j + 1).min(h - 1) * w * 4,
                        sy - j as f32,
                    )
                };
                let mid = row(dx, dy);
                let plus = row(dx + du, dy + dv);
                let minus = row(dx - du, dy - dv);
                let sample =
                    |x: usize, (shift, a, r0, r1, b): (i32, f32, usize, usize, f32), c: usize| {
                        let raw = x as i32 + shift;
                        let x0 = raw.clamp(0, w as i32 - 1) as usize * 4 + c;
                        let x1 = (raw + 1).clamp(0, w as i32 - 1) as usize * 4 + c;
                        let top =
                            f32::from(source[r0 + x0]) * (1. - a) + f32::from(source[r0 + x1]) * a;
                        let bot =
                            f32::from(source[r1 + x0]) * (1. - a) + f32::from(source[r1 + x1]) * a;
                        top * (1. - b) + bot * b
                    };
                let byte = |v: f32| (v + 0.5) as u8;
                for x in 0..w {
                    rgba.extend([
                        byte(sample(x, plus, 0)),
                        byte(sample(x, mid, 1)),
                        byte(sample(x, minus, 2)),
                        byte(
                            sample(x, plus, 3)
                                .max(sample(x, mid, 3))
                                .max(sample(x, minus, 3)),
                        ),
                    ]);
                }
            }
            return Ok(Texture { size: [w, h], rgba });
        }

        for y in 0..h {
            for x in 0..w {
                let [dx, dy] = match (&offsets, axis) {
                    (Some(v), Some(0)) => v[x],
                    (Some(v), Some(1)) => v[y],
                    _ => [0.; 2],
                };
                let uv = [
                    (x as f32 + 0.5) / w as f32 + dx,
                    (y as f32 + 0.5) / h as f32 + dy,
                ];
                rgba.extend(
                    self.sample_channels(uv, filter)
                        .map(|f| (f.clamp(0., 1.) * 255.).round() as u8),
                );
            }
        }
        Ok(Texture { size: [w, h], rgba })
    }

    fn raw_sample(self, uv: [f32; 2], filter: u32) -> [f32; 4] {
        let coords: [f32; 2] = std::array::from_fn(|i| {
            let v = match self.wrap[i] {
                0x812f => uv[i].clamp(0., 1.),
                0x8370 => uv[i].rem_euclid(2.),
                _ => uv[i].rem_euclid(1.),
            };
            v * self.texture.size[i] as f32
        });
        let texel = |x: i32, y: i32| {
            let [x, y] = std::array::from_fn(|i| {
                let v = [x, y][i];
                let axis = self.texture.size[i] as i32;
                match self.wrap[i] {
                    0x812f => v.clamp(0, axis - 1) as usize,
                    0x8370 => {
                        let j = v.rem_euclid(axis * 2);
                        j.min(axis * 2 - 1 - j) as usize
                    }
                    _ => v.rem_euclid(axis) as usize,
                }
            });
            let i = (y * self.texture.size[0] + x) * 4;
            std::array::from_fn(|c| f32::from(self.texture.rgba[i + c]) / 255.)
        };
        if filter == 0x2600 {
            return texel(coords[0].floor() as i32, coords[1].floor() as i32);
        }
        let [x, y] = coords.map(|v| v - 0.5);
        let [i, j] = [x.floor() as i32, y.floor() as i32];
        let [a, b] = [x - i as f32, y - j as f32];
        let p: [[f32; 4]; 4] = [
            texel(i, j),
            texel(i + 1, j),
            texel(i, j + 1),
            texel(i + 1, j + 1),
        ];
        std::array::from_fn(|c| {
            (p[0][c] * (1. - a) + p[1][c] * a) * (1. - b) + (p[2][c] * (1. - a) + p[3][c] * a) * b
        })
    }
}

fn clipped(size: [usize; 2], scissor: Option<[i32; 4]>) -> ([usize; 2], [usize; 2]) {
    let Some([x, y, w, h]) = scissor else {
        return ([0; 2], size);
    };
    let [tw, th] = size.map(|n| n as i32);
    let hi_y = y.saturating_add(h.max(0)).clamp(0, th);
    (
        [x.clamp(0, tw) as usize, (th - hi_y) as usize],
        [
            x.saturating_add(w.max(0)).clamp(0, tw) as usize,
            (th - y.clamp(0, th)) as usize,
        ],
    )
}

pub(super) fn clear(
    texture: &mut Texture,
    opaque: bool,
    mut rgba: [u8; 4],
    scissor: Option<[i32; 4]>,
) {
    if opaque {
        rgba[3] = 255;
    }
    let [w, h] = texture.size;
    let (lo, hi) = clipped(texture.size, scissor);
    for y in lo[1]..hi[1] {
        let row = (h - 1 - y) * w;
        for px in texture.rgba[(row + lo[0]) * 4..(row + hi[0]) * 4].chunks_exact_mut(4) {
            px.copy_from_slice(&rgba);
        }
    }
}

type Point = [f32; 2];
fn edge(a: Point, b: Point, p: Point) -> f32 {
    (b[0] - a[0]) * (p[1] - a[1]) - (b[1] - a[1]) * (p[0] - a[0])
}

fn top_left(a: Point, b: Point) -> bool {
    b[1] < a[1] || (a[1] == b[1] && b[0] > a[0])
}

fn valid_factor(factor: u32) -> bool {
    matches!(factor, 0 | 1 | 0x300..=0x308)
}

fn factor(f: u32, i: usize, src: [f32; 4], dst: [f32; 4]) -> f32 {
    match f {
        0 => 0.,
        1 => 1.,
        0x300 => src[i],
        0x301 => 1. - src[i],
        0x302 => src[3],
        0x303 => 1. - src[3],
        0x304 => dst[3],
        0x305 => 1. - dst[3],
        0x306 => dst[i],
        0x307 => 1. - dst[i],
        0x308 if i == 3 => 1.,
        0x308 => src[3].min(1. - dst[3]),
        _ => unreachable!("blend factors are prevalidated"),
    }
}

struct Triangle<'a> {
    verts: [&'a Vertex; 3],
    pos: [Point; 3],
    area: f32,
    lo: [usize; 2],
    hi: [usize; 2],
    filter: u32,
}

fn prepare<'a>(
    size: [usize; 2],
    vertices: &'a [Vertex],
    sampler: Option<Sampler<'_>>,
    blend: Option<(u32, u32)>,
    scissor: Option<[i32; 4]>,
    cull: bool,
) -> Result<Vec<Triangle<'a>>, DrawError> {
    if blend.is_some_and(|(s, d)| !valid_factor(s) || !valid_factor(d)) {
        return Err((OP, "offscreen blend function is unsupported"));
    }
    let [w, h] = size;
    let (clip_lo, clip_hi) = clipped(size, scissor);
    let mut budget = 0;
    let mut triangles = Vec::new();
    for verts in vertices.chunks_exact(3) {
        let mut verts = [&verts[0], &verts[1], &verts[2]];
        let mut pos = verts.map(|v| [v.pos[0] * w as f32, v.pos[1] * h as f32]);
        let mut area = edge(pos[0], pos[1], pos[2]);
        if area == 0. || (cull && area > 0.) {
            continue;
        }
        if area < 0. {
            pos.swap(1, 2);
            verts.swap(1, 2);
            area = -area;
        }
        let lo = std::array::from_fn(|i| {
            let x = pos.iter().map(|p| p[i]).fold(f32::INFINITY, f32::min);
            (x.floor() as usize).clamp(clip_lo[i], clip_hi[i])
        });
        let hi = std::array::from_fn(|i| {
            let x = pos.iter().map(|p| p[i]).fold(f32::NEG_INFINITY, f32::max);
            (x.ceil() as usize).clamp(clip_lo[i], clip_hi[i])
        });
        if lo[0] == hi[0] || lo[1] == hi[1] {
            continue;
        }
        budget += (hi[0] - lo[0]) * (hi[1] - lo[1]);
        if budget > MAX_PIXEL_TESTS {
            return Err((OOM, "offscreen pixel work exceeds draw limit"));
        }
        let filter = if let Some(s) = sampler {
            let [p, q, r] = pos;
            let [u, v, t] = verts.map(|vertex| vertex.uv);
            let d: [[f32; 2]; 2] = std::array::from_fn(|i| {
                let du = (v[i] - u[i]) * s.texture.size[i] as f32;
                let dv = (t[i] - u[i]) * s.texture.size[i] as f32;
                [
                    (du * (r[1] - p[1]) - dv * (q[1] - p[1])) / area,
                    (dv * (q[0] - p[0]) - du * (r[0] - p[0])) / area,
                ]
            });
            s.filter(d[0][0].hypot(d[1][0]).max(d[0][1].hypot(d[1][1])))?
        } else {
            0
        };
        triangles.push(Triangle {
            verts,
            pos,
            area,
            lo,
            hi,
            filter,
        });
    }

    Ok(triangles)
}

pub(super) fn validated_gpu_vertices(
    size: [usize; 2],
    vertices: &[Vertex],
    sampler: Option<Sampler<'_>>,
    blend: Option<(u32, u32)>,
    scissor: Option<[i32; 4]>,
    cull: bool,
) -> Result<Option<(Vec<Vertex>, bool)>, DrawError> {
    let list = prepare(size, vertices, sampler, blend, scissor, cull)?;
    let required = list.first().map_or(0x2601, |t| t.filter);
    if list.iter().any(|t| t.filter != required) {
        return Ok(None);
    }
    Ok(Some((
        list.into_iter()
            .flat_map(|t| t.verts.map(|v| v.clone()))
            .collect(),
        required == 0x2601,
    )))
}

pub(super) fn render(
    target: &mut Texture,
    opaque: bool,
    vertices: &[Vertex],
    sampler: Option<Sampler<'_>>,
    blend: Option<(u32, u32)>,
    scissor: Option<[i32; 4]>,
    cull: bool,
) -> Result<bool, DrawError> {
    let [w, h] = target.size;
    let (clip_lo, clip_hi) = clipped(target.size, scissor);
    let triangles = prepare(target.size, vertices, sampler, blend, scissor, cull)?;
    if let Some(s) = sampler {
        if try_full_blit(target, opaque, &triangles, s, blend, clip_lo, clip_hi) {
            return Ok(true);
        }
    }

    for Triangle {
        verts,
        pos: [a, b, c],
        area,
        lo,
        hi,
        filter,
    } in triangles
    {
        let shared_edges = [top_left(b, c), top_left(c, a), top_left(a, b)];
        let uv = verts.map(|v| v.uv);
        let colors = verts.map(|v| v.color.map(|x| f32::from(x) / 255.));
        for y in lo[1]..hi[1] {
            for x in lo[0]..hi[0] {
                let p = [x as f32 + 0.5, y as f32 + 0.5];
                let weights = [edge(b, c, p), edge(c, a, p), edge(a, b, p)];
                if weights
                    .iter()
                    .zip(shared_edges)
                    .any(|(&n, inclusive)| n < 0. || (n == 0. && !inclusive))
                {
                    continue;
                }
                let l = weights.map(|n| n / area);
                let mut rgba = std::array::from_fn(|i| {
                    l[0] * colors[0][i] + l[1] * colors[1][i] + l[2] * colors[2][i]
                });
                if let Some(s) = sampler {
                    let p = std::array::from_fn(|i| {
                        l[0] * uv[0][i] + l[1] * uv[1][i] + l[2] * uv[2][i]
                    });
                    let value = s.sample(p, filter);
                    for i in 0..4 {
                        rgba[i] *= value[i];
                    }
                }
                let i = ((h - 1 - y) * w + x) * 4;
                let dst = &mut target.rgba[i..i + 4];
                if let Some((s, d)) = blend {
                    let old = std::array::from_fn(|i| f32::from(dst[i]) / 255.);
                    rgba = std::array::from_fn(|i| {
                        rgba[i] * factor(s, i, rgba, old) + old[i] * factor(d, i, rgba, old)
                    });
                }
                for i in 0..4 {
                    dst[i] = (rgba[i].clamp(0., 1.) * 255.).round() as u8;
                }
                if opaque {
                    dst[3] = 255;
                }
            }
        }
    }
    Ok(false)
}

/// Specialize only a pair of white screen-aligned triangles spanning the
/// whole target, with matching unrotated/clamped texture coordinates.
fn try_full_blit(
    target: &mut Texture,
    opaque: bool,
    triangles: &[Triangle<'_>],
    sampler: Sampler<'_>,
    blend: Option<(u32, u32)>,
    lo: [usize; 2],
    hi: [usize; 2],
) -> bool {
    let [a, b] = triangles else { return false };
    if sampler.shock_line.is_some()
        || sampler.chromatic != [0.; 2]
        || sampler.invert_color != [0.; 3]
        || sampler.wrap != [0x812f; 2]
        || !matches!(blend, None | Some((1, 0) | (1, 0x303) | (0x302, 0x303)))
    {
        return false;
    }
    let [w, h] = target.size;
    let [sw, sh] = sampler.texture.size;
    if w == 0
        || h == 0
        || sw == 0
        || sh == 0
        || !a.verts.iter().chain(&b.verts).all(|v| v.color == [255; 4])
    {
        return false;
    }
    let id = |[x, y]: Point| -> Option<u8> {
        let x = if x == 0. {
            0
        } else if x == 1. {
            1
        } else {
            return None;
        };
        let y = if y == 0. {
            0
        } else if y == 1. {
            2
        } else {
            return None;
        };
        Some(x + y)
    };
    let ids = |t: &Triangle<'_>| -> Option<u8> {
        let [ix, iy, iz] = [
            id(t.verts[0].pos)?,
            id(t.verts[1].pos)?,
            id(t.verts[2].pos)?,
        ];
        Some((1 << ix) | (1 << iy) | (1 << iz))
    };
    let (Some(a_ids), Some(b_ids)) = (ids(a), ids(b)) else {
        return false;
    };
    if !matches!((a_ids, b_ids), (11, 13) | (13, 11) | (7, 14) | (14, 7)) {
        return false;
    }
    let v0 = a.verts[0];
    let flip = [v0.pos[0] != v0.uv[0], v0.pos[1] != v0.uv[1]];
    if !a
        .verts
        .iter()
        .chain(&b.verts)
        .all(|v| v.uv == std::array::from_fn(|i| if flip[i] { 1. - v.pos[i] } else { v.pos[i] }))
    {
        return false;
    }
    // A one-to-one blit samples texel centers. Row copies preserve bytes
    // and avoid four bilinear reads and conversions per destination pixel.
    if [w, h] == [sw, sh] && !flip[0] && matches!(blend, None | Some((1, 0))) {
        for y in lo[1]..hi[1] {
            let from = if flip[1] { h - 1 - y } else { y };
            let row = |y: usize| 4 * (y * w + lo[0])..4 * (y * w + hi[0]);
            let out = &mut target.rgba[row(h - 1 - y)];
            out.copy_from_slice(&sampler.texture.rgba[row(from)]);
            if opaque {
                for byte in out.iter_mut().skip(3).step_by(4) {
                    *byte = 255;
                }
            }
        }
        return true;
    }
    if a.filter != 0x2601 || b.filter != 0x2601 {
        return false;
    }
    let axis = |index: usize, n: usize, size: usize, flip: bool| {
        let uv = (index as f32 + 0.5) / n as f32;
        let f = (if flip { 1. - uv } else { uv }) * size as f32 - 0.5;
        let i = f.floor() as i32;
        let c = |x: i32| x.clamp(0, size as i32 - 1) as usize;
        (c(i), c(i + 1), f - i as f32)
    };
    let columns = (lo[0]..hi[0])
        .map(|x| axis(x, w, sw, flip[0]))
        .collect::<Vec<_>>();
    let texture = &sampler.texture.rgba;
    for y in lo[1]..hi[1] {
        let (r0, r1, wy) = axis(y, h, sh, flip[1]);
        let r0 = &texture[r0 * sw * 4..(r0 + 1) * sw * 4];
        let r1 = &texture[r1 * sw * 4..(r1 + 1) * sw * 4];
        let row = (h - 1 - y) * w;
        let out = &mut target.rgba[(row + lo[0]) * 4..(row + hi[0]) * 4];
        for (px, &(x0, x1, wx)) in out.chunks_exact_mut(4).zip(&columns) {
            let rgba = |r: &[u8], x| {
                let v: [u8; 4] = r[x * 4..x * 4 + 4].try_into().unwrap();
                v.map(|c| f32::from(c) / 255.)
            };
            let [p00, p10, p01, p11] = [rgba(r0, x0), rgba(r0, x1), rgba(r1, x0), rgba(r1, x1)];
            let src: [f32; 4] = std::array::from_fn(|i| {
                (p00[i] * (1. - wx) + p10[i] * wx) * (1. - wy)
                    + (p01[i] * (1. - wx) + p11[i] * wx) * wy
            });
            let mul = if blend == Some((0x302, 0x303)) {
                src[3]
            } else {
                1.
            };
            let add = if matches!(blend, Some((1, 0x303) | (0x302, 0x303))) {
                1. - src[3]
            } else {
                0.
            };
            for i in 0..4 {
                px[i] = if opaque && i == 3 {
                    255
                } else {
                    ((src[i] * mul + f32::from(px[i]) / 255. * add).clamp(0., 1.) * 255.).round()
                        as u8
                };
            }
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn retained_pure_invert_fast_path_preserves_alpha_and_sampling() {
        let source = Texture {
            size: [3, 2],
            rgba: (0..24).map(|i| (i * 17 + 3) as u8).collect(),
        };
        for filter in [0x2600, 0x2601] {
            let s = Sampler {
                texture: &source,
                wrap: [0x812f, 0x8370],
                min: filter,
                mag: filter,
                shock_line: None,
                chromatic: [0.; 2],
                invert_color: [1. / 6., 1. / 12., 1. / 12.],
            };
            let out = s.bake_retained().unwrap();
            for y in 0..2 {
                for x in 0..3 {
                    let at = [(x as f32 + 0.5) / 3., (y as f32 + 0.5) / 2.];
                    let expect = s.sample(at, filter).map(|v| (v * 255.).round() as u8);
                    let offset = (y * 3 + x) * 4;
                    assert!(out.rgba[offset..offset + 3]
                        .iter()
                        .zip(expect[..3].iter())
                        .all(|(&a, &b)| a.abs_diff(b) <= 1));
                    assert_eq!(out.rgba[offset + 3], source.rgba[offset + 3]);
                }
            }
        }
    }

    #[test]
    fn invert_color_applies_per_channel_without_changing_alpha() {
        let color = [0.2, 0.3, 0.8, 0.375];
        let got = apply_invert_color(color, [0.25, 1.0, 0.5]);
        for (a, b) in got.into_iter().zip([0.35_f32, 0.7, 0.5, 0.375]) {
            assert!((a - b).abs() < 1e-6, "{a} != {b}");
        }
        assert_eq!(apply_invert_color(color, [0.; 3]), color);
    }

    #[test]
    fn nearest_identity_blit_preserves_scissor_and_row_order() {
        let source = Texture {
            size: [3, 2],
            rgba: (0..24).collect(),
        };
        let sampler = Sampler {
            texture: &source,
            wrap: [0x812f; 2],
            min: 0x2600,
            mag: 0x2600,
            shock_line: None,
            chromatic: [0.; 2],
            invert_color: [0.; 3],
        };
        for flip in [false, true] {
            let quad =
                [[0., 0.], [1., 0.], [1., 1.], [0., 0.], [1., 1.], [0., 1.]].map(|pos| Vertex {
                    pos,
                    uv: [pos[0], if flip { 1. - pos[1] } else { pos[1] }],
                    color: [255; 4],
                });
            let mut reference = Texture {
                size: [3, 2],
                rgba: vec![0; 24],
            };
            let mut fast = reference.clone();
            for tri in quad.chunks_exact(3) {
                render(
                    &mut reference,
                    false,
                    tri,
                    Some(sampler),
                    None,
                    Some([1, 0, 2, 2]),
                    false,
                )
                .unwrap();
            }
            render(
                &mut fast,
                false,
                &quad,
                Some(sampler),
                None,
                Some([1, 0, 2, 2]),
                false,
            )
            .unwrap();
            assert_eq!(fast.rgba, reference.rgba);
        }
    }

    #[test]
    fn full_linear_quad_matches_reference_triangles_with_scissor_and_blend() {
        let source = Texture {
            size: [17, 13],
            rgba: (0..17 * 13 * 4).map(|i| (i * 37 + i / 7) as u8).collect(),
        };
        let sampler = Sampler {
            texture: &source,
            wrap: [0x812f; 2],
            min: 0x2601,
            mag: 0x2601,
            shock_line: None,
            chromatic: [0.; 2],
            invert_color: [0.; 3],
        };
        let diags = [
            [[0., 0.], [1., 0.], [1., 1.], [0., 0.], [1., 1.], [0., 1.]],
            [[0., 0.], [1., 0.], [0., 1.], [1., 0.], [1., 1.], [0., 1.]],
        ];
        for (case, pos) in diags.into_iter().enumerate() {
            for mode in 0..14 {
                let flip: [bool; 2] = [mode & 1 != 0, mode & 2 != 0];
                let quad = pos.map(|pos: [f32; 2]| Vertex {
                    pos,
                    uv: std::array::from_fn(|i| if flip[i] { 1. - pos[i] } else { pos[i] }),
                    color: if mode == 12 {
                        [210, 230, 202, 255]
                    } else {
                        [255; 4]
                    },
                });
                let opaque = mode & 8 != 0;
                let scissor = (mode & 4 != 0).then_some([5, 12, 240, 143]);
                let cull = mode == 13;
                let blend = match mode & 3 {
                    0 => Some((0x302, 0x303)),
                    1 => Some((1, 0x303)),
                    2 => None,
                    _ => Some((0x306, 0x307)),
                };
                let mut reference = Texture {
                    size: [283, 179],
                    rgba: [51, 61, 71, 255].repeat(283 * 179),
                };
                let mut fast = reference.clone();
                for tri in quad.chunks_exact(3) {
                    render(
                        &mut reference,
                        opaque,
                        tri,
                        Some(sampler),
                        blend,
                        scissor,
                        cull,
                    )
                    .unwrap();
                }
                render(
                    &mut fast,
                    opaque,
                    &quad,
                    Some(sampler),
                    blend,
                    scissor,
                    cull,
                )
                .unwrap();
                let maximum = fast
                    .rgba
                    .iter()
                    .zip(&reference.rgba)
                    .map(|(&a, &b)| a.abs_diff(b))
                    .max()
                    .unwrap();
                let tolerance = if cull || mode & 3 == 3 || mode == 12 {
                    0
                } else {
                    1
                };
                assert!(
                    maximum <= tolerance,
                    "diagonal {case}, mode {mode}: max channel delta {maximum}"
                );
            }
        }
    }

    #[test]
    fn full_quad_blit_does_not_skip_sampled_effects() {
        let source = Texture {
            size: [17, 13],
            rgba: (0..17 * 13 * 4).map(|i| (i * 37 + i / 7) as u8).collect(),
        };
        let sampler = Sampler {
            texture: &source,
            wrap: [0x812f; 2],
            min: 0x2601,
            mag: 0x2601,
            shock_line: None,
            chromatic: [0.; 2],
            invert_color: [0.; 3],
        };
        let quad = [[0., 0.], [1., 0.], [1., 1.], [0., 0.], [1., 1.], [0., 1.]].map(|pos| Vertex {
            pos,
            uv: pos,
            color: [255; 4],
        });
        let mut baseline = Texture {
            size: [34, 26],
            rgba: vec![0; 34 * 26 * 4],
        };
        let mut effect = baseline.clone();
        assert!(render(
            &mut baseline,
            false,
            &quad,
            Some(sampler),
            None,
            None,
            false
        )
        .unwrap());
        for active in [
            Sampler {
                chromatic: [0.1, 0.],
                invert_color: [0.; 3],
                ..sampler
            },
            Sampler {
                shock_line: Some(ShockLine {
                    time: 4.1,
                    edges: [0., 0.2, 0.8, 1.],
                    waves: 45.,
                    strength: [0.2, -0.15],
                    center: 0.25,
                    max_distance: 1.,
                    axis_y: true,
                    dual: false,
                    reverse: false,
                    scale_inv: [1., 1.],
                    aspect: 2.,
                    aspect_inv: 0.5,
                }),
                ..sampler
            },
        ] {
            assert!(!render(&mut effect, false, &quad, Some(active), None, None, false).unwrap());
            assert_ne!(baseline.rgba, effect.rgba);
        }
    }

    #[test]
    fn retained_linear_fast_path_matches_direct_combined_effect() {
        let [w, h] = [17, 7];
        let texture = Texture {
            size: [w, h],
            rgba: (0..w * h * 4).map(|i| (i * 37) as u8).collect(),
        };
        let sampler = Sampler {
            texture: &texture,
            wrap: [0x812F; 2],
            min: 0x2601,
            mag: 0x2601,
            shock_line: Some(ShockLine {
                time: 4.1,
                edges: [0., 0.2, 0.8, 1.],
                waves: 45.,
                strength: [0.2, -0.15],
                center: 0.25,
                max_distance: 1.,
                axis_y: true,
                dual: false,
                reverse: false,
                scale_inv: [1., 1.],
                aspect: 2.,
                aspect_inv: 0.5,
            }),
            chromatic: [0.237, -0.177],
            invert_color: [0.; 3],
        };
        let baked = sampler.bake_retained().unwrap();
        for y in 0..h {
            for x in 0..w {
                let uv = [(x as f32 + 0.5) / w as f32, (y as f32 + 0.5) / h as f32];
                let expected = sampler.sample(uv, 0x2601).map(|v| (v * 255.).round() as u8);
                let px = &baked.rgba[(y * w + x) * 4..][..4];
                assert!(
                    expected.iter().zip(px).all(|(&a, &b)| a.abs_diff(b) <= 1),
                    "sample ({x}, {y}) expected {expected:?}, got {px:?}"
                );
            }
        }
    }

    #[test]
    fn retained_chromatic_effect_samples_distinct_channels() {
        let t = Texture {
            size: [3, 1],
            rgba: vec![9, 20, 30, 40, 50, 60, 70, 80, 90, 100, 110, 120],
        };
        let sampler = Sampler {
            texture: &t,
            wrap: [0x812F; 2],
            min: 0x2600,
            mag: 0x2600,
            shock_line: None,
            chromatic: [1. / 3., 0.],
            invert_color: [0.; 3],
        };
        let baked = sampler.bake_retained().unwrap();
        assert_eq!(&baked.rgba[4..8], &[90, 60, 30, 120]);
        assert_eq!(&t.rgba[4..8], &[50, 60, 70, 80]);
    }

    #[test]
    fn scissored_rgb_clear_writes_only_lower_left_and_retains_opaque_alpha() {
        let mut t = Texture {
            size: [3, 2],
            rgba: vec![111; 24],
        };
        clear(&mut t, true, [5, 6, 7, 8], Some([-1, 0, 3, 1]));
        assert_eq!(&t.rgba[..8], &[5, 6, 7, 255, 5, 6, 7, 255]);
        assert!(t.rgba[8..].iter().all(|&x| x == 111));
    }

    #[test]
    fn real_texture_pixels_filter_and_the_two_triangles_blend_only_once() {
        let t = Texture {
            size: [2, 1],
            rgba: vec![255, 0, 0, 128, 0, 0, 255, 128],
        };
        let s = Sampler {
            texture: &t,
            wrap: [0x812f, 0x812f],
            min: 0x2601,
            mag: 0x2601,
            shock_line: None,
            chromatic: [0.; 2],
            invert_color: [0.; 3],
        };
        assert_eq!(s.sample([0.75, 0.5], 0x2600)[..3], [0., 0., 1.]);
        assert_eq!(s.sample([0.5, 0.5], 0x2601)[..3], [0.5, 0., 0.5]);
        let v = |pos| Vertex {
            pos,
            uv: [0.75, 0.5],
            color: [255; 4],
        };
        let corners = [[0., 0.], [1., 0.], [1., 1.], [0., 0.], [1., 1.], [0., 1.]];
        let mut target = Texture {
            size: [4, 4],
            rgba: vec![0; 64],
        };
        render(
            &mut target,
            true,
            &corners.map(v),
            Some(s),
            Some((0x302, 0x303)),
            None,
            false,
        )
        .unwrap();
        assert!(target.rgba.chunks_exact(4).all(|p| p == [0, 0, 128, 255]));
    }
}

#[test]
fn shock_line_displaces_sample_inside_band_only() {
    let wave = ShockLine {
        time: -std::f32::consts::FRAC_PI_2,
        edges: [0., 0.25, 0.75, 1.],
        waves: 0.,
        strength: [0.1, 0.2],
        center: 0.,
        max_distance: 0.,
        axis_y: false,
        dual: false,
        reverse: false,
        scale_inv: [1., 1.],
        aspect: 2.,
        aspect_inv: 0.5,
    };
    let p = wave.map([0.5, 0.25]);
    assert!((p[0] - 0.6).abs() < 1e-6 && (p[1] - 0.35).abs() < 1e-6);
    assert_eq!(wave.map([0., 0.25]), [0., 0.25]);
}
