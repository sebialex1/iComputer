//! GLES 2 framebuffer names, attachment state, and renderbuffer storage.
//!
//! Validated level-zero RGB(A) texture targets and window drawable identities.
//! Other structurally valid storage combinations remain explicitly unsupported.
use super::*;

const ENUM: u32 = 0x0500;
const VALUE: u32 = 0x0501;
const OP: u32 = 0x0502;
const OOM: u32 = 0x0505;
const COMPLETE: u32 = 0x8cd5;
const INCOMPLETE_ATTACHMENT: u32 = 0x8cd6;
const MISSING_ATTACHMENT: u32 = 0x8cd7;
const INCOMPLETE_DIMENSIONS: u32 = 0x8cd9;
const UNSUPPORTED: u32 = 0x8cdd;
const RGBA4: u32 = 0x8056;
const TEXTURE_2D: u32 = 0x0de1;
const MAX_NAMES: usize = 65_536;
const MAX_SIZE: i32 = 4096;
const MAX_STORAGE: usize = 128 * 1024 * 1024;

#[derive(Clone, Debug)]
struct Names<T> {
    next: u32,
    objects: HashMap<u32, Option<T>>,
}

impl<T> Default for Names<T> {
    fn default() -> Self {
        Self {
            next: 0,
            objects: HashMap::new(),
        }
    }
}

impl<T> Names<T> {
    fn generate(&mut self, n: i32, ptr: u64, memory: &mut GuestMemory) -> Result<(), u32> {
        let n = usize::try_from(n).map_err(|_| VALUE)?;
        if n == 0 {
            return Ok(());
        }
        if n + self.objects.len() > MAX_NAMES {
            return Err(OOM);
        }
        if ptr == 0 || !memory.is_mapped(ptr, n as u64 * 4) {
            return Err(OP);
        }
        let mut next = self.next;
        let mut names = Vec::with_capacity(n);
        while names.len() < n {
            next = next.checked_add(1).ok_or(OOM)?;
            if !self.objects.contains_key(&next) {
                names.push(next);
            }
        }
        let bytes: Vec<u8> = names.iter().copied().flat_map(u32::to_le_bytes).collect();
        memory.write_bytes(ptr, &bytes).map_err(|_| OP)?;
        self.objects
            .extend(names.into_iter().map(|name| (name, None)));
        self.next = next;
        Ok(())
    }

    fn bind(&mut self, name: u32, make: impl FnOnce() -> T) -> Result<(), u32> {
        if name != 0 {
            if self.objects.len() >= MAX_NAMES && !self.objects.contains_key(&name) {
                return Err(OOM);
            }
            self.objects
                .entry(name)
                .or_default()
                .get_or_insert_with(make);
        }
        Ok(())
    }

    fn get(&self, name: u32) -> Option<&T> {
        self.objects.get(&name)?.as_ref()
    }

    fn remove(&mut self, name: u32) -> Option<T> {
        self.objects.remove(&name).flatten()
    }
}

pub(super) fn delete_names(n: i32, ptr: u64, memory: &GuestMemory) -> Result<Vec<u32>, u32> {
    let n = usize::try_from(n).map_err(|_| VALUE)?;
    if n == 0 {
        return Ok(Vec::new());
    }
    if n > MAX_NAMES {
        return Err(OOM);
    }
    if ptr == 0 {
        return Err(OP);
    }
    let bytes = memory.read_bytes(ptr, n * 4).map_err(|_| OP)?;
    Ok(bytes
        .chunks_exact(4)
        .map(|p| u32::from_le_bytes(p.try_into().unwrap()))
        .collect())
}

fn format_info(format: u32) -> Option<([u32; 6], usize)> {
    // Red, green, blue, alpha, depth, stencil bits; bytes per pixel.
    Some(match format {
        RGBA4 => ([4, 4, 4, 4, 0, 0], 2),
        0x8057 => ([5, 5, 5, 1, 0, 0], 2),  // RGB5_A1
        0x8d62 => ([5, 6, 5, 0, 0, 0], 2),  // RGB565
        0x81a5 => ([0, 0, 0, 0, 16, 0], 2), // DEPTH_COMPONENT16
        0x88f0 => ([0, 0, 0, 0, 24, 8], 4), // DEPTH24_STENCIL8_OES
        0x8d48 => ([0, 0, 0, 0, 0, 8], 1),  // STENCIL_INDEX8
        _ => return None,
    })
}

#[derive(Debug)]
struct Renderbuffer {
    id: RenderbufferId,
    size: [u32; 2],
    format: u32,
    bits: [u32; 6],
    storage: usize,
    depth: super::depth::Depth,
    budget: Arc<Mutex<usize>>,
}

