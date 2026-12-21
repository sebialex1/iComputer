//! Depth-tested vertex-color surfaces for projected room and glass meshes.
use super::{Arc, Context, Draw, Texture};
use rayon::prelude::*;
use wineglass_graphics::scene::Vertex;

#[derive(Debug, Default, Clone)]
pub(super) struct Depth {
    pixels: Vec<f32>,
    stencil: Vec<u8>,
    stencil_clear: u8,
    size: [usize; 2],
    draw: Option<usize>,
    work: usize,
    levels: Vec<(std::sync::Weak<Texture>, Vec<Texture>)>,
}

impl Depth {
    pub(super) fn sample(
        &self,
        ctx: &Context,
        environment: Option<&Texture>,
        mut uv: [f32; 2],
    ) -> [u8; 3] {
        // GLES render textures have the opposite row order to the window.
        let tex = if let Some(texture) = environment {
            uv[1] = 1. - uv[1];
            texture
        } else {
            let Some(tex) = self
                .draw
                .and_then(|i| ctx.back.get(i))
                .and_then(|d| d.texture.as_ref())
            else {
                return [0; 3];
            };
            tex.as_ref()
        };
        let [w, h] = tex.size;
        let x = (uv[0].clamp(0., 1.) * (w - 1) as f32) as usize;
        let y = (uv[1].clamp(0., 1.) * (h - 1) as f32) as usize;
        std::array::from_fn(|k| tex.rgba[4 * (y * w + x) + k])
    }
    pub(super) fn clear_stencil(&mut self, value: u8) {
        self.stencil.clear();
        self.stencil_clear = value;
    }
    pub(super) fn reset(&mut self) {
        self.draw = None;
        self.work = 0;
        self.pixels.clear();
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Pass {
    Opaque,
    Glass,
    Tint,
    Body,
    Metal,
    Sprite,
    Ball,
    Reflection,
    SpriteReflection,
    Shadow,
    Highlight,
    Basic,
    ShadowedRoom,
    Depth,
    BlurMask,
}

// Match the clear gradient and solid surfaces in the SDR target. Preserve
// color ratios when an HDR sky endpoint is brighter than display white.
pub(super) fn display_fog(mut colors: [[f32; 4]; 2]) -> [[f32; 4]; 2] {
    for color in &mut colors {
        let peak = color[0].max(color[1]).max(color[2]);
        if peak > 1. && color[..3].iter().all(|v| *v >= 0.) {
            for c in &mut color[..3] {
                *c /= peak;
            }
        }
    }
    colors
}

pub(super) fn background(colors: [[f32; 4]; 2]) -> Vec<Vertex> {
    let [lo, hi] = display_fog(colors);
    let mut stops = vec![0., 1.];
    for k in 0..3 {
        for edge in [0., 1.] {
            let y = (edge - hi[k]) / (lo[k] - hi[k]);
            if y > 0. && y < 1. {
                stops.push(y);
            }
        }
    }
    stops.sort_by(f32::total_cmp);
    stops.dedup();
    let v = |x, y: f32| Vertex {
        pos: [x, y],
        uv: [0.; 2],
        color: std::array::from_fn(|k| {
            if k == 3 {
                255
            } else {
                ((hi[k] + y * (lo[k] - hi[k])) * 255.).round() as u8
            }
        }),
    };
    stops
        .windows(2)
        .flat_map(|ys| {
            let (a, b) = (ys[0], ys[1]);
            [v(0., b), v(1., b), v(1., a), v(0., b), v(1., a), v(0., a)]
        })
        .collect()
}

// Weak identity prevents stale levels when a texture name is reused or updated.
fn mip_chain(tex: &Texture) -> Vec<Texture> {
    let mut levels = Vec::new();
    loop {
        let src = levels.last().unwrap_or(tex);
        let [w, h] = src.size;
        if w < 2 || h < 2 || w % 2 != 0 || h % 2 != 0 || w * h > 4_194_304 {
            break;
        }
        let mut rgba = Vec::with_capacity(w * h);
        for y in (0..h).step_by(2) {
            for x in (0..w).step_by(2) {
                for k in 0..4 {
                    let i = 4 * (y * w + x) + k;
                    let p = &src.rgba;
                    rgba.push(
                        ((p[i] as u16
                            + p[i + 4] as u16
                            + p[i + 4 * w] as u16
                            + p[i + 4 * w + 4] as u16
                            + 2)
                            / 4) as u8,
                    );
                }
            }
        }
        levels.push(Texture {
            size: [w / 2, h / 2],
            rgba,
        });
    }
    levels
}

#[derive(Clone, Copy)]
struct Stencil {
    func: [u32; 3],
    ops: [u32; 3],
}

impl Stencil {
    #[inline]
    fn test(self, cell: &mut u8, depth_pass: bool) -> bool {
        let [func, reference, mask] = self.func;
        let reference = (reference as i32).clamp(0, 255) as u8;
        let a = reference & mask as u8;
        let b = *cell & mask as u8;
        let pass = match func {
            0x200 => false,
            0x201 => a < b,
            0x202 => a == b,
            0x203 => a <= b,
            0x204 => a > b,
            0x205 => a != b,
            0x206 => a >= b,
            _ => true,
        };
        let op = self.ops[if !pass {
            0
        } else if !depth_pass {
            1
        } else {
            2
        }];
        *cell = match op {
            0 => 0,
            0x1e01 => reference,
            0x1e02 => cell.saturating_add(1),
            0x1e03 => cell.saturating_sub(1),
            0x150a => !*cell,
            0x8507 => cell.wrapping_add(1),
            0x8508 => cell.wrapping_sub(1),
            _ => *cell,
        };
        pass
    }
}

pub(super) fn render(
    ctx: &mut Context,
    vertices: &[Vertex],
    size: [usize; 2],
    depths: &[[f32; 2]],
    tex: Option<&Arc<Texture>>,
    pass: Pass,
    fog: Option<[[f32; 4]; 2]>,
    range: [f32; 2],
) -> bool {
    let [w, h] = size;
    if vertices.is_empty() || w == 0 || h == 0 || w.saturating_mul(h) > 2_000_000 {
        return false;
    }
    let fog = fog.map(display_fog);
    let stencil = ctx.caps.contains(&0xb90).then_some(Stencil {
        func: ctx.stencil_func,
        ops: ctx.stencil_op.unwrap_or([0x1e00; 3]),
    });
    let compare = if (stencil.is_some()
        || matches!(pass, Pass::Reflection | Pass::SpriteReflection))
        && !ctx.caps.contains(&0xb71)
    {
        0x207
    } else {
        ctx.depth_func
    };
    let cull = ctx.caps.contains(&0x0b44).then_some(ctx.cull_face);
    let write = ctx.depth_mask.unwrap_or(true)
        && (stencil.is_none() || ctx.caps.contains(&0xb71))
        && !matches!(
            pass,
            Pass::Shadow
                | Pass::Highlight
                | Pass::Reflection
                | Pass::Sprite
                | Pass::Ball
                | Pass::SpriteReflection
        );
    let Ok(target) = ctx.offscreen_target() else {
        return false;
    };
    let bottom_up = target.is_some();
    let raster = |state: &mut Depth, rgba: &mut [u8]| {
        rasterize(
            state, rgba, size, vertices, depths, tex, pass, fog, range, compare, cull, write,
            bottom_up, stencil,
        )
    };
    if let Some(target) = target {
        return target.with_depth(tex, raster);
    }
    let state = &mut ctx.depth;
    if state.size != size || state.pixels.is_empty() {
        state.reset();
        state.size = size;
    }
    let slot = if let Some(i) = state.draw.filter(|&i| i + 1 == ctx.back.len()) {
        i
    } else {
        let v = |x, y| Vertex {
            pos: [x, y],
            uv: [x, y],
            color: [255; 4],
        };
        let i = ctx.back.len();
        if i >= 128 {
            return false;
        }
        ctx.back.push(Draw {
            resident: None,
            vertices: vec![
                v(0., 0.),
                v(1., 0.),
                v(1., 1.),
                v(0., 0.),
                v(1., 1.),
                v(0., 1.),
            ],
            additive: false,
            sampler: None,
            texture: Some(Arc::new(Texture {
                size,
                rgba: vec![0; 4 * w * h],
            })),
        });
        state.draw = Some(i);
        i
    };
    let rgba = &mut Arc::make_mut(ctx.back[slot].texture.as_mut().unwrap()).rgba;
    raster(state, rgba)
}

// Tighten long triangle rows before the fragment loop. Retain the original
// edge tests and a conservative margin for subpixel and floating point error.
#[inline]
fn span(xs: std::ops::Range<usize>, y: f32, points: [[f32; 2]; 3]) -> std::ops::Range<usize> {
    if xs.len() < 48 {
        return xs;
    }
    let mut lo = f32::INFINITY;
    let mut hi = f32::NEG_INFINITY;
    for i in 0..3 {
        let a = points[i];
        let b = points[(i + 1) % 3];
        let dy = b[1] - a[1];
        if dy.abs() < 0.01 {
            if (a[1] - y).abs() < 0.02 {
                return xs;
            }
            continue;
        }
        let t = (y - a[1]) / dy;
        if (-0.0001..=1.0001).contains(&t) {
            let x = a[0] + t * (b[0] - a[0]);
            lo = lo.min(x);
            hi = hi.max(x);
        }
    }
    if lo > hi {
        return xs;
    }
    xs.start.max((lo - 1.) as usize)..xs.end.min((hi + 2.) as usize)
}

fn rasterize(
    state: &mut Depth,
    rgba: &mut [u8],
    size: [usize; 2],
    vertices: &[Vertex],
    depths: &[[f32; 2]],
    tex: Option<&Arc<Texture>>,
    pass: Pass,
    fog: Option<[[f32; 4]; 2]>,
    range: [f32; 2],
    compare: u32,
    cull: Option<u32>,
    write: bool,
    bottom_up: bool,
    stencil: Option<Stencil>,
) -> bool {
    let [w, h] = size;
    let translucent = matches!(
        pass,
        Pass::Glass
            | Pass::Tint
            | Pass::Shadow
            | Pass::Highlight
            | Pass::Reflection
            | Pass::Sprite
            | Pass::Ball
            | Pass::SpriteReflection
    );
    static TIMINGS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let start = TIMINGS
        .get_or_init(|| std::env::var_os("WINEGLASS_FRAME_TIMES").is_some())
        .then(std::time::Instant::now);
    if state.size != size || state.pixels.is_empty() {
        state.size = size;
        state.pixels.resize(w * h, 1.);
    }
    let levels: &[Texture] = if let Some(tex) = tex {
        state.levels.retain(|(key, _)| key.strong_count() > 0);
        let id = Arc::downgrade(tex);
        let i = state
            .levels
            .iter()
            .position(|(key, _)| key.ptr_eq(&id))
            .unwrap_or_else(|| {
                if state.levels.len() >= 8 {
                    state.levels.remove(0);
                }
                state.levels.push((id, mip_chain(tex)));
                state.levels.len() - 1
            });
        &state.levels[i].1
    } else {
        &[]
    };
    if rgba.len() != w * h * 4 {
        return false;
    }
    let pos = |v: &Vertex| {
        [
            v.pos[0] * w as f32,
            (if bottom_up { 1. - v.pos[1] } else { v.pos[1] }) * h as f32,
        ]
    };
    // Bin triangles once. Each worker owns disjoint rows and retains submission order.
    let rows = h.div_ceil(16);
    let mut bins: [Vec<_>; 16] = Default::default();
    let mut work = 0;
    for (tri, d) in vertices.chunks_exact(3).zip(depths.chunks_exact(3)) {
        if !write
            && stencil.is_none()
            && matches!(
                pass,
                Pass::Reflection
                    | Pass::SpriteReflection
                    | Pass::Sprite
                    | Pass::Ball
                    | Pass::Shadow
                    | Pass::Highlight
            )
            && tri.iter().all(|v| v.color[3] == 0)
        {
            continue;
        }
        let [a, b, c] = [pos(&tri[0]), pos(&tri[1]), pos(&tri[2])];
        let bounds = |i: usize, n: usize| {
            (a[i].min(b[i]).min(c[i]).floor() as usize).min(n)
                ..(a[i].max(b[i]).max(c[i]).ceil() as usize).min(n)
        };
        let xs = bounds(0, w);
        let ys = bounds(1, h);
        let den = (b[1] - c[1]) * (a[0] - c[0]) + (c[0] - b[0]) * (a[1] - c[1]);
        // Texture rows run bottom-up. Keep winding consistent with the window.
        let facing = if bottom_up { -den } else { den };
        let culled = match cull {
            None => false,
            Some(0x0408) => true,
            Some(0x0404) => facing < 0.,
            Some(_) => facing > 0.,
        };
        if culled || den.abs() < 1e-5 {
            continue;
        }
        if xs.is_empty() || ys.is_empty() {
            continue;
        }
        work += xs.len() * ys.len();
        state.work += xs.len() * ys.len();
        if state.work > 32_000_000 {
            break;
        }
        let inv = 1. / den;
        let image = tex.map(|tex| {
            let du = tri[1].uv[0] - tri[0].uv[0];
            let dv = tri[1].uv[1] - tri[0].uv[1];
            let area =
                (du * (tri[2].uv[1] - tri[0].uv[1]) - dv * (tri[2].uv[0] - tri[0].uv[0])).abs();
            let footprint = area * (tex.size[0] * tex.size[1]) as f32 * inv.abs();
            let lod = (footprint.max(1.).to_bits() >> 23).saturating_sub(127) as usize / 2;
            if lod == 0 || levels.is_empty() {
                tex.as_ref()
            } else {
                &levels[lod.min(levels.len()) - 1]
            }
        });
        for bin in &mut bins[ys.start / rows..=(ys.end - 1) / rows] {
            bin.push((tri, d, a, b, c, xs.clone(), ys.clone(), inv, image));
        }
    }
    let draw = |(band, ((pixels, rgba), mask)): (usize, ((&mut [f32], &mut [u8]), &mut [u8]))| {
        let y0 = band * rows;
        for &(tri, d, a, b, c, ref xs, ref ys, inv, tex) in &bins[band] {
            for y in ys.start.max(y0)..ys.end.min(y0 + rows) {
                let vertical = (y as f32 + 0.5) / h as f32;
                let vertical = if bottom_up { 1. - vertical } else { vertical };
                let sky: [f32; 3] = std::array::from_fn(|k| {
                    fog.map_or(0., |[lo, hi]| lo[k] * vertical + hi[k] * (1. - vertical))
                });
                let dy = y as f32 + 0.5 - c[1];
                for x in span(xs.clone(), y as f32 + 0.5, [a, b, c]) {
                    let dx = x as f32 + 0.5 - c[0];
                    let u = ((b[1] - c[1]) * dx + (c[0] - b[0]) * dy) * inv;
                    let v = ((c[1] - a[1]) * dx + (a[0] - c[0]) * dy) * inv;
                    let t = 1. - u - v;
                    if u < -0.00001 || v < -0.00001 || t < -0.00001 {
                        continue;
                    }
                    let z = u * d[0][0] + v * d[1][0] + t * d[2][0];
                    let i = (y - y0) * w + x;
                    // Decals sit on top of the receiving surface.
                    let z = if matches!(pass, Pass::Shadow | Pass::Highlight) {
                        z - 0.0001
                    } else {
                        z
                    };
                    let old = pixels[i];
                    let passes = match compare {
                        0x200 => false,
                        0x202 => z == old,
                        0x203 => z <= old,
                        0x204 => z > old,
                        0x205 => z != old,
                        0x206 => z >= old,
                        0x207 => true,
                        _ => z < old,
                    };
                    if let Some(stencil) = stencil {
                        if !stencil.test(&mut mask[i], passes) {
                            continue;
                        }
                    }
                    if !passes {
                        continue;
                    }
                    if write {
                        pixels[i] = z;
                    }
                    if pass == Pass::BlurMask
                        && tri[0].color[3] | tri[1].color[3] | tri[2].color[3] == 0
                    {
                        rgba[4 * i + 3] = 0;
                        continue;
                    }
                    if pass == Pass::Depth {
                        continue;
                    }
                    let inv_w = u * d[0][1] + v * d[1][1] + t * d[2][1];
                    let distance = 1. / inv_w.max(1e-6);
                    if matches!(pass, Pass::Opaque | Pass::ShadowedRoom | Pass::Basic)
                        && fog.is_some()
                        && (distance - 0.4 - range[0]) * range[1] >= 1.
                    {
                        let dst = &mut rgba[4 * i..4 * i + 4];
                        for k in 0..3 {
                            dst[k] = (sky[k] * 255. + 0.5) as u8;
                        }
                        dst[3] = 255;
                        continue;
                    }
                    let u = u * d[0][1] * distance;
                    let v = v * d[1][1] * distance;
                    let t = 1. - u - v;
                    if pass == Pass::BlurMask {
                        rgba[4 * i + 3] = (u * tri[0].color[3] as f32
                            + v * tri[1].color[3] as f32
                            + t * tri[2].color[3] as f32
                            + 0.5) as u8;
                        continue;
                    }
                    let pixel = tex.map(|image| {
                        let xy = |k: usize| {
                            let s = u * tri[0].uv[k] + v * tri[1].uv[k] + t * tri[2].uv[k];
                            (((s - s.floor()) * image.size[k] as f32) as usize)
                                .min(image.size[k] - 1)
                        };
                        &image.rgba[4 * (xy(1) * image.size[0] + xy(0))..]
                    });
                    let lane = |k: usize| {
                        u * tri[0].color[k] as f32
                            + v * tri[1].color[k] as f32
                            + t * tri[2].color[k] as f32
                    };
                    // The common room shader writes all four channels. Avoid
                    // evaluating decal coverage and blending for opaque pixels.
                    if matches!(pass, Pass::Opaque | Pass::ShadowedRoom | Pass::Basic) {
                        if let Some(p) = pixel {
                            let haze = if fog.is_some() {
                                ((distance - 0.4 - range[0]) * range[1]).clamp(0., 1.)
                            } else {
                                0.
                            };
                            let a = lane(3) / 255.;
                            let light = match pass {
                                Pass::ShadowedRoom => 1. - (1. - a) * (1. - a),
                                Pass::Basic => a,
                                _ => (a + 0.3).min(1.),
                            };
                            let gain = 2. * light * (1. - haze) / 255.;
                            let dst = &mut rgba[4 * i..4 * i + 4];
                            for k in 0..3 {
                                dst[k] = (lane(k) * gain * p[k] as f32 + 255. * sky[k] * haze + 0.5)
                                    as u8;
                            }
                            dst[3] = 255;
                            continue;
                        }
                    }
                    let shade = if tex.is_none() {
                        1.
                    } else {
                        match pass {
                            Pass::ShadowedRoom => {
                                let shadow = 1. - lane(3) / 255.;
                                2. * (1. - shadow * shadow)
                            }
                            Pass::Basic => 2. * lane(3) / 255.,
                            Pass::Body => 2.,
                            Pass::Opaque => 2. * (lane(3) / 255. + 0.3).min(1.),
                            _ => 1.,
                        }
                    };
                    let haze = if fog.is_some()
                        || matches!(pass, Pass::Sprite | Pass::Ball | Pass::SpriteReflection)
                    {
                        ((distance - 0.4 - range[0]) * range[1]).clamp(0., 1.)
                    } else {
                        0.
                    };
                    let coverage = || pixel.map_or(1., |p| p[3] as f32 / 255.);
                    let alpha = match pass {
                        Pass::Shadow => {
                            coverage() * lane(3) / 255.
                                * (1. - ((distance - 5.4) * 0.1).clamp(0., 1.))
                        }
                        Pass::Highlight => coverage() * lane(3) / 255.,
                        Pass::Sprite | Pass::Ball | Pass::SpriteReflection => {
                            coverage() * lane(3) / 255. * (1. - haze)
                        }
                        Pass::Glass | Pass::Tint | Pass::Reflection => lane(3) / 255.,
                        _ => 1.,
                    };
                    if alpha <= 0. {
                        continue;
                    }
                    let keep = (1. - alpha) * rgba[4 * i + 3] as f32 / 255.;
                    let opacity = alpha + keep;
                    for k in 0..3 {
                        let light = match pass {
                            Pass::Glass => lane(k) * pixel.map_or(1., |p| 0.3 + p[0] as f32 / 255.),
                            // The mask encodes reflection strength and white highlight.
                            Pass::Ball => pixel
                                .map_or(lane(k), |p| lane(k) * p[0] as f32 / 255. + p[1] as f32),
                            Pass::Shadow => 0.,
                            Pass::Highlight => 255.,
                            Pass::Metal | Pass::Tint => lane(k),
                            _ => lane(k) * shade * pixel.map_or(1., |p| p[k] as f32 / 255.),
                        };
                        let value =
                            if matches!(pass, Pass::Sprite | Pass::Ball | Pass::SpriteReflection) {
                                light
                            } else {
                                light * (1. - haze) + 255. * sky[k] * haze
                            };
                        let dst = &mut rgba[4 * i + k];
                        *dst = if translucent {
                            ((value * alpha + *dst as f32 * keep) / opacity + 0.5) as u8
                        } else {
                            (value + 0.5) as u8
                        };
                    }
                    rgba[4 * i + 3] = (opacity * 255. + 0.5) as u8;
                }
            }
        }
    };
    if stencil.is_some() {
        state.stencil.resize(w * h, state.stencil_clear);
    }
    let mut chunks = state.stencil.chunks_mut(w * rows);
    let masks: [&mut [u8]; 16] = std::array::from_fn(|_| chunks.next().unwrap_or_default());
    let pixels = &mut state.pixels;
    if work > 24_000 {
        pixels
            .par_chunks_mut(w * rows)
            .zip(rgba.par_chunks_mut(4 * w * rows))
            .zip(masks.into_par_iter())
            .enumerate()
            .for_each(draw);
    } else {
        pixels
            .chunks_mut(w * rows)
            .zip(rgba.chunks_mut(4 * w * rows))
            .zip(masks)
            .enumerate()
            .for_each(draw);
    }
    if let Some(start) = start {
        eprintln!(
            "[depth] us={} work={}",
            start.elapsed().as_micros(),
            state.work
        );
    }
    true
}

#[test]
fn closer_face_wins_in_both_submission_orders() {
    for order in [[0.2, 0.8], [0.8, 0.2]] {
        let mut ctx = Context::default();
        for z in order {
            let tri = [[0., 0.], [1., 0.], [0., 1.]].map(|pos| Vertex {
                pos,
                uv: [z, 0.],
                color: [if z < 0.5 { 255 } else { 0 }, 0, 0, 255],
            });
            assert!(render(
                &mut ctx,
                &tri,
                [4, 4],
                &[[z, 1.]; 3],
                None,
                Pass::Opaque,
                None,
                [5., 0.05]
            ));
        }
        let tex = ctx.back[0].texture.as_ref().unwrap();
        assert_eq!(&tex.rgba[..4], &[255, 0, 0, 255]);
        assert_eq!(tex.rgba[63], 0);
    }
}

#[test]
fn texture_and_distance_fog_share_the_same_depth_test() {
    let source = Arc::new(Texture {
        size: [2, 1],
        rgba: vec![255, 0, 0, 255, 0, 160, 40, 255],
    });
    let mut ctx = Context::default();
    let tri = [[0., 0.], [1., 0.], [0., 1.]].map(|pos| Vertex {
        pos,
        uv: [0.75, 0.5],
        color: [128, 128, 128, 255],
    });
    for (inv_w, expected) in [(0.01, [0, 0, 255, 255]), (1., [0, 161, 40, 255])] {
        let d = [[1. - inv_w, inv_w]; 3];
        assert!(render(
            &mut ctx,
            &tri,
            [8, 8],
            &d,
            Some(&source),
            Pass::Opaque,
            Some([[0., 0., 1., 1.]; 2]),
            [5., 0.05]
        ));
        let tex = ctx.back[0].texture.as_ref().unwrap();
        assert_eq!(&tex.rgba[..4], &expected);
    }
}

#[test]
fn distant_tiles_average_texels_and_fog_clips_after_interpolation() {
    let source = Texture {
        size: [2, 2],
        rgba: vec![
            0, 0, 0, 255, 255, 255, 255, 255, 255, 255, 255, 255, 0, 0, 0, 255,
        ],
    };
    let levels = mip_chain(&source);
    assert_eq!(levels[0].rgba, [128, 128, 128, 255]);
    let sky = background([[1., 1., 1., 1.], [-1., -1., -1., 1.]]);
    assert!(sky
        .iter()
        .any(|v| v.pos[1] == 0.5 && v.color == [0, 0, 0, 255]));
}

#[test]
fn reflections_consume_only_visible_floor_stencil() {
    let mut ctx = Context::default();
    let draw = |ctx: &mut Context, scale, color, pass, z| {
        let tri = [[0., 0.], [scale, 0.], [0., scale]].map(|pos| Vertex {
            pos,
            uv: [0.; 2],
            color,
        });
        assert!(render(
            ctx,
            &tri,
            [8, 8],
            &[[z, 1.]; 3],
            None,
            pass,
            None,
            [0.; 2]
        ));
    };
    ctx.caps.insert(0xb71);
    draw(&mut ctx, 0.5, [255, 0, 0, 255], Pass::Opaque, 0.25);
    ctx.caps.insert(0xb90);
    ctx.depth_mask = Some(false);
    ctx.stencil_func = [0x207, 1, 1];
    ctx.stencil_op = Some([0x1e00, 0x1e00, 0x1e01]);
    draw(&mut ctx, 1., [0; 4], Pass::Depth, 0.5);
    assert_eq!(&ctx.depth.stencil[..8], &[0, 0, 0, 0, 1, 1, 1, 1]);
    assert_eq!(ctx.depth.pixels[5], 1.);
    ctx.caps.remove(&0xb71);
    ctx.stencil_func = [0x202, 1, 1];
    ctx.stencil_op = Some([0x1e00, 0x1e00, 0]);
    draw(&mut ctx, 2., [0, 255, 0, 255], Pass::Reflection, 0.75);
    draw(&mut ctx, 2., [0, 0, 255, 255], Pass::Reflection, 0.75);
    let rgba = &ctx.back[0].texture.as_ref().unwrap().rgba;
    assert_eq!(&rgba[..4], &[255, 0, 0, 255]);
    assert_eq!(&rgba[20..24], &[0, 255, 0, 255]);
    assert_eq!(&rgba[252..], &[0; 4]);
    assert!(ctx.depth.stencil.iter().all(|&x| x == 0));
}

#[test]
fn glass_respects_depth_and_backface_culling() {
    let mut ctx = Context::default();
    let mut tri = [[0., 0.], [0., 1.], [1., 0.]].map(|pos| Vertex {
        pos,
        uv: [0.; 2],
        color: [255, 0, 0, 128],
    });
    ctx.caps.insert(0x0b44);
    let mut draw = |t: &[Vertex], pass, z| {
        assert!(render(
            &mut ctx,
            t,
            [8, 8],
            &[[z, 1.]; 3],
            None,
            pass,
            None,
            [0.; 2]
        ));
        ctx.back[0].texture.as_ref().unwrap().rgba[3]
    };
    assert_eq!(draw(&tri, Pass::Depth, 0.5), 0);
    assert_eq!(draw(&tri, Pass::Glass, 0.8), 0);
    tri.swap(1, 2);
    assert_eq!(draw(&tri, Pass::Glass, 0.2), 0);
    tri.swap(1, 2);
    assert_eq!(draw(&tri, Pass::Glass, 0.2), 128);
}

#[test]
fn decals_apply_texture_alpha_and_leave_depth_unchanged() {
    let mut ctx = Context::default();
    let tri = [[0., 0.], [1., 0.], [0., 1.]].map(|pos| Vertex {
        pos,
        uv: [0.; 2],
        color: [255; 4],
    });
    let mask = Arc::new(Texture {
        size: [1, 1],
        rgba: vec![0, 0, 0, 128],
    });
    let depth = [[0.4, 1.]; 3];
    assert!(render(
        &mut ctx,
        &tri,
        [8, 8],
        &depth,
        None,
        Pass::Opaque,
        None,
        [0.; 2]
    ));
    assert!(render(
        &mut ctx,
        &tri,
        [8, 8],
        &depth,
        Some(&mask),
        Pass::Shadow,
        None,
        [0.; 2]
    ));
    let tex = ctx.back[0].texture.as_ref().unwrap();
    assert_eq!(tex.rgba[..4], [127, 127, 127, 255]);
    assert!((ctx.depth.pixels[0] - 0.4).abs() < 0.00001);
}

#[test]
fn ball_mask_is_depth_tested_and_fades_without_writing_depth() {
    let source = Arc::new(Texture {
        size: [1, 1],
        rgba: vec![128, 40, 0, 255],
    });
    let mut ctx = Context::default();
    let tri = [[0., 0.], [1., 0.], [0., 1.]].map(|pos| Vertex {
        pos,
        uv: [0.; 2],
        color: [100, 100, 100, 255],
    });
    for (pass, z, inv_w, expected) in [
        (Pass::Depth, 0.5, 1., [0; 4]),
        (Pass::Ball, 0.6, 1., [0; 4]),
        (Pass::Ball, 0.4, 0.01, [0; 4]),
        (Pass::Ball, 0.4, 1., [90, 90, 90, 255]),
    ] {
        assert!(render(
            &mut ctx,
            &tri,
            [8, 8],
            &[[z, inv_w]; 3],
            Some(&source),
            pass,
            None,
            [5., 0.05]
        ));
        assert_eq!(&ctx.back[0].texture.as_ref().unwrap().rgba[..4], &expected);
        assert_eq!(ctx.depth.pixels[0], 0.5);
    }
}
