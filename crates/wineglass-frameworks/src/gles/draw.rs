//! Decode checked guest geometry into retained affine mesh batches.
use super::*;
use wineglass_graphics::scene::{TextureFilter, TextureSampler, TextureWrap, Vertex};

const ENUM: u32 = 0x500;
const VALUE: u32 = 0x501;
const OP: u32 = 0x502;
const OOM: u32 = 0x505;
const MAX_INPUT: usize = 65_536;
const MAX_FRAME_VERTICES: usize = 1 << 20;
const MAX_FRAME_BATCHES: usize = 4096;

impl vertex_attributes::Attribute {
    fn fetch(&self, index: u64, mem: &GuestMemory) -> Result<[f32; 4], u32> {
        if !self.enabled {
            return Ok([0., 0., 0., 1.]);
        }
        let width = match self.kind {
            0x1400 | 0x1401 => 1,
            0x1402 | 0x1403 => 2,
            0x1406 | 0x140c => 4,
            _ => return Err(ENUM),
        };
        let bytes_count = self.size as usize * width;
        let stride = if self.stride == 0 {
            bytes_count as u64
        } else {
            u64::from(self.stride)
        };
        let offset = index
            .checked_mul(stride)
            .and_then(|n| self.offset.checked_add(n))
            .ok_or(OP)?;
        let decode = |data: &[u8]| {
            let mut out = [0., 0., 0., 1.];
            for (dst, bytes) in out.iter_mut().zip(data.chunks_exact(width)) {
                *dst = match self.kind {
                    0x1400 => {
                        let x = bytes[0] as i8 as f32;
                        if self.normalized {
                            (x / 127.).max(-1.)
                        } else {
                            x
                        }
                    }
                    0x1401 => {
                        let x = bytes[0] as f32;
                        if self.normalized {
                            x / 255.
                        } else {
                            x
                        }
                    }
                    0x1402 => {
                        let x = i16::from_le_bytes(bytes.try_into().unwrap()) as f32;
                        if self.normalized {
                            (x / 32767.).max(-1.)
                        } else {
                            x
                        }
                    }
                    0x1403 => {
                        let x = u16::from_le_bytes(bytes.try_into().unwrap()) as f32;
                        if self.normalized {
                            x / 65535.
                        } else {
                            x
                        }
                    }
                    0x1406 => f32::from_le_bytes(bytes.try_into().unwrap()),
                    0x140c => i32::from_le_bytes(bytes.try_into().unwrap()) as f32 / 65536.,
                    _ => return Err(ENUM),
                };
                if !dst.is_finite() {
                    return Err(OP);
                }
            }
            Ok(out)
        };
        match &self.buffer {
            Some(buffer) => buffer.with_range(offset, bytes_count, decode).ok_or(OP)?,
            None if self.offset != 0 => {
                decode(&mem.read_bytes(offset, bytes_count).map_err(|_| OP)?)
            }
            None => Err(OP),
        }
    }
}

fn indices(
    ctx: &Context,
    op: &str,
    args: [u64; 8],
    mem: &GuestMemory,
) -> Result<(u32, Vec<u64>), u32> {
    let [mode, a, b, ptr, ..] = args;
    let mode = mode as u32;
    if !matches!(mode, 1..=6) {
        return Err(ENUM);
    }
    let count =
        usize::try_from((if op == "glDrawArrays" { b } else { a }) as i32).map_err(|_| VALUE)?;
    if count > MAX_INPUT {
        return Err(OOM);
    }
    if op == "glDrawArrays" {
        let first = u64::try_from(a as i32).map_err(|_| VALUE)?;
        return Ok((mode, (first..first + count as u64).collect()));
    }
    let width = match b as u32 {
        0x1401 => 1,
        0x1403 => 2,
        _ => return Err(ENUM),
    };
    if count == 0 {
        return Ok((mode, Vec::new()));
    }
    let decode = |bytes: &[u8]| {
        bytes
            .chunks_exact(width)
            .map(|p| {
                if width == 1 {
                    u64::from(p[0])
                } else {
                    u64::from(u16::from_le_bytes(p.try_into().unwrap()))
                }
            })
            .collect()
    };
    let decoded = match &ctx.vaos.current().element {
        Some(buffer) => buffer.with_range(ptr, count * width, decode).ok_or(OP)?,
        None if ptr != 0 => decode(&mem.read_bytes(ptr, count * width).map_err(|_| OP)?),
        None => return Err(OP),
    };
    Ok((mode, decoded))
}

#[derive(Debug)]
struct DrawFailure {
    code: u32,
    reason: &'static str,
}

impl DrawFailure {
    fn new(code: u32, reason: &'static str) -> Self {
        Self { code, reason }
    }
}

pub(super) fn viewport_position(
    [x, y]: [f32; 2],
    [vx, vy, vw, vh]: [f32; 4],
    (width, height): (f32, f32),
) -> [f32; 2] {
    // GLES viewport coordinates have a bottom-left origin, while
    // the retained surface expects top-left normalized positions.
    let px = vx + (0.5 + x * 0.5) * vw;
    let py = vy + (0.5 + y * 0.5) * vh;
    [px / width, (height - py) / height]
}

// Clip in homogeneous coordinates before dividing by w. The retained
// renderer interpolates UVs affinely within each resulting triangle.
fn clipped_triangle(
    tri: [super::lines::Endpoint; 3],
    viewport: [f32; 4],
    size: (f32, f32),
) -> Vec<Vertex> {
    use super::lines::Endpoint;
    let mut polygon = tri.to_vec();
    for axis in 0..3 {
        for sign in [-1., 1.] {
            let distance = |v: &Endpoint| v.xyzw[3] + sign * v.xyzw[axis];
            if polygon.iter().all(|v| distance(v) >= 0.) {
                continue;
            }
            if polygon.iter().all(|v| distance(v) < 0.) {
                return Vec::new();
            }
            let mut out = Vec::with_capacity(polygon.len() + 1);
            let mut prev = *polygon.last().unwrap();
            for next in polygon {
                let (a, b) = (distance(&prev), distance(&next));
                if (a >= 0.) != (b >= 0.) {
                    let t = a / (a - b);
                    let mix = |x: f32, y: f32| x * (1. - t) + y * t;
                    out.push(Endpoint {
                        xyzw: std::array::from_fn(|i| mix(prev.xyzw[i], next.xyzw[i])),
                        uv: std::array::from_fn(|i| mix(prev.uv[i], next.uv[i])),
                        color: std::array::from_fn(|i| {
                            mix(prev.color[i] as f32, next.color[i] as f32).round() as u8
                        }),
                    });
                }
                if b >= 0. {
                    out.push(next);
                }
                prev = next;
            }
            polygon = out;
            if polygon.len() < 3 {
                return Vec::new();
            }
        }
    }
    let mut out = Vec::new();
    for i in 2..polygon.len() {
        let face = [polygon[0], polygon[i - 1], polygon[i]];
        if face.iter().any(|v| v.xyzw[3] <= 1e-6) {
            continue;
        }
        for v in face {
            let [x, y, _, w] = v.xyzw;
            let pos = viewport_position([x / w, y / w], viewport, size);
            if !pos.iter().all(|x| x.is_finite() && x.abs() <= 65536.) {
                return Vec::new();
            }
            out.push(Vertex {
                pos,
                uv: v.uv,
                color: v.color,
            });
        }
    }
    out
}

#[derive(Default)]
struct DrawLocalEndpointCache([Option<(u64, super::lines::Endpoint)>; 8]);

impl DrawLocalEndpointCache {
    #[inline]
    fn read(
        &mut self,
        index: u64,
        fetch: impl FnOnce(u64) -> Result<super::lines::Endpoint, DrawFailure>,
    ) -> Result<super::lines::Endpoint, DrawFailure> {
        let slot = &mut self.0[index as usize & 7];
        if let Some((key, endpoint)) = *slot {
            if key == index {
                return Ok(endpoint);
            }
        }
        let endpoint = fetch(index)?;
        *slot = Some((index, endpoint));
        Ok(endpoint)
    }
}