impl Renderbuffer {
    fn new(id: RenderbufferId, budget: Arc<Mutex<usize>>) -> Self {
        Self {
            id,
            size: [0; 2],
            format: RGBA4,
            bits: [0; 6],
            storage: 0,
            depth: Default::default(),
            budget,
        }
    }

    fn allocate(&mut self, format: u32, w: i32, h: i32) -> Result<(), u32> {
        let (bits, stride) = format_info(format).ok_or(ENUM)?;
        if !(0..=MAX_SIZE).contains(&w) || !(0..=MAX_SIZE).contains(&h) {
            return Err(VALUE);
        }
        // Reserve the actual f32 depth storage in the renderbuffer budget.
        let stride = if bits[4] != 0 {
            4 + usize::from(bits[5] != 0)
        } else {
            stride
        };
        let count = w as usize * h as usize * stride;
        let mut budget = self.budget.lock().unwrap();
        let used = *budget - self.storage + count;
        if used > MAX_STORAGE {
            return Err(OOM);
        }
        self.storage = count;
        self.depth = Default::default();
        self.format = format;
        self.bits = bits;
        self.size = [w as u32, h as u32];
        *budget = used;
        Ok(())
    }

    fn parameter(&self, name: u32) -> Result<u32, u32> {
        match name {
            0x8d42 => Ok(self.size[0]),
            0x8d43 => Ok(self.size[1]),
            0x8d44 => Ok(self.format),
            0x8d50..=0x8d55 => Ok(self.bits[(name - 0x8d50) as usize]),
            _ => Err(ENUM),
        }
    }
}

impl Drop for Renderbuffer {
    fn drop(&mut self) {
        *self.budget.lock().unwrap() -= self.storage;
    }
}

#[path = "framebuffers_gpu_pending.rs"]
mod gpu_pending;

#[derive(Debug)]
struct TextureImage {
    internal: u32,
    pixels: Arc<Texture>,
    pending: gpu_pending::Pending,
}

type TextureRef = Arc<Mutex<Option<TextureImage>>>;
type RenderbufferRef = Arc<Mutex<Renderbuffer>>;

#[derive(Clone, Debug)]
enum Attachment {
    Renderbuffer(RenderbufferRef),
    Texture(TextureRef),
}

impl Attachment {
    fn size_for_slot(&self, slot: usize) -> Option<[u32; 2]> {
        let size = match self {
            Self::Renderbuffer(image) => {
                let image = image.lock().unwrap();
                // Each format in this subset is color, depth, or stencil.
                if image.bits[[0, 4, 5][slot]] == 0 {
                    return None;
                }
                image.size
            }
            Self::Texture(texture) => {
                let texture = texture.lock().unwrap();
                let image = texture.as_ref()?;
                if slot != 0 || !matches!(image.internal, 0x1907 | 0x1908) {
                    return None;
                }
                let [w, h] = image.pixels.size;
                [u32::try_from(w).ok()?, u32::try_from(h).ok()?]
            }
        };
        (size[0] != 0 && size[1] != 0).then_some(size)
    }
}

#[derive(Clone, Debug, Default)]
struct Framebuffer {
    attachments: [Option<Attachment>; 3],
}

impl Framebuffer {
    fn status(&self, window_color_size: Option<[u32; 2]>) -> u32 {
        // Check attachment validity before size consistency.
        let mut sizes = [None; 3];
        for (i, attached) in self.attachments.iter().enumerate() {
            if let Some(image) = attached {
                let actual = if i == 0 && matches!(image, Attachment::Renderbuffer(_)) {
                    window_color_size.or_else(|| image.size_for_slot(i))
                } else {
                    image.size_for_slot(i)
                };
                let Some(size) = actual else {
                    return INCOMPLETE_ATTACHMENT;
                };
                sizes[i] = Some(size);
            }
        }
        let mut sizes = sizes.into_iter().flatten();
        let Some(first) = sizes.next() else {
            return MISSING_ATTACHMENT;
        };
        if sizes.any(|size| size != first) {
            return INCOMPLETE_DIMENSIONS;
        }
        let color_texture = matches!(self.attachments[0], Some(Attachment::Texture(_)))
            && (self.attachments[2].is_none()
                || matches!(
                    (&self.attachments[1], &self.attachments[2]),
                    (Some(Attachment::Renderbuffer(d)),Some(Attachment::Renderbuffer(s))) if Arc::ptr_eq(d,s)
                ));
        let plain_window = window_color_size.is_some()
            && self.attachments[1].is_none()
            && self.attachments[2].is_none();
        if color_texture || plain_window {
            COMPLETE
        } else {
            UNSUPPORTED
        }
    }

