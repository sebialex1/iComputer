use super::TextureImage;
use crate::gles::offscreen;
use std::cell::RefCell;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, OnceLock,
};
use std::time::{Duration, Instant};
use wineglass_graphics::scene::{Texture, Vertex};
use wineglass_graphics::vulkan_rgba_batch::{
    batch_source_byte_limit, RgbaBatchDraw, VulkanRgbaBatch,
};

const MAX_HELD: usize = 64 * 1024 * 1024;
static HELD: AtomicUsize = AtomicUsize::new(0);
thread_local! {
    static BATCH_GPU: RefCell<Option<Option<VulkanRgbaBatch>>> = const { RefCell::new(None) };
    static LAST_REPORT: RefCell<Option<Instant>> = const { RefCell::new(None) };
}

type Presenter = wineglass_graphics::resident_present::SharedPresentGpu;
type Resident = wineglass_graphics::resident_present::ResidentGuestImage;
thread_local! {
    static PRESENTER: RefCell<Option<Arc<Presenter>>> = const { RefCell::new(None) };
}
pub(crate) fn set_live_resident_gpu(presenter: Option<Arc<Presenter>>) {
    PRESENTER.with(|p| *p.borrow_mut() = presenter);
}
const MAX_LAZY_HELD: usize = 32 * 1024 * 1024;
static LAZY_HELD: AtomicUsize = AtomicUsize::new(0);
struct LazyBudget(usize);
impl Drop for LazyBudget {
    fn drop(&mut self) {
        LAZY_HELD.fetch_sub(self.0, Ordering::Relaxed);
    }
}
pub(super) fn produce_resident(
    image: &TextureImage,
    effect: Option<(
        &wineglass_graphics::vulkan_rgba_batch::ResidentSampleEffect,
        offscreen::ShockLine,
    )>,
) -> Option<Arc<Resident>> {
    let presenter = PRESENTER.with(|p| p.borrow().clone())?;
    if image.internal != 0x1908 {
        return None;
    }
    let pending = &image.pending;
    // Small plain batches usually do not pay for a separately allocated view.
    if effect.is_none() && pending.draws.len() < 4 {
        return None;
    }

    let [w, h] = image.pixels.size;
    let pixels = w.checked_mul(h)?;
    if pixels > 1024 * 1024 {
        return None;
    }
    // Prevent expensive fallback on the presenter thread. Charge the actual
    // CPU bounding-box visit upper bound, plus the full-texture effect bake.
    let mut work = if effect.is_some() { pixels } else { 0 };
    for draw in &pending.draws {
        for tri in draw.vertices.chunks_exact(3) {
            let span = |axis: usize, limit: usize| {
                let mut lo = f32::INFINITY;
                let mut hi = f32::NEG_INFINITY;
                for v in tri {
                    lo = lo.min(v.pos[axis]);
                    hi = hi.max(v.pos[axis]);
                }
                let lo = (lo * limit as f32).floor() as usize;
                let hi = ((hi * limit as f32).ceil() as usize).min(limit);
                hi.saturating_sub(lo)
            };
            work = work.checked_add(span(0, w).checked_mul(span(1, h))?)?;
            if work > 16 * 1024 * 1024 {
                return None;
            }
        }
    }
    let bytes = image.pixels.rgba.len().checked_add(pending.held)?;
    LAZY_HELD
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
            n.checked_add(bytes).filter(|v| *v <= MAX_LAZY_HELD)
        })
        .ok()?;
    let charge = LazyBudget(bytes);
    let sources: Vec<_> = pending.sources.iter().map(Arc::as_ref).collect();
    let draws: Vec<_> = pending
        .draws
        .iter()
        .map(|d| RgbaBatchDraw {
            source: d.source,
            vertices: &d.vertices,
            scissor: d.scissor,
            blend: d.gpu_blend,
            wrap: d.wrap,
            linear: d.linear,
        })
        .collect();
    let next = if let Some((effect, _)) = effect {
        presenter.try_batch_effect(&image.pixels, &sources, &draws, effect)?
    } else {
        presenter.try_batch_plain(&image.pixels, &sources, &draws)?
    };
    let queued = pending.draws.clone();
    let sources = pending.sources.clone();
    let initial = image.pixels.clone();
    let warp = effect.map(|(effect, wave)| (wave, effect.chromatic, effect.invert_color));
    Some(Arc::new(next.with_fallback(move || {
        let _hold = charge;
        let mut rgba = initial.as_ref().clone();
        for d in &queued {
            let sampler = offscreen::Sampler {
                texture: &sources[d.source],
                wrap: d.wrap,
                min: if d.linear { 0x2601 } else { 0x2600 },
                mag: if d.linear { 0x2601 } else { 0x2600 },
                shock_line: None,
                chromatic: [0.; 2],
                invert_color: [0.; 3],
            };
            offscreen::render(
                &mut rgba,
                false,
                &d.vertices,
                Some(sampler),
                d.blend,
                d.scissor,
                false,
            )
            .ok()?;
        }
        if let Some((wave, chromatic, invert_color)) = warp {
            offscreen::Sampler {
                texture: &rgba,
                wrap: [0x812f; 2],
                min: 0x2601,
                mag: 0x2601,
                shock_line: Some(wave),
                chromatic,
                invert_color,
            }
            .bake_retained()
            .ok()
        } else {
            // The raw guest FBO ordering/straight alpha are untouched.
            Some(rgba)
        }
    })))
}
pub(super) fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var_os("WINEGLASS_VULKAN_FBO_PROBE").as_deref() == Some(std::ffi::OsStr::new("1"))
    })
}
pub(super) fn warmup() {
    if enabled() {
        BATCH_GPU.with(|slot| {
            let _ = slot.borrow_mut().get_or_insert_with(VulkanRgbaBatch::new);
        });
    }
}
#[derive(Debug, Clone)]
struct Draw {
    vertices: Vec<Vertex>,
    source: usize,
    wrap: [u32; 2],
    linear: bool,
    gpu_blend: usize,
    scissor: Option<[i32; 4]>,
    blend: Option<(u32, u32)>,
}
#[derive(Debug, Default)]
pub(super) struct Pending {
    held: usize,
    source_bytes: usize,
    vertex_count: usize,
    draws: Vec<Draw>,
    sources: Vec<Arc<Texture>>,
}
impl Drop for Pending {
    fn drop(&mut self) {
        HELD.fetch_sub(self.held, Ordering::Relaxed);
    }
}
fn white() -> Arc<Texture> {
    static WHITE: OnceLock<Arc<Texture>> = OnceLock::new();
    Arc::clone(WHITE.get_or_init(|| {
        Arc::new(Texture {
            size: [1, 1],
            rgba: vec![255; 4],
        })
    }))
}
pub(super) fn queue(
    image: &mut TextureImage,
    original: &[Vertex],
    owned: Option<&Arc<Texture>>,
    sampler: Option<offscreen::Sampler<'_>>,
    blend: Option<(u32, u32)>,
    scissor: Option<[i32; 4]>,
    cull: bool,
) -> Result<bool, (u32, &'static str)> {
    let [w, h] = image.pixels.size;
    if w * h >= 64 * 1024 && std::env::var_os("WINEGLASS_FBO_ROUTE_TRACE").is_some() {
        let state = format!(
            "size={w}x{h} internal={:x} blend={blend:x?} sampling={:x?} effect={} cull={cull}",
            image.internal,
            sampler.map(|s| (s.wrap, s.min, s.mag)),
            sampler.is_some_and(|s| s.shock_line.is_some()
                || s.chromatic != [0.; 2]
                || s.invert_color != [0.; 3])
        );
        thread_local! { static MODES: RefCell<std::collections::BTreeSet<String>> = RefCell::new(Default::default()); }
        MODES.with(|m| {
            let mut m = m.borrow_mut();
            if m.len() < 24 && m.insert(state.clone()) {
                eprintln!("[gles:fbo-route] {state}");
            }
        });
    }
    let gpu_blend = match blend {
        None | Some((1, 0)) => 0,
        Some((0x302, 0x303)) => 1,
        Some((1, 0x303)) => 2,
        Some((0x302, 1)) => 3,
        Some((0x306, 0x303)) => 4,
        _ => return Ok(false),
    };
    if image.internal != 0x1908
        || w == 0
        || h == 0
        || w > 4096
        || h > 4096
        || w * h > 4 * 1024 * 1024
        || w * h < 64 * 1024
        || original.len() > 32768
        || sampler.is_some_and(|s| {
            s.shock_line.is_some() || s.chromatic != [0.; 2] || s.invert_color != [0.; 3]
        })
    {
        return Ok(false);
    }
    let source = match (sampler, owned) {
        (Some(s), Some(t)) if std::ptr::eq(s.texture, t.as_ref()) => Arc::clone(t),
        (None, None) => white(),
        _ => return Ok(false),
    };
    let Some((vertices, linear)) =
        offscreen::validated_gpu_vertices([w, h], original, sampler, blend, scissor, cull)?
    else {
        return Ok(false);
    };
    if vertices.is_empty() {
        return Ok(true);
    }
    let sw = source.size[0];
    let sh = source.size[1];
    if sw == 0
        || sh == 0
        || sw > 4096
        || sh > 4096
        || sw * sh > 4 * 1024 * 1024
        || source.rgba.len() != sw * sh * 4
    {
        return Ok(false);
    }
    let mut index = image
        .pending
        .sources
        .iter()
        .position(|t| Arc::ptr_eq(t, &source));
    if image.pending.draws.len() >= 128
        || image.pending.vertex_count + vertices.len() > 32768
        || (index.is_none()
            && (image.pending.sources.len() >= 16
                || image.pending.source_bytes + source.rgba.len() > batch_source_byte_limit()))
    {
        flush(image);
        index = None;
    }
    let extra = if index.is_none() {
        source.rgba.len()
    } else {
        0
    };
    let charge = vertices.capacity() * std::mem::size_of::<Vertex>() + extra + 128;
    if HELD
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
            n.checked_add(charge).filter(|v| *v <= MAX_HELD)
        })
        .is_err()
    {
        return Ok(false);
    }
    let pending = &mut image.pending;
    pending.held += charge;
    pending.vertex_count += vertices.len();
    let source_index = match index {
        Some(i) => i,
        None => {
            let i = pending.sources.len();
            pending.sources.push(source);
            pending.source_bytes += extra;
            i
        }
    };
    pending.draws.push(Draw {
        vertices,
        source: source_index,
        scissor,
        blend,
        gpu_blend,
        linear,
        wrap: sampler.map_or([0x812f; 2], |s| s.wrap),
    });
    Ok(true)
}
pub(super) fn bake_effect(
    image: &TextureImage,
    effect: &wineglass_graphics::vulkan_rgba_batch::ResidentSampleEffect,
) -> Option<Texture> {
    // The effect is a new image. Pending commands still describe the GL texture
    // and may later be observed unmodified, or discarded by a full clear.
    let pending = &image.pending;
    if image.internal != 0x1908 {
        return None;
    }
    let started = Instant::now();
    let sources: Vec<_> = pending.sources.iter().map(Arc::as_ref).collect();
    let draws: Vec<_> = pending
        .draws
        .iter()
        .map(|d| RgbaBatchDraw {
            source: d.source,
            vertices: &d.vertices,
            scissor: d.scissor,
            blend: d.gpu_blend,
            wrap: d.wrap,
            linear: d.linear,
        })
        .collect();
    let next = BATCH_GPU.with(|slot| {
        let mut slot = slot.borrow_mut();
        slot.get_or_insert_with(VulkanRgbaBatch::new)
            .as_mut()?
            .try_draw_batch_and_sample(&image.pixels, &sources, &draws, Some(effect))
    })?;
    LAST_REPORT.with(|slot| {
        let mut slot = slot.borrow_mut();
        if slot.map_or(true, |time| time.elapsed() >= Duration::from_secs(1)) {
            eprintln!(
                "[gles:resident-effect] draws={} final_transfer_ms={:.2}",
                draws.len(),
                started.elapsed().as_secs_f64() * 1000.
            );
            *slot = Some(Instant::now());
        }
    });
    Some(next)
}
pub(super) fn flush(image: &mut TextureImage) {
    if image.pending.draws.is_empty() {
        return;
    }
    let start = Instant::now();
    let pending = std::mem::take(&mut image.pending);
    let mut gpu_success = false;
    if pending.draws.len() >= 4 {
        let sources: Vec<_> = pending.sources.iter().map(Arc::as_ref).collect();
        let draws: Vec<_> = pending
            .draws
            .iter()
            .map(|d| RgbaBatchDraw {
                source: d.source,
                vertices: &d.vertices,
                scissor: d.scissor,
                blend: d.gpu_blend,
                wrap: d.wrap,
                linear: d.linear,
            })
            .collect();
        let baked = BATCH_GPU.with(|slot| {
            let mut slot = slot.borrow_mut();
            slot.get_or_insert_with(VulkanRgbaBatch::new)
                .as_mut()?
                .try_draw_batch(&image.pixels, &sources, &draws)
        });
        if let Some(next) = baked {
            image.pixels = Arc::new(next);
            gpu_success = true;
        }
    }
    if !gpu_success {
        for d in &pending.draws {
            let sample = offscreen::Sampler {
                texture: &pending.sources[d.source],
                wrap: d.wrap,
                min: if d.linear { 0x2601 } else { 0x2600 },
                mag: if d.linear { 0x2601 } else { 0x2600 },
                shock_line: None,
                chromatic: [0.; 2],
                invert_color: [0.; 3],
            };
            let result = offscreen::render(
                Arc::make_mut(&mut image.pixels),
                false,
                &d.vertices,
                Some(sample),
                d.blend,
                d.scissor,
                false,
            );
            debug_assert!(result.is_ok(), "prevalidated batch must support CPU replay");
        }
    }
    if gpu_success {
        LAST_REPORT.with(|slot| {
            let mut slot = slot.borrow_mut();
            if slot.map_or(true, |time| time.elapsed() >= Duration::from_secs(1)) {
                eprintln!(
                    "[gles:offscreen-vulkan] draws={} sources={} readback_ms={:.2}",
                    pending.draws.len(),
                    pending.sources.len(),
                    start.elapsed().as_secs_f64() * 1000.
                );
                *slot = Some(Instant::now());
            }
        });
    }
}