fn indexed_endpoint_cache_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var_os("WINEGLASS_EXPERIMENTAL_INDEXED_ENDPOINT_CACHE").as_deref()
            == Some(std::ffi::OsStr::new("1"))
    })
}

enum AffineTriangle {
    Plain([Vertex; 3]),
    Clipped(Vec<Vertex>),
    Outside,
}

// Every uncomplicated triangle uses three stack slots, not a short-lived
// heap allocation. Keep the validated clip endpoints for the uncommon
// homogeneous-clip branch rather than re-reading immutable guest attributes.
fn assemble_affine_triangle(
    indices: [u64; 3],
    mut fetch: impl FnMut(u64) -> Result<super::lines::Endpoint, DrawFailure>,
    viewport: [f32; 4],
    size: (f32, f32),
) -> Result<AffineTriangle, DrawFailure> {
    use super::lines::Endpoint;
    let mut batch = std::array::from_fn(|_| Vertex {
        pos: [0.; 2],
        uv: [0.; 2],
        color: [0; 4],
    });
    let mut endpoints = [Endpoint {
        xyzw: [0.; 4],
        uv: [0.; 2],
        color: [0; 4],
    }; 3];
    let mut first_w = None::<f32>;
    let mut z_clip = [0; 3];
    for (i, index) in indices.into_iter().enumerate() {
        let v = fetch(index)?;
        endpoints[i] = v;
        let Endpoint { xyzw, uv, color } = v;
        let [x, y, z, w] = xyzw;
        if w <= 0.000001 {
            return Err(DrawFailure::new(
                OP,
                "position transform produced invalid clip coordinates",
            ));
        }
        if first_w.is_some_and(|first| (first - w).abs() > 1e-4 * w.abs().max(1.0)) {
            return Err(DrawFailure::new(
                OP,
                "perspective interpolation is not supported",
            ));
        }
        first_w = Some(w);
        z_clip[i] = if z < -w {
            -1
        } else if z > w {
            1
        } else {
            0
        };
        let pos = viewport_position([x / w, y / w], viewport, size);
        if !pos.into_iter().all(f32::is_finite) || pos[0].abs().max(pos[1].abs()) > 65_536.0 {
            return Err(DrawFailure::new(
                OP,
                "viewport projection is outside retained mesh limits",
            ));
        }
        batch[i] = Vertex { pos, uv, color };
    }
    if z_clip.iter().all(|&z| z == 1) || z_clip.iter().all(|&z| z == -1) {
        Ok(AffineTriangle::Outside)
    } else if z_clip.iter().any(|&z| z != 0) {
        Ok(AffineTriangle::Clipped(clipped_triangle(
            endpoints, viewport, size,
        )))
    } else {
        Ok(AffineTriangle::Plain(batch))
    }
}