    fn pending_renderbuffer(&self) -> bool {
        matches!(&self.attachments[0], Some(Attachment::Renderbuffer(r)) if r.lock().unwrap().size == [0; 2])
    }
}

/// A complete single-color texture framebuffer. The handle is stable across
/// GL object names and receives an independent snapshot only when needed.
pub(super) struct ColorTarget(TextureRef, Option<RenderbufferRef>);

impl ColorTarget {
    // A fullscreen fog gradient is constant across each scanline.
    pub(super) fn background(&self, colors: [[f32; 4]; 2]) {
        let [lo, hi] = super::depth::display_fog(colors);
        let mut cell = self.0.lock().unwrap();
        let image = cell.as_mut().unwrap();
        image.pending = Default::default();
        let [w, h] = image.pixels.size;
        let pixels = &mut Arc::make_mut(&mut image.pixels).rgba;
        for (y, row) in pixels.chunks_exact_mut(4 * w).enumerate() {
            let t = (y as f32 + 0.5) / h as f32;
            let color: [u8; 4] = std::array::from_fn(|k| {
                if k == 3 {
                    255
                } else {
                    ((lo[k] + (hi[k] - lo[k]) * t) * 255.).round() as u8
                }
            });
            for pixel in row.chunks_exact_mut(4) {
                pixel.copy_from_slice(&color);
            }
        }
    }

    pub(super) fn has_depth(&self) -> bool {
        self.1.is_some()
    }

    pub(super) fn clear_stencil(&self, value: u8) {
        if let Some(depth) = &self.1 {
            depth.lock().unwrap().depth.clear_stencil(value);
        }
    }

    pub(super) fn clear_depth(&self) {
        if let Some(depth) = &self.1 {
            depth.lock().unwrap().depth.reset();
        }
    }

    pub(super) fn with_depth(
        &self,
        source: Option<&Arc<Texture>>,
        draw: impl FnOnce(&mut super::depth::Depth, &mut [u8]) -> bool,
    ) -> bool {
        let Some(depth) = &self.1 else {
            return false;
        };
        let mut cell = self.0.lock().unwrap();
        let image = cell.as_mut().unwrap();
        if source.is_some_and(|s| Arc::ptr_eq(s, &image.pixels)) {
            return false;
        }
        gpu_pending::flush(image);
        draw(
            &mut depth.lock().unwrap().depth,
            &mut Arc::make_mut(&mut image.pixels).rgba,
        )
    }

    pub(super) fn size(&self) -> [usize; 2] {
        self.0.lock().unwrap().as_ref().unwrap().pixels.size
    }

    pub(super) fn clear(&self, rgba: [f32; 4], scissor: Option<[i32; 4]>) {
        let color = rgba.map(|x| (x * 255.).round() as u8);
        let mut cell = self.0.lock().unwrap();
        let image = cell.as_mut().unwrap();
        if scissor.is_none() {
            image.pending = gpu_pending::Pending::default();
        } else {
            gpu_pending::flush(image);
        }
        super::offscreen::clear(
            Arc::make_mut(&mut image.pixels),
            image.internal == 0x1907,
            color,
            scissor,
        );
    }

    pub(super) fn render(
        &self,
        vertices: &[wineglass_graphics::scene::Vertex],
        owned_source: Option<&Arc<Texture>>,
        sampler: Option<super::offscreen::Sampler<'_>>,
        blend: Option<(u32, u32)>,
        scissor: Option<[i32; 4]>,
        cull: bool,
    ) -> Result<bool, (u32, &'static str)> {
        let mut cell = self.0.lock().unwrap();
        let image = cell.as_mut().unwrap();
        if sampler
            .as_ref()
            .is_some_and(|s| std::ptr::eq(s.texture, image.pixels.as_ref()))
        {
            return Err((OP, "draw samples its own framebuffer attachment"));
        }
        if gpu_pending::enabled()
            && gpu_pending::queue(image, vertices, owned_source, sampler, blend, scissor, cull)?
        {
            return Ok(false);
        }
        gpu_pending::flush(image);
        super::offscreen::render(
            Arc::make_mut(&mut image.pixels),
            image.internal == 0x1907,
            vertices,
            sampler,
            blend,
            scissor,
            cull,
        )
    }
}

#[derive(Clone, Debug, Default)]
pub(super) struct Framebuffers {
    framebuffers: Names<Framebuffer>,
    renderbuffers: Names<RenderbufferRef>,
    next_renderbuffer_generation: u64,
    textures_2d: HashMap<u32, TextureRef>,
    budget: Arc<Mutex<usize>>,
}

