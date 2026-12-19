//! Color rasterization for checked level-zero RGB(A) framebuffer textures.
//! Share the retained renderer's validated affine vertices; pixels written here
//! remain ordinary GLES texture data (v=0 is the bottom row for these targets).
use wineglass_graphics::scene::{Texture, Vertex};

const OP: u32 = 0x502;
const OOM: u32 = 0x505;
const MAX_PIXEL_TESTS: usize = 16 * 1024 * 1024;
type DrawError = (u32, &'static str);

#[derive(Clone, Copy)]
pub(super) struct Sampler<'a> {
    pub texture: &'a Texture,
    pub wrap: [u32; 2],
    pub min: u32,
    pub mag: u32,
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

pub(super) fn render(
    target: &mut Texture,
    opaque: bool,
    vertices: &[Vertex],
    sampler: Option<Sampler<'_>>,
    blend: Option<(u32, u32)>,
    scissor: Option<[i32; 4]>,
    cull: bool,
) -> Result<(), DrawError> {
    if blend.is_some_and(|(s, d)| !valid_factor(s) || !valid_factor(d)) {
        return Err((OP, "offscreen blend function is unsupported"));
    }
    let [w, h] = target.size;
    let (clip_lo, clip_hi) = clipped(target.size, scissor);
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
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