fn draw(
    ctx: &mut Context,
    op: &str,
    args: [u64; 8],
    screen: (f32, f32),
    mem: &GuestMemory,
) -> Result<(), DrawFailure> {
    let (mode, indices) = indices(ctx, op, args, mem).map_err(|code| {
        let reason = match code {
            ENUM => "unsupported primitive mode or index type",
            VALUE => "negative vertex start or count",
            OOM => "vertex input exceeds the draw limit",
            _ => "index bytes are not mapped or out of the element buffer",
        };
        DrawFailure::new(code, reason)
    })?;
    let line = mode <= 3;
    if indices.len() < if line { 2 } else { 3 } {
        return Ok(());
    }
    let target = ctx
        .offscreen_target()
        .map_err(|code| DrawFailure::new(code, "draw framebuffer is incomplete or unsupported"))?;
    let (width, height) = target.as_ref().map_or_else(
        || ctx.draw_pixel_extent(screen),
        |t| {
            let [w, h] = t.size();
            (w as f32, h as f32)
        },
    );
    if !width.is_finite() || !height.is_finite() || width <= 0. || height <= 0. {
        return Err(DrawFailure::new(OP, "invalid drawable size"));
    }
    let viewport = ctx.viewport.unwrap_or([0, 0, width as i32, height as i32]);
    if viewport[2] == 0 || viewport[3] == 0 {
        return Ok(());
    }
    if viewport[2] < 0 || viewport[3] < 0 {
        return Err(DrawFailure::new(OP, "negative viewport size"));
    }
    let viewport_pixels = viewport.map(|value| value as f32);
    let mesh = ctx.pipeline.mesh_for_draw().map_err(|reason| {
        ctx.pipeline
            .log_rejected_textured_draw(op, ctx.bound_framebuffer(), reason, |unit| {
                let id = ctx.texture_units.get(&unit).copied().unwrap_or(0);
                (
                    id,
                    ctx.framebuffers
                        .texture_dimensions(id)
                        .or_else(|| ctx.textures.get(&id).map(|p| p.size)),
                )
            });
        DrawFailure::new(OP, reason)
    })?;
    let mut resident_effect = false;
    let mut native_image = None;
    let mut native_sampler = None;
    let tex = if let Some((_, unit)) = mesh.texture {
        let id = ctx.texture_units.get(&unit).copied().unwrap_or(0);
        let baked = if target.is_none()
            && (mesh.shock_line.is_some()
                || mesh.chromatic != [0.; 2]
                || mesh.invert_color != [0.; 3])
            && retained_effect_sampler_matches(ctx, id)
        {
            let wave = mesh
                .shock_line
                .unwrap_or_else(super::offscreen::ShockLine::identity);
            let effect = wineglass_graphics::vulkan_rgba_batch::ResidentSampleEffect {
                edges: wave.edges,
                time: wave.time,
                waves: wave.waves,
                center: wave.center,
                max_distance: wave.max_distance,
                strength: wave.strength,
                chromatic: mesh.chromatic,
                invert_color: mesh.invert_color,
                aspect: wave.aspect,
                aspect_inv: wave.aspect_inv,
                scale_inv: wave.scale_inv,
                axis_y: wave.axis_y,
                dual: wave.dual,
                reverse: wave.reverse,
            };
            // This preview is for retained triangle effects. Textured lines
            // keep their original texture and blend handling.
            if !line {
                native_image = ctx
                    .framebuffers
                    .try_produce_resident_effect(id, &effect, wave);
            }
            if native_image.is_some() {
                None
            } else {
                ctx.framebuffers.try_bake_pending_effect(id, &effect)
            }
        } else {
            if target.is_none()
                && !line
                && mesh.shock_line.is_none()
                && mesh.chromatic == [0.; 2]
                && mesh.invert_color == [0.; 3]
            {
                native_image = ctx.framebuffers.try_produce_resident_plain(id);
                if native_image.is_some() {
                    native_sampler = retained_sampler(ctx, id);
                }
            }
            None
        };
        resident_effect = baked.is_some();
        if native_image.is_some() {
            None
        } else {
            Some((
                id,
                baked.or_else(|| ctx.texture(id)).ok_or_else(|| {
                    DrawFailure::new(OP, "sampler refers to an unpopulated texture unit")
                })?,
            ))
        }
    } else {
        None
    };
    let count = match mode {
        1 => indices.len() / 2,
        2 => indices.len(),
        3 => indices.len() - 1,
        4 => indices.len() / 3,
        _ => indices.len() - 2,
    };
    let max = count * if line { 6 } else { 3 };
    if max > MAX_FRAME_VERTICES
        || (target.is_none()
            && (ctx.back_vertices + max > MAX_FRAME_VERTICES
                || ctx.back.len() >= MAX_FRAME_BATCHES))
    {
        return Err(DrawFailure::new(
            OOM,
            "too many vertices or batches in the current frame",
        ));
    }
    let attrs = &ctx.vaos.current().attrs;
    let fetch_endpoint = |index| -> Result<super::lines::Endpoint, DrawFailure> {
        let position = mesh.layout.expand(
            attrs[mesh.position]
                .fetch(index, mem)
                .map_err(|c| DrawFailure::new(c, "could not read position attribute"))?,
        );
        let uv = if let Some((slot, _)) = mesh.texture {
            let [u, v, ..] = attrs[slot]
                .fetch(index, mem)
                .map_err(|c| DrawFailure::new(c, "could not read texture coordinate attribute"))?;
            [u, v]
        } else {
            [0.; 2]
        };
        let color = match mesh.color {
            pipeline::DrawColor::Attribute(slot) => attrs[slot]
                .fetch(index, mem)
                .map_err(|c| DrawFailure::new(c, "could not read color attribute"))?,
            pipeline::DrawColor::Solid(value) => value,
        };
        let xyzw = if let Some(matrix) = &mesh.matrix {
            std::array::from_fn(|r| (0..4).map(|c| matrix[c * 4 + r] * position[c]).sum())
        } else {
            position
        };
        if !xyzw.into_iter().all(f32::is_finite) {
            return Err(DrawFailure::new(
                OP,
                "position transform produced invalid clip coordinates",
            ));
        }
        let color = color.map(|x| (x.clamp(0., 1.) * 255.).round() as u8);
        Ok(super::lines::Endpoint { xyzw, uv, color })
    };
    // These are affine endpoints for this draw only. The source attributes and
    // transform are immutable up to route submission. No success/failure
    // result crosses a draw boundary or bypasses a first validation.
    let use_index_cache =
        !line && (op == "glDrawElements" || mode >= 5) && indexed_endpoint_cache_enabled();
    let mut cache = DrawLocalEndpointCache::default();
    let mut fetch = |index| {
        if use_index_cache {
            cache.read(index, &fetch_endpoint)
        } else {
            fetch_endpoint(index)
        }
    };
    let mut output = Vec::with_capacity(max);
    if line {
        let clip = super::lines::PixelClip::new((width, height), ctx.scissor_rect());
        let line_width = super::lines::raster_width(ctx.line_width.unwrap_or(1.));
        for i in 0..count {
            let pair = match mode {
                1 => [indices[i * 2], indices[i * 2 + 1]],
                2 => [indices[i], indices[(i + 1) % indices.len()]],
                _ => [indices[i], indices[i + 1]],
            };
            let edge = [fetch(pair[0])?, fetch(pair[1])?];
            super::lines::push(
                edge,
                viewport_pixels,
                (width, height),
                clip,
                line_width,
                &mut output,
            )
            .map_err(|why| DrawFailure::new(OP, why))?;
            if output.len()
                + (if target.is_none() {
                    ctx.back_vertices
                } else {
                    0
                })
                > MAX_FRAME_VERTICES
            {
                return Err(DrawFailure::new(
                    OOM,
                    "too many line vertices in the current frame",
                ));
            }
        }
    } else {
        for i in 0..count {
            let index = match mode {
                4 => [indices[i * 3], indices[i * 3 + 1], indices[i * 3 + 2]],
                5 if i % 2 != 0 => [indices[i + 1], indices[i], indices[i + 2]],
                5 => [indices[i], indices[i + 1], indices[i + 2]],
                _ => [indices[0], indices[i + 1], indices[i + 2]],
            };
            match assemble_affine_triangle(index, &mut fetch, viewport_pixels, (width, height))? {
                AffineTriangle::Outside => {}
                AffineTriangle::Plain(batch) => output.extend(batch),
                AffineTriangle::Clipped(clipped) => {
                    let retained = if target.is_none() {
                        ctx.back_vertices
                    } else {
                        0
                    };
                    if retained + output.len() + clipped.len() > MAX_FRAME_VERTICES {
                        return Err(DrawFailure::new(
                            OOM,
                            "clipping exceeded frame vertex budget",
                        ));
                    }
                    output.extend(clipped);
                }
            }
        }
    }
    let sampled_effect =
        mesh.shock_line.is_some() || mesh.chromatic != [0.; 2] || mesh.invert_color != [0.; 3];
    if sampled_effect && tex.is_none() && native_image.is_none() {
        return Err(DrawFailure::new(
            OP,
            "screen effect requires a bound texture",
        ));
    }
    if let Some(target) = target {
        let sampler = tex.as_ref().map(|(id, tex)| {
            let param =
                |name, default| ctx.parameters.get(&(*id, name)).copied().unwrap_or(default);
            super::offscreen::Sampler {
                texture: tex,
                wrap: [param(0x2802, 0x2901), param(0x2803, 0x2901)],
                min: param(0x2801, 0x2702),
                mag: param(0x2800, 0x2601),
                shock_line: mesh.shock_line,
                chromatic: mesh.chromatic,
                invert_color: mesh.invert_color,
            }
        });
        let blend = ctx.caps.contains(&0x0be2).then_some(match ctx.blend {
            (_, _) if !ctx.blend_set => (1, 0), // GLES source/dest defaults.
            pair => pair,
        });
        let started = super::draw_coverage_trace::cpu_start();
        let result = target
            .render(
                &output,
                tex.as_ref().map(|(_, p)| p),
                sampler,
                blend,
                ctx.scissor_rect(),
                !line && ctx.caps.contains(&0x0b44),
            )
            .map_err(|(code, reason)| DrawFailure::new(code, reason));
        if let Some(started) = started {
            let elapsed = started.elapsed();
            ctx.offscreen_cpu
                .get_or_insert_with(Default::default)
                .record_draw(
                    started,
                    elapsed,
                    target.size(),
                    output.len() / 3,
                    result.is_ok(),
                    result.as_ref().is_ok_and(|&fast_blit| fast_blit),
                );
        }
        if result.is_ok() {
            if mesh.invert_color != [0.; 3] {
                report_invert_color();
            }
            if sampled_effect {
                report_sampled_effect();
            }
            trace_large_draw(
                ctx,
                tex.as_ref(),
                viewport,
                (width, height),
                true,
                true,
                &output,
            );
        }
        return result.map(|_| ());
    }
    trace_large_draw(
        ctx,
        tex.as_ref(),
        viewport,
        (width, height),
        false,
        line,
        &output,
    );
    if let (Some((_, unit)), Some((_, texture))) = (mesh.texture, tex.as_ref()) {
        trace_ui_texture(ctx, op, mode, unit, texture, &output);
    }
    if !output.is_empty() {
        let sampler =
            native_sampler.or_else(|| tex.as_ref().and_then(|(id, _)| retained_sampler(ctx, *id)));
        let texture = if native_image.is_some() {
            static REPORTED_EFFECT: std::sync::atomic::AtomicBool =
                std::sync::atomic::AtomicBool::new(false);
            static REPORTED_PLAIN: std::sync::atomic::AtomicBool =
                std::sync::atomic::AtomicBool::new(false);
            if sampled_effect {
                report_sampled_effect();
                if !REPORTED_EFFECT.swap(true, std::sync::atomic::Ordering::Relaxed) {
                    eprintln!("[gles:resident-present] guarded image submitted on window device without readback");
                }
            } else if !REPORTED_PLAIN.swap(true, std::sync::atomic::Ordering::Relaxed) {
                eprintln!("[gles:resident-present-plain] ordinary FBO submitted on window device without readback");
            }
            None
        } else if resident_effect {
            report_sampled_effect();
            tex.as_ref().map(|(_, tex)| Arc::clone(tex))
        } else if sampled_effect {
            let (_, texture) = tex
                .as_ref()
                .ok_or_else(|| DrawFailure::new(OP, "missing effect source texture"))?;
            let sampling = sampler.unwrap_or(TextureSampler::LEGACY);
            let wrap = |wrap| match wrap {
                TextureWrap::ClampToEdge => 0x812f,
                TextureWrap::Repeat => 0x2901,
                TextureWrap::MirrorRepeat => 0x8370,
            };
            let filter = |filter| match filter {
                TextureFilter::Nearest => 0x2600,
                TextureFilter::Linear => 0x2601,
            };
            let baked = super::offscreen::Sampler {
                texture,
                wrap: sampling.wrap.map(wrap),
                min: filter(sampling.min),
                mag: filter(sampling.mag),
                shock_line: mesh.shock_line,
                chromatic: mesh.chromatic,
                invert_color: mesh.invert_color,
            }
            .bake_retained()
            .map_err(|(code, reason)| DrawFailure::new(code, reason))?;
            report_sampled_effect();
            Some(Arc::new(baked))
        } else {
            tex.as_ref().map(|(_, tex)| Arc::clone(tex))
        };
        if mesh.invert_color != [0.; 3] {
            report_invert_color();
        }
        ctx.back_vertices += output.len();
        ctx.back.push(Draw {
            vertices: output,
            additive: line
                && tex.is_none()
                && ctx.caps.contains(&0x0be2)
                && ctx.blend_set
                && ctx.blend == (0x0302, 1),
            sampler,
            texture,
            resident: native_image,
        });
    }
    Ok(())
}