impl Framebuffers {
    pub(super) fn warm_gpu_if_enabled() {
        gpu_pending::warmup();
    }
    /// Record a successful nonzero GL_TEXTURE_2D bind, before image definition.
    pub(super) fn note_texture_2d(&mut self, name: u32) -> Result<(), u32> {
        if name != 0 {
            if self.textures_2d.len() >= MAX_NAMES && !self.textures_2d.contains_key(&name) {
                return Err(OOM);
            }
            self.textures_2d.entry(name).or_default();
        }
        Ok(())
    }

    pub(super) fn try_produce_resident_effect(
        &self,
        name: u32,
        effect: &wineglass_graphics::vulkan_rgba_batch::ResidentSampleEffect,
        wave: super::offscreen::ShockLine,
    ) -> Option<std::sync::Arc<wineglass_graphics::resident_present::ResidentGuestImage>> {
        if !gpu_pending::enabled() {
            return None;
        }
        let slot = self.textures_2d.get(&name)?.lock().unwrap();
        gpu_pending::produce_resident(slot.as_ref()?, Some((effect, wave)))
    }

    pub(super) fn try_produce_resident_plain(
        &self,
        name: u32,
    ) -> Option<std::sync::Arc<wineglass_graphics::resident_present::ResidentGuestImage>> {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*ON.get_or_init(|| {
            std::env::var("WINEGLASS_EXPERIMENTAL_RESIDENT_PLAIN").as_deref() == Ok("1")
        }) || !gpu_pending::enabled()
        {
            return None;
        }
        let slot = self.textures_2d.get(&name)?.lock().unwrap();
        gpu_pending::produce_resident(slot.as_ref()?, None)
    }

    pub(super) fn try_bake_pending_effect(
        &self,
        name: u32,
        effect: &wineglass_graphics::vulkan_rgba_batch::ResidentSampleEffect,
    ) -> Option<Arc<Texture>> {
        static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*ENABLED
            .get_or_init(|| std::env::var("WINEGLASS_VULKAN_RESIDENT_EFFECT").as_deref() == Ok("1"))
            || !gpu_pending::enabled()
        {
            return None;
        }
        let slot = self.textures_2d.get(&name)?.lock().unwrap();
        gpu_pending::bake_effect(slot.as_ref()?, effect).map(Arc::new)
    }

    /// Read metadata without forcing a queued offscreen readback.
    pub(super) fn texture_dimensions(&self, name: u32) -> Option<[usize; 2]> {
        let slot = self.textures_2d.get(&name)?.lock().unwrap();
        Some(slot.as_ref()?.pixels.size)
    }

    pub(super) fn texture(&self, name: u32) -> Option<Arc<Texture>> {
        let mut slot = self.textures_2d.get(&name)?.lock().unwrap();
        let image = slot.as_mut()?;
        gpu_pending::flush(image);
        Some(image.pixels.clone())
    }

    pub(super) fn renderbuffer_id(&self, name: u32) -> Option<RenderbufferId> {
        Some(self.renderbuffers.get(name)?.lock().unwrap().id)
    }

    pub(super) fn color_renderbuffer(&self, fb: u32) -> Option<RenderbufferId> {
        match self.framebuffers.get(fb)?.attachments[0].as_ref()? {
            Attachment::Renderbuffer(r) => Some(r.lock().unwrap().id),
            _ => None,
        }
    }

    pub(super) fn color_target(
        &self,
        fb: u32,
        window_size: Option<[u32; 2]>,
    ) -> Result<Option<ColorTarget>, u32> {
        if fb == 0 {
            return Ok(None);
        }
        let framebuffer = self.framebuffers.get(fb).ok_or(0x506u32)?;
        // A renderbuffer selected for the initial EAGL present has not yet
        // been identified on older guests. Keep their existing window path;
        // never infer that a texture or an allocated offscreen buffer is it.
        if window_size.is_some() || framebuffer.pending_renderbuffer() {
            return Ok(None);
        }
        if framebuffer.status(None) != COMPLETE {
            return Err(0x506);
        }
        match framebuffer.attachments[0].as_ref() {
            Some(Attachment::Texture(image)) => Ok(Some(ColorTarget(
                image.clone(),
                match &framebuffer.attachments[1] {
                    Some(Attachment::Renderbuffer(r)) => Some(r.clone()),
                    _ => None,
                },
            ))),
            _ => Err(0x506),
        }
    }

    /// Keep a reference to the real level-zero image after a successful upload.
    pub(super) fn texture_image_2d(&mut self, name: u32, internal: u32, image: Arc<Texture>) {
        if let Some(slot) = self.textures_2d.get(&name) {
            *slot.lock().unwrap() = Some(TextureImage {
                internal,
                pixels: image,
                pending: gpu_pending::Pending::default(),
            });
        }
    }

    pub(super) fn delete_texture(&mut self, name: u32, bound_fb: u32) {
        if let Some(image) = self.textures_2d.remove(&name) {
            self.detach_current(
                bound_fb,
                |a| matches!(a, Attachment::Texture(t) if Arc::ptr_eq(t, &image)),
            );
        }
    }

    fn detach_current(&mut self, fb: u32, matches: impl Fn(&Attachment) -> bool) {
        // Only the currently bound FB is detached by deletion. Unbound FBs
        // retain a reference to the old object, even if its name is reused.
        if let Some(Some(fb)) = self.framebuffers.objects.get_mut(&fb) {
            for attachment in &mut fb.attachments {
                if attachment.as_ref().is_some_and(&matches) {
                    *attachment = None;
                }
            }
        }
    }

    fn attach(&mut self, fb: u32, slot: usize, image: Option<Attachment>) -> Result<(), u32> {
        let target = self
            .framebuffers
            .objects
            .get_mut(&fb)
            .and_then(Option::as_mut)
            .ok_or(OP)?;
        target.attachments[slot] = image;
        Ok(())
    }
}

fn attachment_slot(attachment: u32) -> Result<usize, u32> {
    match attachment {
        0x8ce0 => Ok(0), // COLOR_ATTACHMENT0
        0x8d00 => Ok(1), // DEPTH_ATTACHMENT
        0x8d20 => Ok(2), // STENCIL_ATTACHMENT
        _ => Err(ENUM),
    }
}

fn target(value: u32, expected: u32) -> Result<(), u32> {
    if value == expected {
        Ok(())
    } else {
        Err(ENUM)
    }
}

fn execute(ctx: &mut Context, op: &str, args: [u64; 8], mem: &mut GuestMemory) -> Result<u64, u32> {
    let [a, b, c, d, e, ..] = args;
    let a = a as u32;
    let bound_fb = ctx.bound_framebuffer();
    let bound_rb = ctx.bound.get(&RENDERBUFFER).copied().unwrap_or(0);
    let window_size = ctx.window_attachment_size();
    let state = &mut ctx.framebuffers;
    match op {
        "glGenFramebuffers" => state.framebuffers.generate(a as i32, b, mem)?,
        "glGenRenderbuffers" => state.renderbuffers.generate(a as i32, b, mem)?,
        "glBindFramebuffer" => {
            target(a, FRAMEBUFFER)?;
            state.framebuffers.bind(b as u32, Framebuffer::default)?;
            ctx.bound.insert(FRAMEBUFFER, b as u32);
        }
        "glBindRenderbuffer" => {
            target(a, RENDERBUFFER)?;
            let name = b as u32;
            if name != 0 && state.renderbuffers.get(name).is_none() {
                let budget = state.budget.clone();
                let generation = state
                    .next_renderbuffer_generation
                    .checked_add(1)
                    .ok_or(OOM)?;
                state.renderbuffers.bind(name, || {
                    Arc::new(Mutex::new(Renderbuffer::new(
                        RenderbufferId { name, generation },
                        budget,
                    )))
                })?;
                state.next_renderbuffer_generation = generation;
            }
            ctx.bound.insert(RENDERBUFFER, name);
        }
        "glDeleteFramebuffers" => {
            for name in delete_names(a as i32, b, mem)? {
                state.framebuffers.remove(name);
                if name == bound_fb {
                    ctx.bound.insert(FRAMEBUFFER, 0);
                }
            }
        }
        "glDeleteRenderbuffers" => {
            for name in delete_names(a as i32, b, mem)? {
                if let Some(image) = ctx.framebuffers.renderbuffers.remove(name) {
                    let id = image.lock().unwrap().id;
                    ctx.forget_window_renderbuffer(id);
                    ctx.framebuffers.detach_current(
                        bound_fb,
                        |a| matches!(a, Attachment::Renderbuffer(r) if Arc::ptr_eq(r, &image)),
                    );
                    if name == bound_rb {
                        ctx.bound.insert(RENDERBUFFER, 0);
                    }
                }
            }
        }
        "glIsFramebuffer" => return Ok(state.framebuffers.get(a).is_some() as u64),
        "glIsRenderbuffer" => return Ok(state.renderbuffers.get(a).is_some() as u64),
        "glRenderbufferStorage" => {
            target(a, RENDERBUFFER)?;
            let store = state.renderbuffers.get(bound_rb).ok_or(OP)?;
            let id = {
                let mut store = store.lock().unwrap();
                store.allocate(b as u32, c as i32, d as i32)?;
                store.id
            };
            ctx.forget_window_renderbuffer(id);
        }
        "glGetRenderbufferParameteriv" => {
            target(a, RENDERBUFFER)?;
            let value = match ctx.window_renderbuffer_parameter(b as u32) {
                Ok(value) => value,
                Err(_) => ctx
                    .framebuffers
                    .renderbuffers
                    .get(bound_rb)
                    .ok_or(OP)?
                    .lock()
                    .unwrap()
                    .parameter(b as u32)?,
            };
            if c == 0 {
                return Err(OP);
            }
            mem.write_u32(c, value).map_err(|_| OP)?;
        }
        "glFramebufferRenderbuffer" => {
            target(a, FRAMEBUFFER)?;
            target(c as u32, RENDERBUFFER)?;
            let slot = attachment_slot(b as u32)?;
            let image = if d as u32 == 0 {
                None
            } else {
                Some(Attachment::Renderbuffer(
                    state.renderbuffers.get(d as u32).ok_or(OP)?.clone(),
                ))
            };
            state.attach(bound_fb, slot, image)?;
        }
        "glFramebufferTexture2D" => {
            target(a, FRAMEBUFFER)?;
            target(c as u32, TEXTURE_2D)?;
            let slot = attachment_slot(b as u32)?;
            if e as i32 != 0 {
                return Err(VALUE);
            }
            let image = if d as u32 == 0 {
                None
            } else {
                Some(Attachment::Texture(
                    state.textures_2d.get(&(d as u32)).ok_or(OP)?.clone(),
                ))
            };
            state.attach(bound_fb, slot, image)?;
        }
        "glCheckFramebufferStatus" => {
            target(a, FRAMEBUFFER)?;
            // The one retained window surface is the real default framebuffer.
            return Ok(if bound_fb == 0 {
                COMPLETE
            } else {
                state
                    .framebuffers
                    .get(bound_fb)
                    .ok_or(OP)?
                    .status(window_size)
            } as u64);
        }
        _ => return Err(ENUM),
    }
    Ok(0)
}