fn report_invert_color() {
    use std::sync::atomic::{AtomicBool, Ordering};
    static REPORTED: AtomicBool = AtomicBool::new(false);
    if !REPORTED.swap(true, Ordering::Relaxed) {
        eprintln!("[gles:invert-color] rendered guarded RGB inversion with original alpha");
    }
}
fn report_sampled_effect() {
    use std::sync::atomic::{AtomicBool, Ordering};
    static REPORTED: AtomicBool = AtomicBool::new(false);
    if !REPORTED.swap(true, Ordering::Relaxed) {
        eprintln!("[gles] rendered guarded sample displacement effect");
    }
}

// The GPU effect only implements clamp-to-edge and linear filtering.
fn retained_effect_sampler_matches(ctx: &Context, id: u32) -> bool {
    // When the guest leaves a parameter unset, keep the same legacy
    // clamp/linear approximation used by the retained CPU path.
    [
        (0x2802, 0x812f),
        (0x2803, 0x812f),
        (0x2801, 0x2601),
        (0x2800, 0x2601),
    ]
    .iter()
    .all(|&(param, expected)| {
        ctx.parameters
            .get(&(id, param))
            .is_none_or(|&value| value == expected)
    })
}

fn retained_sampler(ctx: &Context, id: u32) -> Option<TextureSampler> {
    let get = |name| ctx.parameters.get(&(id, name)).copied();
    let wrap = |value| match value {
        0x812f => Some(TextureWrap::ClampToEdge),
        0x2901 => Some(TextureWrap::Repeat),
        0x8370 => Some(TextureWrap::MirrorRepeat),
        _ => None,
    };
    let filter = |value| match value {
        0x2600 => Some(TextureFilter::Nearest),
        0x2601 => Some(TextureFilter::Linear),
        _ => None,
    };
    let [s, t, min, mag] = [get(0x2802), get(0x2803), get(0x2801), get(0x2800)];
    if [s, t, min, mag].iter().all(Option::is_none) {
        return None; // Legacy path if this draw never declared a sampler state.
    }
    let sampler = TextureSampler {
        wrap: [wrap(s.unwrap_or(0x2901))?, wrap(t.unwrap_or(0x2901))?],
        min: filter(min.unwrap_or(0x2601))?,
        mag: filter(mag.unwrap_or(0x2601))?,
    };
    // Only level zero is supported here; the filter conversion above
    // expressly declines explicit mipmapped minification modes.
    (sampler != TextureSampler::LEGACY).then_some(sampler)
}

fn trace_large_draw(
    ctx: &mut Context,
    texture: Option<&(u32, Arc<Texture>)>,
    viewport: [i32; 4],
    (w, h): (f32, f32),
    offscreen: bool,
    scissor_applied: bool,
    vertices: &[Vertex],
) {
    use super::draw_coverage_trace as trace;
    if vertices.len() < 3 || !trace::enabled() {
        return;
    }
    let Some((id, texture)) = texture else { return };
    if texture.size[0] < 128 || texture.size[1] < 128 {
        return;
    }
    let key = trace::Key {
        framebuffer: ctx.bound_framebuffer(),
        program: ctx.pipeline.program_for_draw(),
        texture: *id,
        offscreen,
    };
    let param = |name, default| ctx.parameters.get(&(*id, name)).copied().unwrap_or(default);
    let scissor = ctx.scissor_rect();
    let state = trace::BatchState {
        pixel_size: [w as i32, h as i32],
        viewport,
        scissor,
        scissor_applied: scissor.is_some() && scissor_applied,
        wrap: [param(0x2802, 0x2901), param(0x2803, 0x2901)],
        filter: [param(0x2801, 0x2702), param(0x2800, 0x2601)],
    };
    let batch = ctx.back.len() + 1;
    ctx.coverage_trace
        .get_or_insert_with(Default::default)
        .record(key, texture.size, state, batch, vertices);
}

fn trace_ui_texture(
    ctx: &Context,
    op: &str,
    mode: u32,
    unit: u32,
    texture: &Texture,
    vertices: &[Vertex],
) {
    if vertices.len() != 54
        || !matches!(texture.size, [80, 80] | [40, 40])
        || std::env::var_os("WINEGLASS_UI_TEXTURE_TRACE").is_none()
    {
        return;
    }
    let id = ctx.texture_units.get(&unit).copied().unwrap_or(0);
    static SEEN: std::sync::Mutex<[Option<(u32, u32)>; 8]> = std::sync::Mutex::new([None; 8]);
    {
        let Ok(mut seen) = SEEN.lock() else { return };
        let key = Some((id, mode));
        if seen.contains(&key) {
            return;
        }
        let Some(slot) = seen.iter_mut().find(|entry| entry.is_none()) else {
            return;
        };
        *slot = key;
    }

    // Pair each two retained triangles. For GL_TRIANGLES nine-slice draws
    // this is one quad; other primitive modes need not describe quads.
    let ranges: Vec<_> = vertices
        .chunks_exact(6)
        .map(|pair| {
            let extent = |point: fn(&Vertex) -> [f32; 2]| {
                pair.iter().map(point).fold(
                    [
                        f32::INFINITY,
                        f32::INFINITY,
                        f32::NEG_INFINITY,
                        f32::NEG_INFINITY,
                    ],
                    |[x0, y0, x1, y1], [x, y]| [x0.min(x), y0.min(y), x1.max(x), y1.max(y)],
                )
            };
            (extent(|v| v.uv), extent(|v| v.pos))
        })
        .collect();
    let wrap_s = ctx.parameters.get(&(id, 0x2802));
    let wrap_t = ctx.parameters.get(&(id, 0x2803));
    let min_filter = ctx.parameters.get(&(id, 0x2801));
    let mag_filter = ctx.parameters.get(&(id, 0x2800));
    eprintln!(
        "[gles:ui-texture] {op} mode={mode:#x} program={} texture={id} size={:?} unit={unit} framebuffer={} viewport={:?} wrap_s={wrap_s:#x?} wrap_t={wrap_t:#x?} min={min_filter:#x?} mag={mag_filter:#x?} (uv/normalized_xy bounds per two triangles)={ranges:?}",
        ctx.pipeline.program_for_draw(),
        texture.size,
        ctx.bound.get(&FRAMEBUFFER).copied().unwrap_or(0),
        ctx.viewport,
    );
}