pub(super) fn install(reg: &mut StubRegistry, state: Arc<Mutex<FrameworkState>>) {
    for op in [
        "glGenFramebuffers",
        "glBindFramebuffer",
        "glDeleteFramebuffers",
        "glIsFramebuffer",
        "glGenRenderbuffers",
        "glBindRenderbuffer",
        "glDeleteRenderbuffers",
        "glIsRenderbuffer",
        "glRenderbufferStorage",
        "glGetRenderbufferParameteriv",
        "glFramebufferRenderbuffer",
        "glFramebufferTexture2D",
        "glCheckFramebufferStatus",
    ] {
        let state = state.clone();
        reg.register(
            op,
            stub_handler(move |a, mem, _| {
                let mut framework = state.lock().unwrap();
                let id = framework.current_context;
                if id == 0 {
                    return StubOutcome::Return(0);
                }
                let context = framework.gl.entry(id).or_default();
                match execute(context, op, a.args, mem) {
                    Ok(value) => StubOutcome::Return(value),
                    Err(code) => {
                        context.fail(code);
                        StubOutcome::Return(0)
                    }
                }
            }),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gl(ctx: &mut Context, mem: &mut GuestMemory, op: &str, values: &[u32]) -> Result<u64, u32> {
        let mut args = [0; 8];
        for (i, &v) in values.iter().enumerate() {
            args[i] = v as u64;
        }
        execute(ctx, op, args, mem)
    }

    fn status(ctx: &mut Context, mem: &mut GuestMemory) -> u64 {
        gl(ctx, mem, "glCheckFramebufferStatus", &[FRAMEBUFFER]).unwrap()
    }

    #[test]
    fn checks_actual_renderbuffer_images_and_dimensions() {
        let mut ctx = Context::default();
        let mut mem = GuestMemory::new();
        mem.map_region(0x1000, 0x100);
        assert_eq!(status(&mut ctx, &mut mem), 0x8cd5);
        gl(&mut ctx, &mut mem, "glBindFramebuffer", &[FRAMEBUFFER, 7]).unwrap();
        assert_eq!(status(&mut ctx, &mut mem), 0x8cd7);
        let color = [FRAMEBUFFER, 0x8ce0, RENDERBUFFER, 22];
        assert_eq!(
            gl(&mut ctx, &mut mem, "glFramebufferRenderbuffer", &color),
            Err(0x502)
        );
        gl(
            &mut ctx,
            &mut mem,
            "glBindRenderbuffer",
            &[RENDERBUFFER, 22],
        )
        .unwrap();
        gl(&mut ctx, &mut mem, "glFramebufferRenderbuffer", &color).unwrap();
        assert_eq!(status(&mut ctx, &mut mem), 0x8cd6);
        gl(
            &mut ctx,
            &mut mem,
            "glRenderbufferStorage",
            &[RENDERBUFFER, 0x8056, 32, 24],
        )
        .unwrap();
        assert_eq!(status(&mut ctx, &mut mem), 0x8cdd); // No offscreen renderer.
        for (pname, value) in [
            (0x8d42, 32),
            (0x8d43, 24),
            (0x8d44, 0x8056),
            (0x8d50, 4),
            (0x8d54, 0),
        ] {
            gl(
                &mut ctx,
                &mut mem,
                "glGetRenderbufferParameteriv",
                &[RENDERBUFFER, pname, 0x1000],
            )
            .unwrap();
            assert_eq!(mem.read_u32(0x1000).unwrap(), value);
        }
        gl(
            &mut ctx,
            &mut mem,
            "glBindRenderbuffer",
            &[RENDERBUFFER, 23],
        )
        .unwrap();
        gl(
            &mut ctx,
            &mut mem,
            "glRenderbufferStorage",
            &[RENDERBUFFER, 0x81a5, 31, 24],
        )
        .unwrap();
        gl(
            &mut ctx,
            &mut mem,
            "glFramebufferRenderbuffer",
            &[FRAMEBUFFER, 0x8d00, RENDERBUFFER, 23],
        )
        .unwrap();
        assert_eq!(status(&mut ctx, &mut mem), 0x8cd9);
        gl(
            &mut ctx,
            &mut mem,
            "glRenderbufferStorage",
            &[RENDERBUFFER, 0x81a5, 32, 24],
        )
        .unwrap();
        assert_eq!(status(&mut ctx, &mut mem), 0x8cdd);
        assert_eq!(
            gl(
                &mut ctx,
                &mut mem,
                "glRenderbufferStorage",
                &[RENDERBUFFER, 0x81a5, u32::MAX, 24]
            ),
            Err(0x501)
        );
        assert_eq!(status(&mut ctx, &mut mem), 0x8cdd); // Invalid call kept the image.
    }

    #[test]
    fn texture_depth_targets_keep_occlusion_and_use_bottom_up_rows() {
        use super::super::depth::{render, Pass};
        use wineglass_graphics::scene::Vertex;
        let mut ctx = Context::default();
        let mut mem = GuestMemory::new();
        ctx.framebuffers.note_texture_2d(3).unwrap();
        ctx.framebuffers.texture_image_2d(
            3,
            0x1908,
            Arc::new(Texture {
                size: [4, 4],
                rgba: vec![0; 64],
            }),
        );
        gl(&mut ctx, &mut mem, "glBindFramebuffer", &[FRAMEBUFFER, 7]).unwrap();
        gl(
            &mut ctx,
            &mut mem,
            "glFramebufferTexture2D",
            &[FRAMEBUFFER, 0x8ce0, 0xde1, 3, 0],
        )
        .unwrap();
        gl(&mut ctx, &mut mem, "glBindRenderbuffer", &[RENDERBUFFER, 9]).unwrap();
        gl(
            &mut ctx,
            &mut mem,
            "glRenderbufferStorage",
            &[RENDERBUFFER, 0x88f0, 4, 4],
        )
        .unwrap();
        for slot in [0x8d00, 0x8d20] {
            gl(
                &mut ctx,
                &mut mem,
                "glFramebufferRenderbuffer",
                &[FRAMEBUFFER, slot, RENDERBUFFER, 9],
            )
            .unwrap();
        }
        assert_eq!(status(&mut ctx, &mut mem), COMPLETE as u64);
        let target = ctx.offscreen_target().unwrap().unwrap();
        target.background([[1., 0., 0., 1.], [0., 0., 1., 1.]]);
        let gradient = ctx.texture(3).unwrap();
        assert_eq!(&gradient.rgba[..4], &[223, 0, 32, 255]);
        assert_eq!(&gradient.rgba[48..52], &[32, 0, 223, 255]);
        target.clear([0.; 4], None);
        ctx.caps.insert(0x0b44);
        ctx.cull_face = 0x0405;
        let draw = |ctx: &mut Context, z, color| {
            let tri = [[0., 0.], [0., 1.], [1., 0.]].map(|pos| Vertex {
                pos,
                uv: [0.; 2],
                color,
            });
            assert!(render(
                ctx,
                &tri,
                [4, 4],
                &[[z, 1.]; 3],
                None,
                Pass::Opaque,
                None,
                [5., 0.05]
            ));
        };
        draw(&mut ctx, 0.2, [255, 0, 0, 255]);
        draw(&mut ctx, 0.6, [0, 255, 0, 255]);
        let first = ctx.texture(3).unwrap();
        assert_eq!(&first.rgba[48..52], &[255, 0, 0, 255]);
        assert_eq!(&first.rgba[12..16], &[0; 4]);
        ctx.clear(0x100).unwrap();
        draw(&mut ctx, 0.6, [0, 255, 0, 255]);
        assert_eq!(&ctx.texture(3).unwrap().rgba[48..52], &[0, 255, 0, 255]);
        assert_eq!(&first.rgba[48..52], &[255, 0, 0, 255]);
        assert!(ctx.back.is_empty());
    }

    #[test]
    fn texture_attachments_follow_object_lifetime_and_image_redefinition() {
        let mut ctx = Context::default();
        let mut mem = GuestMemory::new();
        ctx.framebuffers.note_texture_2d(3).unwrap();
        gl(&mut ctx, &mut mem, "glBindFramebuffer", &[FRAMEBUFFER, 7]).unwrap();
        let attachment = [FRAMEBUFFER, 0x8ce0, 0x0de1, 3, 0];
        gl(&mut ctx, &mut mem, "glFramebufferTexture2D", &attachment).unwrap();
        assert_eq!(status(&mut ctx, &mut mem), 0x8cd6);
        let image = Arc::new(Texture {
            size: [4, 8],
            rgba: vec![0; 4 * 8 * 4],
        });
        ctx.framebuffers.texture_image_2d(3, 0x1908, image.clone());
        assert_eq!(status(&mut ctx, &mut mem), 0x8cd5);
        ctx.framebuffers.texture_image_2d(3, 0x1906, image.clone());
        assert_eq!(status(&mut ctx, &mut mem), 0x8cd6);
        ctx.framebuffers.texture_image_2d(3, 0x1908, image.clone());
        gl(&mut ctx, &mut mem, "glBindFramebuffer", &[FRAMEBUFFER, 8]).unwrap();
        gl(&mut ctx, &mut mem, "glFramebufferTexture2D", &attachment).unwrap();
        ctx.framebuffers.delete_texture(3, 8);
        assert_eq!(status(&mut ctx, &mut mem), 0x8cd7);
        ctx.framebuffers.note_texture_2d(3).unwrap();
        ctx.framebuffers.texture_image_2d(3, 0x1906, image);
        gl(&mut ctx, &mut mem, "glBindFramebuffer", &[FRAMEBUFFER, 7]).unwrap();
        assert_eq!(status(&mut ctx, &mut mem), 0x8cd5); // Retained original image.
    }

    #[test]
    fn generation_and_deletion_use_checked_lists_and_correct_bindings() {
        let mut ctx = Context::default();
        let mut mem = GuestMemory::new();
        mem.map_region(0x1000, 0x100);
        mem.write_u32(0x10fc, 0xfeed_face).unwrap();
        assert_eq!(
            gl(&mut ctx, &mut mem, "glGenFramebuffers", &[2, 0x10fc]),
            Err(0x502)
        );
        assert_eq!(mem.read_u32(0x10fc).unwrap(), 0xfeed_face);
        gl(&mut ctx, &mut mem, "glGenFramebuffers", &[2, 0x1000]).unwrap();
        let (a, b) = (mem.read_u32(0x1000).unwrap(), mem.read_u32(0x1004).unwrap());
        assert_eq!((a, b), (1, 2));
        assert_eq!(gl(&mut ctx, &mut mem, "glIsFramebuffer", &[a]), Ok(0));
        gl(&mut ctx, &mut mem, "glBindFramebuffer", &[FRAMEBUFFER, a]).unwrap();
        assert_eq!(gl(&mut ctx, &mut mem, "glIsFramebuffer", &[a]), Ok(1));
        gl(&mut ctx, &mut mem, "glDeleteFramebuffers", &[2, 0x1000]).unwrap();
        assert_eq!(gl(&mut ctx, &mut mem, "glIsFramebuffer", &[a]), Ok(0));
        assert_eq!(status(&mut ctx, &mut mem), 0x8cd5);
    }
}

pub(super) fn set_live_resident_gpu(
    presenter: Option<std::sync::Arc<wineglass_graphics::resident_present::SharedPresentGpu>>,
) {
    gpu_pending::set_live_resident_gpu(presenter);
}