pub(super) fn install(reg: &mut StubRegistry, state: Arc<Mutex<FrameworkState>>) {
    for op in ["glDrawArrays", "glDrawElements"] {
        let state = state.clone();
        reg.register(op,stub_handler(move |a,mem,_| {
            let mut g=state.lock().unwrap();
            let id=g.current_context;
            if id==0 {return StubOutcome::Return(0);}
            let screen=g.screen();
            let metrics=g.window_drawable_metrics();
            let ctx=g.gl.entry(id).or_default();
            ctx.set_window_drawable_metrics(metrics);
            if let Err(DrawFailure { code, reason }) = draw(ctx, op, a.args, screen, mem) {
                ctx.fail(code);
                if !ctx.draw_diagnostic_logged || std::env::var_os("WINEGLASS_DRAW_TRACE").is_some() {
                    eprintln!("[gles] {op} declined: {reason}, GL error {code:#x} program={} viewport={:?} call_site={:#x}", ctx.pipeline.program_for_draw(), ctx.viewport, a.call_site);
                    ctx.draw_diagnostic_logged=true;
                }
            }
            StubOutcome::Return(0)
        }));
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn retained_gpu_effect_falls_back_for_unsupported_sampler_state() {
        let mut ctx = super::Context::default();
        let texture = 5;
        assert!(super::retained_effect_sampler_matches(&ctx, texture));
        for (param, value) in [
            (0x2802, 0x812f),
            (0x2803, 0x812f),
            (0x2801, 0x2601),
            (0x2800, 0x2601),
        ] {
            ctx.parameters.insert((texture, param), value);
        }
        assert!(super::retained_effect_sampler_matches(&ctx, texture));
        ctx.parameters.insert((texture, 0x2801), 0x2703); // GL_LINEAR_MIPMAP_LINEAR
        assert!(!super::retained_effect_sampler_matches(&ctx, texture));
        ctx.parameters.insert((texture, 0x2801), 0x2601);
        ctx.parameters.insert((texture, 0x2802), 0x2901); // GL_REPEAT
        assert!(!super::retained_effect_sampler_matches(&ctx, texture));
    }

    #[test]
    fn indexed_endpoint_reuse_keeps_full_keys_and_failure_order() {
        use super::super::lines::Endpoint;
        let mut cache = super::DrawLocalEndpointCache::default();
        let indices = [1u64, 2, 3, 1, 3, 4, 9, 1, 9, 17, 7, 17, 4, 5, 4];
        let calls = std::cell::Cell::new(0);
        let fresh = |i| {
            calls.set(calls.get() + 1);
            Ok(Endpoint {
                xyzw: [i as f32, 0., 0., 1.],
                uv: [(i % 4) as f32, 0.],
                color: [128, 3, 17, i as u8],
            })
        };
        let observed = indices.map(|i| cache.read(i, fresh).unwrap());
        assert_eq!(calls.get(), 10);
        let expected = indices.map(|i| fresh(i).unwrap());
        for (a, b) in observed.iter().zip(expected) {
            assert_eq!(a.xyzw, b.xyzw);
            assert_eq!(a.uv, b.uv);
            assert_eq!(a.color, b.color);
        }
        assert!(cache
            .read(25, |_| Err(super::DrawFailure::new(super::OP, "unmapped")))
            .is_err());
        assert_eq!(
            cache
                .read(17, |_| panic!("failed fetch overwrote old key"))
                .unwrap()
                .xyzw[0],
            17.
        );
    }
    #[test]
    fn affine_triangles_use_three_fetches_for_plain_and_clipped_vertices() {
        use super::super::lines::Endpoint;
        let viewport = [0., 0., 640., 480.];
        let size = (640., 480.);
        let mut v = [
            Endpoint {
                xyzw: [-0.5, -0.5, 0., 1.],
                uv: [0., 0.],
                color: [10, 20, 30, 40],
            },
            Endpoint {
                xyzw: [0.5, -0.5, 0., 1.],
                uv: [1., 0.],
                color: [100, 110, 120, 130],
            },
            Endpoint {
                xyzw: [0., 0.5, 0., 1.],
                uv: [0.5, 1.],
                color: [210, 220, 230, 240],
            },
        ];
        let indices = [2, 0, 1];
        let mut order = Vec::new();
        let plain = assemble_affine_triangle(
            indices,
            |i| {
                order.push(i);
                Ok(v[i as usize])
            },
            viewport,
            size,
        )
        .unwrap();
        let AffineTriangle::Plain(plain) = plain else {
            panic!("expected plain triangle")
        };
        let expected = indices.map(|i| Vertex {
            pos: viewport_position(
                [v[i as usize].xyzw[0], v[i as usize].xyzw[1]],
                viewport,
                size,
            ),
            uv: v[i as usize].uv,
            color: v[i as usize].color,
        });
        assert_eq!(plain, expected);
        assert_eq!(order, indices);

        order.clear();
        v[0].xyzw[2] = -2.;
        let clipped = assemble_affine_triangle(
            indices,
            |i| {
                order.push(i);
                Ok(v[i as usize])
            },
            viewport,
            size,
        )
        .unwrap();
        let AffineTriangle::Clipped(clipped) = clipped else {
            panic!("expected clipping")
        };
        assert_eq!(
            clipped,
            clipped_triangle(indices.map(|i| v[i as usize]), viewport, size)
        );
        assert_eq!(order, indices);
    }

    #[test]
    fn clips_across_near_plane_before_perspective_divide() {
        let point = |xyzw| super::super::lines::Endpoint {
            xyzw,
            uv: [0.; 2],
            color: [255; 4],
        };
        let viewport = [0., 0., 640., 480.];
        let size = (640., 480.);
        let behind = point([0., 0.5, -2., 1.]);
        assert!(clipped_triangle([behind; 3], viewport, size).is_empty());
        let vertices = clipped_triangle(
            [
                behind,
                point([-0.5, -0.5, 0., 1.]),
                point([1., -1., 0., 2.]),
            ],
            viewport,
            size,
        );
        assert_eq!(vertices.len(), 6);
        for vertex in vertices {
            assert!(vertex.pos.into_iter().all(|v| (0.0..=1.0).contains(&v)));
        }
    }

    use super::*;

    fn corners(ctx: &Context, logical: (f32, f32), viewport: [f32; 4]) -> [[f32; 2]; 2] {
        let extent = ctx.draw_pixel_extent(logical);
        [
            viewport_position([-1., -1.], viewport, extent),
            viewport_position([1., 1.], viewport, extent),
        ]
    }

    #[test]
    fn line_strip_width_and_clip_transform_feed_the_window_and_texture_targets() {
        let mut reg = StubRegistry::with_builtins();
        let state = Arc::new(Mutex::new(FrameworkState::new()));
        super::super::install(&mut reg, state.clone());
        state.lock().unwrap().current_context = 1;
        let mut mem = GuestMemory::new();
        mem.map_region(0x1000, 0x3000);
        let gl =
            |r: &mut StubRegistry, m: &mut GuestMemory, name, input: &[u64], floats: &[f32]| {
                let mut args = [0; 8];
                let mut fp = [0; 8];
                args[..input.len()].copy_from_slice(input);
                for (dst, f) in fp.iter_mut().zip(floats) {
                    *dst = f.to_bits().into();
                }
                match r.dispatch_fp(name, args, fp, 0, 0, 0x10f0, [0; 31], m) {
                    Some(StubOutcome::Return(v)) => v,
                    out => panic!("{name}: {out:?}"),
                }
            };
        let f = |mem: &GuestMemory, addr| f32::from_bits(mem.read_u32(addr).unwrap());
        gl(&mut reg, &mut mem, "glGetFloatv", &[0xb21, 0x1080], &[]);
        let starting_width = f(&mem, 0x1080);
        gl(&mut reg, &mut mem, "glLineWidth", &[], &[2.4]);
        assert_eq!(starting_width, 1.);
        gl(&mut reg, &mut mem, "glLineWidth", &[], &[0.]);
        assert_eq!(gl(&mut reg, &mut mem, "glGetError", &[], &[]), 0x501);
        gl(&mut reg, &mut mem, "glGetFloatv", &[0xb21, 0x1080], &[]);
        gl(&mut reg, &mut mem, "glGetFloatv", &[0x846e, 0x1084], &[]);
        assert_eq!(
            [f(&mem, 0x1080), f(&mem, 0x1084), f(&mem, 0x1088)],
            [2.4, 1., 64.]
        );

        let p = gl(&mut reg, &mut mem, "glCreateProgram", &[], &[]);
        for (stage, source, address) in [
            (
                0x8b31,
                "attribute vec2 p; void main(){gl_Position=vec4(p,0.0,1.0);}",
                0x1200,
            ),
            (
                0x8b30,
                "precision mediump float; uniform vec4 tint; void main(){gl_FragColor=tint;}",
                0x1400,
            ),
        ] {
            mem.write_bytes(address, source.as_bytes()).unwrap();
            mem.write_u64(0x1100, address).unwrap();
            mem.write_u32(0x1110, source.len() as u32).unwrap();
            let shader = gl(&mut reg, &mut mem, "glCreateShader", &[stage], &[]);
            gl(
                &mut reg,
                &mut mem,
                "glShaderSource",
                &[shader, 1, 0x1100, 0x1110],
                &[],
            );
            gl(&mut reg, &mut mem, "glCompileShader", &[shader], &[]);
            gl(&mut reg, &mut mem, "glAttachShader", &[p, shader], &[]);
        }
        mem.write_bytes(0x1600, b"p\0").unwrap();
        gl(
            &mut reg,
            &mut mem,
            "glBindAttribLocation",
            &[p, 0, 0x1600],
            &[],
        );
        gl(&mut reg, &mut mem, "glLinkProgram", &[p], &[]);
        gl(&mut reg, &mut mem, "glUseProgram", &[p], &[]);
        mem.write_bytes(0x1600, b"tint\0").unwrap();
        let location = gl(
            &mut reg,
            &mut mem,
            "glGetUniformLocation",
            &[p, 0x1600],
            &[],
        );
        gl(
            &mut reg,
            &mut mem,
            "glUniform4f",
            &[location],
            &[1., 0., 0., 1.],
        );
        let xy: Vec<u8> = [-2.0f32, 0., 0., 0., 0., 1.5]
            .into_iter()
            .flat_map(f32::to_le_bytes)
            .collect();
        mem.write_bytes(0x2000, &xy).unwrap();
        gl(
            &mut reg,
            &mut mem,
            "glVertexAttribPointer",
            &[0, 2, 0x1406, 0, 0, 0x2000],
            &[],
        );
        gl(&mut reg, &mut mem, "glEnableVertexAttribArray", &[0], &[]);
        {
            let mut g = state.lock().unwrap();
            let ctx = g.gl.get_mut(&1).unwrap();
            ctx.viewport = Some([0, 0, 8, 8]);
            draw(
                ctx,
                "glDrawArrays",
                [3, 0, 3, 0, 0, 0, 0, 0],
                (8., 8.),
                &mem,
            )
            .unwrap();
            let strip = &ctx.back[0].vertices;
            assert_eq!(strip.len(), 12);
            assert!(!ctx.back[0].additive);
            assert!(strip.iter().all(|v| v.color == [255, 0, 0, 255]));
            assert!(strip[..6]
                .iter()
                .all(|v| matches!(v.pos[0], 0. | 0.5) && matches!(v.pos[1], 0.375 | 0.625)));
            assert!(strip[6..]
                .iter()
                .all(|v| matches!(v.pos[0], 0.375 | 0.625) && matches!(v.pos[1], 0. | 0.5)));
            ctx.set_window_drawable_metrics(Some(([8., 8.], 2.)));
            ctx.viewport = Some([0, 0, 16, 16]);
            ctx.caps.insert(0x0be2);
            ctx.blend_set = true;
            ctx.blend = (0x0302, 1);
            draw(
                ctx,
                "glDrawArrays",
                [3, 0, 3, 0, 0, 0, 0, 0],
                (8., 8.),
                &mem,
            )
            .unwrap();
            assert!(ctx.back[1].additive);
            assert!(ctx.back[1].vertices[..6]
                .iter()
                .all(|v| matches!(v.pos[1], 0.4375 | 0.5625)));
        }

        gl(&mut reg, &mut mem, "glBindFramebuffer", &[0x8d40, 7], &[]);
        gl(&mut reg, &mut mem, "glBindTexture", &[0xde1, 21], &[]);
        gl(
            &mut reg,
            &mut mem,
            "glTexImage2D",
            &[0xde1, 0, 0x1908, 8, 8, 0, 0x1908, 0x1401],
            &[],
        );
        gl(
            &mut reg,
            &mut mem,
            "glFramebufferTexture2D",
            &[0x8d40, 0x8ce0, 0xde1, 21, 0],
            &[],
        );
        gl(&mut reg, &mut mem, "glViewport", &[0, 0, 8, 8], &[]);
        gl(&mut reg, &mut mem, "glEnable", &[0xb44], &[]); // Triangle culling cannot cull lines.
        gl(&mut reg, &mut mem, "glEnable", &[0xc11], &[]);
        gl(&mut reg, &mut mem, "glScissor", &[0, 0, 3, 8], &[]);
        gl(&mut reg, &mut mem, "glDrawArrays", &[3, 0, 3], &[]);
        assert_eq!(gl(&mut reg, &mut mem, "glGetError", &[], &[]), 0);
        let g = state.lock().unwrap();
        let ctx = &g.gl[&1];
        assert_eq!(ctx.back.len(), 2);
        let tex = ctx.texture(21).unwrap();
        let px = |x: usize, y: usize| &tex.rgba[(y * 8 + x) * 4..(y * 8 + x + 1) * 4];
        assert_eq!(px(1, 3), [255, 0, 0, 255]);
        assert_eq!(px(3, 3), [0; 4]);
        assert_eq!(px(1, 2), [0; 4]);
    }

    #[test]
    fn scissor_box_query_reports_default_and_signed_saved_coordinates_as_four_floats() {
        let mut reg = StubRegistry::with_builtins();
        let state = Arc::new(Mutex::new(FrameworkState::new()));
        super::super::install(&mut reg, state.clone());
        let (w, h) = {
            let mut framework = state.lock().unwrap();
            framework.current_context = 1;
            framework.screen()
        };
        let mut mem = GuestMemory::new();
        mem.map_region(0x1000, 0x100);
        mem.write_bytes(0x1000, &[0xa5; 0x100]).unwrap();
        let gl = |r: &mut StubRegistry, m: &mut GuestMemory, name, input: &[u64]| -> u64 {
            let mut args = [0; 8];
            args[..input.len()].copy_from_slice(input);
            match r.dispatch(name, args, 0, 0, 0, m) {
                Some(StubOutcome::Return(v)) => v,
                out => panic!("{name}: {out:?}"),
            }
        };
        let box_at = |m: &GuestMemory, p: u64| -> [f32; 4] {
            std::array::from_fn(|i| f32::from_bits(m.read_u32(p + i as u64 * 4).unwrap()))
        };
        gl(&mut reg, &mut mem, "glGetFloatv", &[0xc10, 0x1010]);
        assert_eq!(box_at(&mem, 0x1010), [0., 0., w, h]);
        gl(
            &mut reg,
            &mut mem,
            "glScissor",
            &[(-5i32) as u32 as u64, 6, 7, 8],
        );
        gl(&mut reg, &mut mem, "glGetFloatv", &[0xc10, 0x1010]);
        assert_eq!(box_at(&mem, 0x1010), [-5., 6., 7., 8.]);
        assert_eq!(mem.read_u32(0x100c).unwrap(), 0xa5a5a5a5);
        assert_eq!(mem.read_u32(0x1020).unwrap(), 0xa5a5a5a5);
        assert_eq!(gl(&mut reg, &mut mem, "glGetError", &[]), 0);
        gl(&mut reg, &mut mem, "glScissor", &[5, 6, u32::MAX as u64, 8]);
        assert_eq!(gl(&mut reg, &mut mem, "glGetError", &[]), 0x501);
        gl(&mut reg, &mut mem, "glGetFloatv", &[0xc10, 0x10f8]);
        assert_eq!(gl(&mut reg, &mut mem, "glGetError", &[]), 0x502);
        assert_eq!(mem.read_u32(0x10f8).unwrap(), 0xa5a5a5a5);
        gl(&mut reg, &mut mem, "glGetFloatv", &[0xc10, 0x1010]);
        assert_eq!(box_at(&mem, 0x1010), [-5., 6., 7., 8.]);
    }

    #[test]
    fn scaling_viewport_pixels_preserves_logical_positions() {
        let logical = (720., 405.);
        let mut ctx = Context::default();
        ctx.set_window_drawable_metrics(Some(([720., 405.], 1.)));
        let full = corners(&ctx, logical, [0., 0., 720., 405.]);
        let partial = corners(&ctx, logical, [17., 30., 200., 120.]);
        assert_eq!(full, [[0., 1.], [1., 0.]]);
        assert_eq!(
            partial,
            [[17. / 720., 375. / 405.], [217. / 720., 255. / 405.]]
        );

        ctx.set_window_drawable_metrics(Some(([720., 405.], 2.)));
        assert_eq!(ctx.draw_pixel_extent(logical), (1440., 810.));
        assert_eq!(corners(&ctx, logical, [0., 0., 1440., 810.]), full);
        assert_eq!(corners(&ctx, logical, [34., 60., 400., 240.]), partial);
        ctx.present((844., 390.));
        let frame = ctx.front.as_ref().unwrap().frame();
        assert_eq!((frame.width, frame.height), logical);
    }

    #[test]
    fn absent_invalid_and_named_drawables_stay_legacy() {
        let fallback = (844., 390.);
        let mut ctx = Context::default();
        for metrics in [
            None,
            Some(([720., 405.], 1.)),
            Some(([720., 405.], f64::NAN)),
            Some(([4096., 405.], 2.)),
        ] {
            ctx.set_window_drawable_metrics(metrics);
            assert_eq!(ctx.draw_pixel_extent(fallback), fallback);
        }
        ctx.set_window_drawable_metrics(Some(([720., 405.], 2.)));
        ctx.bound.insert(FRAMEBUFFER, 13);
        assert_eq!(ctx.draw_pixel_extent(fallback), fallback);
        ctx.present(fallback);
        let frame = ctx.front.as_ref().unwrap().frame();
        assert_eq!((frame.width, frame.height), fallback);
    }

    #[test]
    fn named_scaling_requires_the_window_presented_renderbuffer_object() {
        let mut reg = StubRegistry::with_builtins();
        let state = Arc::new(Mutex::new(FrameworkState::new()));
        super::super::install(&mut reg, state.clone());
        state.lock().unwrap().current_context = 1;
        let mut mem = GuestMemory::new();
        mem.map_region(0x1000, 0x1000);
        let gl = |reg: &mut StubRegistry, mem: &mut GuestMemory, name, args: &[u64]| {
            let mut input = [0; 8];
            input[..args.len()].copy_from_slice(args);
            reg.dispatch(name, input, 0, 0, 0, mem).unwrap();
        };
        let fb = FRAMEBUFFER as u64;
        let rb = RENDERBUFFER as u64;
        let logical = (720., 405.);
        gl(&mut reg, &mut mem, "glBindFramebuffer", &[fb, 1]);
        gl(&mut reg, &mut mem, "glBindRenderbuffer", &[rb, 19]);
        gl(
            &mut reg,
            &mut mem,
            "glFramebufferRenderbuffer",
            &[fb, 0x8ce0, rb, 19],
        );
        gl(&mut reg, &mut mem, "glBindRenderbuffer", &[rb, 20]);
        {
            let mut g = state.lock().unwrap();
            let ctx = g.gl.get_mut(&1).unwrap();
            ctx.set_window_drawable_metrics(Some(([logical.0, logical.1], 2.)));
            assert!(!ctx.observe_window_renderbuffer_present(RENDERBUFFER));
            assert_eq!(ctx.draw_pixel_extent(logical), logical);
        }
        gl(&mut reg, &mut mem, "glBindRenderbuffer", &[rb, 19]);
        {
            let mut g = state.lock().unwrap();
            let ctx = g.gl.get_mut(&1).unwrap();
            assert!(ctx.observe_window_renderbuffer_present(RENDERBUFFER));
            assert_eq!(ctx.draw_pixel_extent(logical), (1440., 810.));
            assert_eq!(
                corners(ctx, logical, [0., 0., 1440., 810.]),
                [[0., 1.], [1., 0.]]
            );
            ctx.present((844., 390.));
            let frame = ctx.front.as_ref().unwrap().frame();
            assert_eq!((frame.width, frame.height), logical);
        }
        // A different offscreen color attachment cannot inherit the window.
        gl(&mut reg, &mut mem, "glBindFramebuffer", &[fb, 2]);
        gl(
            &mut reg,
            &mut mem,
            "glFramebufferRenderbuffer",
            &[fb, 0x8ce0, rb, 20],
        );
        assert_eq!(
            state.lock().unwrap().gl[&1].draw_pixel_extent(logical),
            logical
        );

        // Delete and reuse the numeric object name while its original FBO
        // is not bound. The stale attachment never becomes the new drawable.
        mem.write_u32(0x1000, 19).unwrap();
        gl(&mut reg, &mut mem, "glDeleteRenderbuffers", &[1, 0x1000]);
        gl(&mut reg, &mut mem, "glBindRenderbuffer", &[rb, 19]);
        gl(&mut reg, &mut mem, "glBindFramebuffer", &[fb, 1]);
        let mut g = state.lock().unwrap();
        let ctx = g.gl.get_mut(&1).unwrap();
        assert!(!ctx.observe_window_renderbuffer_present(RENDERBUFFER));
        assert_eq!(ctx.draw_pixel_extent(logical), logical);
    }

    #[test]
    fn explicit_drawable_storage_exposes_real_renderbuffer_pixel_dimensions() {
        let mut reg = StubRegistry::with_builtins();
        let state = Arc::new(Mutex::new(FrameworkState::new()));
        super::super::install(&mut reg, state.clone());
        state.lock().unwrap().current_context = 1;
        let mut mem = GuestMemory::new();
        mem.map_region(0x1000, 0x1000);
        reg.dispatch(
            "glBindFramebuffer",
            [FRAMEBUFFER as u64, 1, 0, 0, 0, 0, 0, 0],
            0,
            0,
            0,
            &mut mem,
        )
        .unwrap();
        reg.dispatch(
            "glBindRenderbuffer",
            [RENDERBUFFER as u64, 7, 0, 0, 0, 0, 0, 0],
            0,
            0,
            0,
            &mut mem,
        )
        .unwrap();
        reg.dispatch(
            "glFramebufferRenderbuffer",
            [
                FRAMEBUFFER as u64,
                0x8ce0,
                RENDERBUFFER as u64,
                7,
                0,
                0,
                0,
                0,
            ],
            0,
            0,
            0,
            &mut mem,
        )
        .unwrap();
        {
            let mut g = state.lock().unwrap();
            let ctx = g.gl.get_mut(&1).unwrap();
            assert!(ctx.store_window_renderbuffer(RENDERBUFFER, 44, 33, [720., 405.], 2.));
            assert_eq!(ctx.draw_pixel_extent((720., 405.)), (1440., 810.));
            assert!(!ctx.store_window_renderbuffer(RENDERBUFFER, 44, 33, [3000., 405.], 2.));
        }
        for (pname, expected) in [(0x8d42, 1440), (0x8d43, 810)] {
            reg.dispatch(
                "glGetRenderbufferParameteriv",
                [RENDERBUFFER as u64, pname, 0x1000, 0, 0, 0, 0, 0],
                0,
                0,
                0,
                &mut mem,
            )
            .unwrap();
            assert_eq!(mem.read_u32(0x1000).unwrap(), expected);
        }
    }

    #[test]
    fn indexed_interleaved_uv_bits_are_preserved_at_both_drawable_scales() {
        let mut reg = StubRegistry::with_builtins();
        let state = Arc::new(Mutex::new(FrameworkState::new()));
        super::super::install(&mut reg, state.clone());
        let logical = (390., 844.);
        let view = 11;
        {
            let mut g = state.lock().unwrap();
            g.current_context = 1;
            g.key_window = Some(12);
            g.root_view_controller = Some(13);
            g.vc_views.insert(13, view);
            let mut root = ViewState::new(view, ViewKind::View);
            root.frame.width = logical.0;
            root.frame.height = logical.1;
            g.views.insert(view, root);
            g.layers.insert(14, view);
            g.eagl_layers.insert(14);
        }
        let mut mem = GuestMemory::new();
        mem.map_region(0x1000, 0x3000);
        let gl = |reg: &mut StubRegistry, mem: &mut GuestMemory, name, args: &[u64]| -> u64 {
            let mut input = [0; 8];
            input[..args.len()].copy_from_slice(args);
            match reg.dispatch(name, input, 0, 0, 0x10f0, mem) {
                Some(StubOutcome::Return(value)) => value,
                other => panic!("{name}: {other:?}"),
            }
        };
        let vs = "attribute vec2 p; attribute vec4 col; attribute vec2 coord; varying vec4 c; varying vec2 uv; void main(){gl_Position=vec4(p,0.0,1.0); c=col; uv=coord;}\0";
        let fs = "precision mediump float; varying vec4 c; varying vec2 uv; uniform sampler2D page; void main(){gl_FragColor=texture2D(page,uv)*c;}\0";
        let program = gl(&mut reg, &mut mem, "glCreateProgram", &[]);
        for (stage, source, address) in [(0x8b31, vs, 0x1200), (0x8b30, fs, 0x1400)] {
            mem.write_bytes(address, source.as_bytes()).unwrap();
            mem.write_u64(0x1100, address).unwrap();
            let shader = gl(&mut reg, &mut mem, "glCreateShader", &[stage]);
            gl(
                &mut reg,
                &mut mem,
                "glShaderSource",
                &[shader, 1, 0x1100, 0],
            );
            gl(&mut reg, &mut mem, "glCompileShader", &[shader]);
            gl(&mut reg, &mut mem, "glAttachShader", &[program, shader]);
        }
        for (slot, name) in [
            (5, b"p\0".as_slice()),
            (2, &b"col\0"[..]),
            (7, &b"coord\0"[..]),
        ] {
            mem.write_bytes(0x1600, name).unwrap();
            gl(
                &mut reg,
                &mut mem,
                "glBindAttribLocation",
                &[program, slot, 0x1600],
            );
        }
        gl(&mut reg, &mut mem, "glLinkProgram", &[program]);
        gl(&mut reg, &mut mem, "glUseProgram", &[program]);
        gl(&mut reg, &mut mem, "glBindTexture", &[0x0de1, 55]);
        mem.write_bytes(0x1610, &[19, 55, 121, 255]).unwrap();
        mem.write_u64(0x10f0, 0x1610).unwrap();
        gl(
            &mut reg,
            &mut mem,
            "glTexImage2D",
            &[0x0de1, 0, 0x1908, 1, 1, 0, 0x1908, 0x1401],
        );

        gl(&mut reg, &mut mem, "glGenVertexArraysOES", &[1, 0x1620]);
        let vao = u64::from(mem.read_u32(0x1620).unwrap());
        gl(&mut reg, &mut mem, "glBindVertexArrayOES", &[vao]);
        gl(&mut reg, &mut mem, "glBindBuffer", &[0x8892, 77]);
        for (slot, components, kind, normalized, offset) in [
            (5, 2, 0x1406, 0, 8),
            (2, 4, 0x1401, 1, 16),
            (7, 2, 0x1406, 0, 20),
        ] {
            gl(
                &mut reg,
                &mut mem,
                "glVertexAttribPointer",
                &[slot, components, kind, normalized, 20, offset],
            );
            gl(&mut reg, &mut mem, "glEnableVertexAttribArray", &[slot]);
        }
        gl(&mut reg, &mut mem, "glBindBuffer", &[0x8893, 88]);
        let mut indices = Vec::new();
        // Nine quads, neither in scanline order nor in ascending vertex order.
        for cell in [4u16, 1, 7, 3, 5, 0, 2, 6, 8] {
            let first = (cell / 3) * 4 + cell % 3;
            indices.extend([first + 1, first, first + 5, first + 5, first, first + 4]);
        }
        // Poison the prefix so treating the byte offset as zero cannot pass.
        let indices_with_prefix: Vec<_> = [u16::MAX, 0xdead]
            .into_iter()
            .chain(indices.iter().copied())
            .flat_map(u16::to_le_bytes)
            .collect();
        mem.write_bytes(0x1900, &indices_with_prefix).unwrap();
        gl(
            &mut reg,
            &mut mem,
            "glBufferData",
            &[0x8893, indices_with_prefix.len() as u64, 0x1900, 0x88e4],
        );

        let color = |i: usize| {
            let i = i as u8;
            [i * 11, 255 - i * 7, i * 17, 255 - i * 3]
        };
        let ndc = [-0.75f32, -0.25, 0.25, 0.75];
        let normal_uv = [0., 0.25, 0.625, 1.];
        // Real precision of the observed 0, ~2/3, ~4/3, 2 UV grid.
        let wide_uv = [
            0.,
            f32::from_bits(0x3f2a_aaaa),
            f32::from_bits(0x3faa_aaaa),
            2.,
        ];
        for uv in [normal_uv, wide_uv] {
            let mut vertices = vec![0xdb; 8];
            for i in 0..16 {
                let (x, y) = (i % 4, i / 4);
                vertices.extend(ndc[x].to_le_bytes());
                vertices.extend(ndc[y].to_le_bytes());
                vertices.extend(color(i));
                vertices.extend(uv[x].to_le_bytes());
                vertices.extend(uv[y].to_le_bytes());
            }
            mem.write_bytes(0x1b00, &vertices).unwrap();
            gl(
                &mut reg,
                &mut mem,
                "glBufferData",
                &[0x8892, vertices.len() as u64, 0x1b00, 0x88e4],
            );
            for scale in [1, 2] {
                state.lock().unwrap().view_scales.insert(view, scale as f64);
                gl(
                    &mut reg,
                    &mut mem,
                    "glViewport",
                    &[0, 0, 390 * scale, 844 * scale],
                );
                gl(
                    &mut reg,
                    &mut mem,
                    "glDrawElements",
                    &[4, indices.len() as u64, 0x1403, 4],
                );
                assert_eq!(gl(&mut reg, &mut mem, "glGetError", &[]), 0);
                let mut g = state.lock().unwrap();
                let ctx = g.gl.get_mut(&1).unwrap();
                assert_eq!(
                    ctx.draw_pixel_extent(logical),
                    (logical.0 * scale as f32, logical.1 * scale as f32)
                );
                ctx.present(logical);
                let Some(SceneNode::Surface { frame, draws, .. }) = &ctx.front else {
                    panic!("no presented surface");
                };
                assert_eq!((frame.width, frame.height), logical);
                assert_eq!(draws.len(), 1);
                let batch = &draws[0];
                assert_eq!(batch.texture.as_ref().unwrap().rgba, [19, 55, 121, 255]);
                assert_eq!(batch.vertices.len(), indices.len());
                for (vertex, &index) in batch.vertices.iter().zip(&indices) {
                    let i = usize::from(index);
                    let (x, y) = (i % 4, i / 4);
                    assert_eq!(
                        vertex.uv.map(f32::to_bits),
                        [uv[x].to_bits(), uv[y].to_bits()]
                    );
                    assert_eq!(vertex.color, color(i));
                    assert_eq!(vertex.pos, [0.5 + ndc[x] * 0.5, 0.5 - ndc[y] * 0.5]);
                }
            }
        }
    }
}
