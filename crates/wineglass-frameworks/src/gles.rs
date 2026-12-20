//! OpenGL ES 2 object state, scoped to the guest EAGLContext.
mod buffers;
mod draw;
mod draw_coverage_trace;
mod framebuffers;
mod glpolygonoffset;
mod lines;
mod mesh_shader;
mod offscreen;
mod pipeline;
mod present_log;
mod scissor_test;
mod texels;
mod texture_filter_modes;
#[cfg(test)]
mod texture_upload_tests;
mod vertex_arrays;
mod vertex_attributes;
#[allow(dead_code)]
mod window_drawable;
use super::*;
use wineglass_graphics::scene::{Draw, Texture};

const FRAMEBUFFER: u32 = 0x8d40;
const RENDERBUFFER: u32 = 0x8d41;
const COLOR_CLEAR_VALUE: u32 = 0x0c22;
const DEPTH_CLEAR_VALUE: u32 = 0x0b73;
const STENCIL_CLEAR_VALUE: u32 = 0x0b91;
const SCISSOR_BOX: u32 = 0x0c10;
use window_drawable::{DrawableExtent, RenderbufferId, WindowDrawables};
#[derive(Clone, Debug, Default)]
pub struct Context {
    next: u32,
    pipeline: pipeline::Pipeline,
    vaos: vertex_arrays::VertexArrays,
    buffers: buffers::Buffers,
    active: u32,
    textures: HashMap<u32, Arc<Texture>>,
    texture_units: HashMap<u32, u32>,
    unpack: u32,
    parameters: HashMap<(u32, u32), u32>,
    back: Vec<Draw>,
    back_vertices: usize,
    draw_diagnostic_logged: bool,
    coverage_trace: Option<draw_coverage_trace::Trace>,
    offscreen_cpu: Option<draw_coverage_trace::CpuTrace>,
    background: [f32; 4],
    pub front: Option<SceneNode>,
    caps: std::collections::HashSet<u32>,
    blend: (u32, u32),
    blend_set: bool,
    clear: [f32; 4],
    viewport: Option<[i32; 4]>,
    scaled_window_drawable: Option<DrawableExtent>,
    window_drawables: WindowDrawables,
    presented_window_color: Option<RenderbufferId>,
    framebuffers: framebuffers::Framebuffers,
    depth_func: u32,
    depth_mask: Option<bool>,
    depth_clear: Option<f32>,
    stencil_clear: u32,
    polygon_offset: glpolygonoffset::PolygonOffset,
    line_width: Option<f32>,
    scissor: Option<[i32; 4]>,
    bound: HashMap<u32, u32>,
    error: u32,
}

/// Per-upload logging costs a write to stderr (logcat on Android) for every
/// glTexImage2D; the env lookup is cached so the hot path reads one atomic.
pub(super) fn upload_trace_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("WINEGLASS_UI_TEXTURE_TRACE").is_some())
}

impl Context {
    /// Called only from the current EAGLContext's actual presentRenderbuffer:
    /// handler. Mere binding or resembling the screen dimensions is not proof.
    pub(super) fn observe_window_renderbuffer_present(&mut self, target: u32) -> bool {
        if target != RENDERBUFFER {
            return false;
        }
        let Some(color) = self.bound_renderbuffer() else {
            return false;
        };
        if self.attached_color_renderbuffer() != Some(color) {
            return false;
        }
        if self.presented_window_color != Some(color)
            && std::env::var_os("WINEGLASS_UI_TEXTURE_TRACE").is_some()
        {
            eprintln!(
                "[gles] window drawable confirmed by present: framebuffer={} renderbuffer={}",
                self.bound_framebuffer(),
                color.name
            );
        }
        self.presented_window_color = Some(color);
        true
    }

    /// The caller validates a rooted RGBA8 drawable layer and its owning view.
    pub(super) fn store_window_renderbuffer(
        &mut self,
        target: u32,
        layer: u64,
        view: u64,
        logical: [f32; 2],
        scale: f64,
    ) -> bool {
        if target != RENDERBUFFER {
            return false;
        }
        let Some(id) = self.bound_renderbuffer() else {
            return false;
        };
        self.window_drawables
            .store_rgba8(id, layer, view, logical, scale)
            .is_ok()
    }

    pub(super) fn set_window_drawable_metrics(&mut self, metrics: Option<([f32; 2], f64)>) {
        self.scaled_window_drawable =
            metrics.and_then(|(logical, scale)| DrawableExtent::new(logical, scale).ok());
    }

    fn bound_framebuffer(&self) -> u32 {
        self.bound.get(&FRAMEBUFFER).copied().unwrap_or(0)
    }

    fn bound_renderbuffer(&self) -> Option<RenderbufferId> {
        self.framebuffers
            .renderbuffer_id(*self.bound.get(&RENDERBUFFER)?)
    }

    fn attached_color_renderbuffer(&self) -> Option<RenderbufferId> {
        self.framebuffers
            .color_renderbuffer(self.bound_framebuffer())
    }

    fn active_window_drawable(&self) -> Option<DrawableExtent> {
        let framebuffer = self.bound_framebuffer();
        if framebuffer == 0 {
            return self
                .scaled_window_drawable
                .filter(|extent| extent.scale > 1.);
        }
        let color = self.attached_color_renderbuffer()?;
        if let Some(window) = self
            .window_drawables
            .extent_for_draw(framebuffer, Some(color))
        {
            return (window.scale > 1.).then_some(window);
        }
        if self.presented_window_color == Some(color) {
            return self
                .scaled_window_drawable
                .filter(|extent| extent.scale > 1.);
        }
        None
    }

    fn window_attachment_size(&self) -> Option<[u32; 2]> {
        let color = self.attached_color_renderbuffer()?;
        if let Some(drawable) = self.window_drawables.presentable(color) {
            return Some(drawable.extent.pixels);
        }
        (self.presented_window_color == Some(color)).then_some(self.scaled_window_drawable?.pixels)
    }

    fn forget_window_renderbuffer(&mut self, id: RenderbufferId) {
        self.window_drawables.delete_renderbuffer(id);
        if self.presented_window_color == Some(id) {
            self.presented_window_color = None;
        }
    }

    fn texture(&self, name: u32) -> Option<Arc<Texture>> {
        self.framebuffers
            .texture(name)
            .or_else(|| self.textures.get(&name).cloned())
    }

    fn clear(&mut self, mask: u32) -> Result<(), u32> {
        if mask & !0x4500 != 0 {
            return Err(0x500);
        }
        if let Some(target) = self.offscreen_target()? {
            if mask & 0x4000 != 0 {
                let started = draw_coverage_trace::cpu_start();
                target.clear(self.clear, self.scissor_rect());
                if let Some(started) = started {
                    let elapsed = started.elapsed();
                    self.offscreen_cpu
                        .get_or_insert_with(Default::default)
                        .record_clear(started, elapsed, target.size());
                }
            }
        } else if mask & 0x4000 != 0 {
            self.back.clear();
            self.back_vertices = 0;
            self.background = self.clear;
            if let Some(trace) = self.coverage_trace.as_mut() {
                trace.clear_window();
            }
        }
        Ok(())
    }

    fn offscreen_target(&self) -> Result<Option<framebuffers::ColorTarget>, u32> {
        self.framebuffers
            .color_target(self.bound_framebuffer(), self.window_attachment_size())
    }

    fn scissor_rect(&self) -> Option<[i32; 4]> {
        self.scissor.filter(|_| self.caps.contains(&0x0c11))
    }

    fn window_renderbuffer_parameter(&self, pname: u32) -> Result<u32, u32> {
        let id = self.bound_renderbuffer().ok_or(0x502u32)?;
        if let Some(drawable) = self.window_drawables.presentable(id) {
            return drawable.renderbuffer_parameter(pname).ok_or(0x500u32);
        }
        if self.presented_window_color == Some(id) {
            if let Some(extent) = self.scaled_window_drawable {
                // A proven window presentation supplies geometry, but not
                // the allocation format or component sizes of an unseen store.
                return match pname {
                    0x8d42 => Ok(extent.pixels[0]),
                    0x8d43 => Ok(extent.pixels[1]),
                    _ => Err(0x500),
                };
            }
        }
        Err(0x502)
    }

    fn draw_pixel_extent(&self, screen: (f32, f32)) -> (f32, f32) {
        if let Ok(Some(target)) = self.offscreen_target() {
            let [w, h] = target.size();
            return (w as f32, h as f32);
        }
        self.active_window_drawable().map_or(screen, |extent| {
            (extent.pixels[0] as f32, extent.pixels[1] as f32)
        })
    }

    pub fn present(&mut self, screen: (f32, f32)) {
        framebuffers::Framebuffers::warm_gpu_if_enabled();
        let (width, height) = self
            .active_window_drawable()
            .map_or(screen, |extent| (extent.logical[0], extent.logical[1]));
        let draws = std::mem::take(&mut self.back);
        if draw_coverage_trace::enabled() {
            self.coverage_trace
                .get_or_insert_with(Default::default)
                .present(draws.len());
        }
        if let Some(trace) = self.offscreen_cpu.as_mut() {
            trace.present();
        }
        self.back_vertices = 0;
        present_log::note_present(draws.len(), width, height);
        self.front = Some(SceneNode::Surface {
            frame: Rect {
                x: 0.,
                y: 0.,
                width,
                height,
            },
            clear: self.background,
            draws: Arc::new(draws),
        });
    }

    fn upload(&mut self, args: [u32; 8], ptr: u64, mem: &GuestMemory) -> Option<[u64; 2]> {
        let [target, level, internal, w, h, border, format, ty] = args;
        if target != 0x0de1 {
            self.fail(0x500);
            return None;
        }
        if border != 0 {
            self.fail(0x501);
            return None;
        }
        if level != 0 || w == 0 || h == 0 || w > 4096 || h > 4096 {
            self.fail(0x501);
            return None;
        }
        let encoding = match texels::Encoding::from_gl(format, ty) {
            Ok(encoding) => encoding,
            Err(error) => {
                self.fail(error);
                return None;
            }
        };
        let n = encoding.bytes();
        let id = self.texture_units.get(&self.active).copied().unwrap_or(0);
        let align = if self.unpack == 0 { 4 } else { self.unpack };
        let Some(rgba) =
            encoding.read(w, h, align, ptr, |addr, len| mem.read_bytes(addr, len).ok())
        else {
            self.fail(0x502);
            return None;
        };
        let image = Arc::new(Texture {
            size: [w as usize, h as usize],
            rgba,
        });
        if id == 0 {
            self.textures.insert(0, image);
        } else {
            self.framebuffers.texture_image_2d(id, internal, image);
        }
        if upload_trace_enabled() {
            eprintln!("[gles] texture {id} uploaded {w}x{h}");
        }
        let pixels = u64::from(w) * u64::from(h);
        Some([if ptr == 0 { 0 } else { pixels * u64::from(n) }, pixels * 4])
    }
    fn fail(&mut self, code: u32) {
        if self.error == 0 {
            self.error = code;
        }
    }
    fn generate(&mut self, n: i32, ptr: u64, mem: &mut GuestMemory) {
        if n < 0 {
            self.fail(0x501);
            return;
        }
        if n > 65536 || self.next.checked_add(n as u32).is_none() {
            self.fail(0x505);
            return;
        }
        for i in 0..n as u64 {
            self.next += 1;
            if mem.write_u32(ptr.wrapping_add(i * 4), self.next).is_err() {
                self.fail(0x502);
                break;
            }
        }
    }
}

pub fn install(reg: &mut StubRegistry, state: Arc<Mutex<FrameworkState>>) {
    pipeline::install(reg, state.clone());
    vertex_arrays::install(reg, state.clone());
    buffers::install(reg, state.clone());
    vertex_attributes::install(reg, state.clone());
    draw::install(reg, state.clone());
    framebuffers::install(reg, state.clone());
    for name in [
        "glEnable",
        "glDisable",
        "glIsEnabled",
        "glBlendFunc",
        "glDepthFunc",
        "glDepthMask",
        "glClearDepthf",
        "glClearStencil",
        "glLineWidth",
        "glViewport",
        "glScissor",
        "glClearColor",
        "glClear",
        "glActiveTexture",
        "glBindTexture",
        "glTexImage2D",
        "glTexParameteri",
        "glGenTextures",
        "glPixelStorei",
        "glDeleteTextures",
        "glGetString",
        "glGetIntegerv",
        "glGetFloatv",
        "glGetError",
    ] {
        let st = state.clone();
        reg.register(
            name,
            stub_handler(move |a, mem, _| {
                let mut g = st.lock().unwrap();
                let id = g.current_context;
                if id == 0 {
                    return StubOutcome::Return(0);
                }
                let arg = a.args.map(|v| v as u32);
                // Only query actual drawable geometry for an uninitialized
                // scissor box; named offscreen FBOs do not change this state.
                let default_scissor = (name == "glGetFloatv"
                    && arg[0] == SCISSOR_BOX
                    && g.gl.get(&id).and_then(|ctx| ctx.scissor).is_none())
                .then(|| {
                    if let Some(extent) = g
                        .window_drawable_metrics()
                        .and_then(|(logical, scale)| DrawableExtent::new(logical, scale).ok())
                    {
                        [0, 0, extent.pixels[0] as i32, extent.pixels[1] as i32]
                    } else {
                        let (w, h) = g.screen();
                        [0, 0, w as i32, h as i32]
                    }
                });
                let FrameworkState {
                    gl,
                    resource_phase_profile,
                    ..
                } = &mut *g;
                let ctx = gl.entry(id).or_default();
                match name {
                    "glClear" => {
                        if let Err(code) = ctx.clear(arg[0]) {
                            ctx.fail(code);
                        }
                    }
                    "glActiveTexture" => ctx.active = arg[0].saturating_sub(0x84c0),
                    "glBindTexture" => {
                        if arg[0] != 0x0de1 {
                            ctx.fail(0x500);
                        } else if let Err(code) = ctx.framebuffers.note_texture_2d(arg[1]) {
                            ctx.fail(code);
                        } else {
                            ctx.texture_units.insert(ctx.active, arg[1]);
                        }
                    }
                    "glPixelStorei" => {
                        if arg[0] == 0xcf5 && matches!(arg[1], 1 | 2 | 4 | 8) {
                            ctx.unpack = arg[1]
                        } else {
                            ctx.fail(0x500)
                        }
                    }
                    "glTexParameteri" => {
                        let id = ctx.texture_units.get(&ctx.active).copied().unwrap_or(0);
                        let current = texture_filter_modes::filters_from_params(
                            ctx.parameters
                                .get(&(id, texture_filter_modes::TEXTURE_MIN_FILTER))
                                .copied(),
                            ctx.parameters
                                .get(&(id, texture_filter_modes::TEXTURE_MAG_FILTER))
                                .copied(),
                        );
                        match texture_filter_modes::write(current, arg[1], arg[2]) {
                            texture_filter_modes::Write::Accepted(filters) => {
                                ctx.parameters
                                    .insert((id, arg[1]), filters.value_for(arg[1]));
                            }
                            texture_filter_modes::Write::InvalidEnum => ctx.fail(0x500),
                            texture_filter_modes::Write::NotAFilter => {
                                ctx.parameters.insert((id, arg[1]), arg[2]);
                            }
                        }
                    }
                    "glTexImage2D" => {
                        let ptr = mem.read_u64(a.sp).unwrap_or(0);
                        let kind = if ptr == 0 {
                            crate::resource_phase_profile::Kind::TextureNull
                        } else {
                            crate::resource_phase_profile::Kind::TextureData
                        };
                        let started = resource_phase_profile.start(kind);
                        let result = ctx.upload(arg, ptr, mem);
                        let [input_bytes, rgba_bytes] = result.unwrap_or_default();
                        resource_phase_profile.record(
                            kind,
                            started,
                            input_bytes,
                            rgba_bytes,
                            result.is_some(),
                        );
                    }
                    "glDeleteTextures" => {
                        match framebuffers::delete_names(arg[0] as i32, a.args[1], mem) {
                            Ok(names) => {
                                for name in names.into_iter().filter(|&name| name != 0) {
                                    ctx.textures.remove(&name);
                                    ctx.framebuffers
                                        .delete_texture(name, ctx.bound_framebuffer());
                                    ctx.texture_units.retain(|_, texture| *texture != name);
                                    ctx.parameters.retain(|&(texture, _), _| texture != name);
                                }
                            }
                            Err(code) => ctx.fail(code),
                        }
                    }
                    "glEnable" => {
                        ctx.caps.insert(arg[0]);
                        if arg[0] == glpolygonoffset::GL_POLYGON_OFFSET_FILL {
                            ctx.polygon_offset.set_fill_enabled(true);
                        }
                    }
                    "glDisable" => {
                        ctx.caps.remove(&arg[0]);
                        if arg[0] == glpolygonoffset::GL_POLYGON_OFFSET_FILL {
                            ctx.polygon_offset.set_fill_enabled(false);
                        }
                    }
                    "glIsEnabled" => return StubOutcome::Return(ctx.caps.contains(&arg[0]) as u64),
                    "glBlendFunc" => {
                        ctx.blend = (arg[0], arg[1]);
                        ctx.blend_set = true;
                    }
                    "glDepthFunc" => {
                        if (0x0200..=0x0207).contains(&arg[0]) {
                            ctx.depth_func = arg[0];
                        } else {
                            ctx.fail(0x500);
                        }
                    }
                    "glDepthMask" => ctx.depth_mask = Some(arg[0] as u8 != 0),
                    "glClearDepthf" => {
                        ctx.depth_clear = Some(f32::from_bits(a.fp[0] as u32).clamp(0., 1.));
                    }
                    // Store the clear value, not any stencil buffer contents.
                    "glClearStencil" => ctx.stencil_clear = arg[0],
                    "glLineWidth" => {
                        let width = f32::from_bits(a.fp[0] as u32);
                        if !width.is_finite() || width <= 0. {
                            ctx.fail(0x501);
                        } else {
                            ctx.line_width = Some(width);
                        }
                    }
                    "glViewport" => ctx.viewport = Some(std::array::from_fn(|i| arg[i] as i32)),
                    "glScissor" => {
                        // GLES 2.0: a negative width or height is
                        // GL_INVALID_VALUE and leaves the stored box unchanged.
                        let rect: [i32; 4] = std::array::from_fn(|i| arg[i] as i32);
                        match scissor_test::validate(rect[0], rect[1], rect[2], rect[3]) {
                            Ok(box_) => {
                                ctx.scissor = Some([box_.x, box_.y, box_.width, box_.height]);
                            }
                            Err(code) => ctx.fail(code),
                        }
                    }
                    "glClearColor" => {
                        ctx.clear =
                            std::array::from_fn(|i| f32::from_bits(a.fp[i] as u32).clamp(0., 1.))
                    }
                    "glGetString" => {
                        let (offset, text) = match arg[0] {
                            0x1f00 => (0, "Wineglass"),
                            0x1f01 => (128, "Wineglass Vulkan"),
                            0x1f02 => (256, "OpenGL ES 2.0 Wineglass (partial)"),
                            0x1f03 => (384, ""),
                            0x8b8c => (512, "OpenGL ES GLSL ES 1.00 (partial)"),
                            _ => {
                                ctx.fail(0x500);
                                return StubOutcome::Return(0);
                            }
                        };
                        let ptr = wineglass_runtime::HEAP_BASE + 0x800 + offset;
                        if mem
                            .write_bytes(ptr, format!("{text}\0").as_bytes())
                            .is_err()
                        {
                            return StubOutcome::Return(0);
                        }
                        return StubOutcome::Return(ptr);
                    }
                    "glGetFloatv" => {
                        let depth = [ctx.depth_clear.unwrap_or(1.)];
                        let width = [ctx.line_width.unwrap_or(1.)];
                        let scissor = ctx
                            .scissor
                            .or(default_scissor)
                            .unwrap_or_default()
                            .map(|n| n as f32);
                        // Both start at zero and hold whatever glPolygonOffset set.
                        let polygon_factor = [ctx
                            .polygon_offset
                            .query(glpolygonoffset::GL_POLYGON_OFFSET_FACTOR)
                            .unwrap_or(0.)];
                        let polygon_units = [ctx
                            .polygon_offset
                            .query(glpolygonoffset::GL_POLYGON_OFFSET_UNITS)
                            .unwrap_or(0.)];
                        let values: &[f32] = match arg[0] {
                            COLOR_CLEAR_VALUE => &ctx.clear,
                            DEPTH_CLEAR_VALUE => &depth,
                            SCISSOR_BOX => &scissor,
                            lines::LINE_WIDTH => &width,
                            lines::ALIASED_LINE_WIDTH_RANGE => &lines::WIDTH_RANGE,
                            glpolygonoffset::GL_POLYGON_OFFSET_FACTOR => &polygon_factor,
                            glpolygonoffset::GL_POLYGON_OFFSET_UNITS => &polygon_units,
                            _ => {
                                ctx.fail(0x500);
                                return StubOutcome::Return(0);
                            }
                        };
                        let mut bytes = [0; 16];
                        for (out, v) in bytes.chunks_exact_mut(4).zip(values) {
                            out.copy_from_slice(&v.to_le_bytes());
                        }
                        // A single checked write prevents partial results if
                        // any portion of an RGBA output lies outside memory.
                        if a.args[1] == 0
                            || mem
                                .write_bytes(a.args[1], &bytes[..values.len() * 4])
                                .is_err()
                        {
                            ctx.fail(0x502);
                        }
                    }
                    "glGetIntegerv" => {
                        let v = match arg[0] {
                            STENCIL_CLEAR_VALUE => ctx.stencil_clear,
                            0x8ca6 => ctx.bound.get(&FRAMEBUFFER).copied().unwrap_or(0),
                            0x8ca7 => ctx.bound.get(&RENDERBUFFER).copied().unwrap_or(0),
                            vertex_arrays::VERTEX_ARRAY_BINDING => ctx.vaos.bound,
                            buffers::ARRAY_BINDING => buffers::name(&ctx.buffers.array),
                            buffers::ELEMENT_BINDING => buffers::name(&ctx.vaos.current().element),
                            0xd33 | 0x84e8 => 4096,
                            0x8872 | 0x8869 | 0x8b4d => 8,
                            _ => {
                                ctx.fail(0x500);
                                return StubOutcome::Return(0);
                            }
                        };
                        if a.args[1] == 0 || mem.write_u32(a.args[1], v).is_err() {
                            ctx.fail(0x502);
                        }
                    }
                    "glGetError" => {
                        return StubOutcome::Return(std::mem::take(&mut ctx.error) as u64);
                    }
                    "glGenTextures" => ctx.generate(arg[0] as i32, a.args[1], mem),
                    _ => unreachable!(),
                }
                StubOutcome::Return(0)
            }),
        );
    }
    // glPolygonOffset carries two floats, so it needs its own handler rather
    // than a slot in the integer-name list above. The state it sets is read by
    // glGetFloatv and by the polygon-offset enable in glEnable/glDisable.
    let st = state.clone();
    reg.register(
        "glPolygonOffset",
        stub_handler(move |a, _, _| {
            let mut g = st.lock().unwrap();
            let id = g.current_context;
            if id == 0 {
                return StubOutcome::Return(0);
            }
            g.gl.entry(id).or_default().polygon_offset.set(
                f32::from_bits(a.fp[0] as u32),
                f32::from_bits(a.fp[1] as u32),
            );
            StubOutcome::Return(0)
        }),
    );
}

#[test]
fn context_local_names_and_bindings() {
    let mut reg = StubRegistry::with_builtins();
    let state = Arc::new(Mutex::new(FrameworkState::new()));
    install(&mut reg, state.clone());
    let mut mem = GuestMemory::new();
    mem.map_region(0x1000, 0x1000);
    for id in [1, 2] {
        state.lock().unwrap().current_context = id;
        reg.dispatch(
            "glGenFramebuffers",
            [2, 0x1000, 0, 0, 0, 0, 0, 0],
            0,
            0,
            0,
            &mut mem,
        )
        .unwrap();
        assert_eq!(mem.read_u32(0x1004).unwrap(), 2);
        reg.dispatch(
            "glBindFramebuffer",
            [FRAMEBUFFER as u64, id, 0, 0, 0, 0, 0, 0],
            0,
            0,
            0,
            &mut mem,
        )
        .unwrap();
    }
    assert_eq!(state.lock().unwrap().gl[&1].bound[&FRAMEBUFFER], 1);
}

#[test]
fn polygon_offset_state_is_set_and_queryable_through_gl_entry_points() {
    let mut reg = StubRegistry::with_builtins();
    let state = Arc::new(Mutex::new(FrameworkState::new()));
    install(&mut reg, state.clone());
    state.lock().unwrap().current_context = 1;
    let mut mem = GuestMemory::new();
    mem.map_region(0x1000, 0x1000);
    let fp = [
        (-1.5f32).to_bits() as u64,
        (2.25f32).to_bits() as u64,
        0,
        0,
        0,
        0,
        0,
        0,
    ];
    reg.dispatch_fp("glPolygonOffset", [0; 8], fp, 0, 0, 0, [0; 31], &mut mem)
        .unwrap();
    for (pname, expected) in [
        (glpolygonoffset::GL_POLYGON_OFFSET_FACTOR, -1.5f32),
        (glpolygonoffset::GL_POLYGON_OFFSET_UNITS, 2.25f32),
    ] {
        reg.dispatch(
            "glGetFloatv",
            [pname as u64, 0x1000, 0, 0, 0, 0, 0, 0],
            0,
            0,
            0,
            &mut mem,
        )
        .unwrap();
        assert_eq!(f32::from_bits(mem.read_u32(0x1000).unwrap()), expected);
    }
    // The enable and the values share one state, so glDisable turns the offset
    // off without discarding what glPolygonOffset stored.
    reg.dispatch(
        "glEnable",
        [
            glpolygonoffset::GL_POLYGON_OFFSET_FILL as u64,
            0,
            0,
            0,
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
    assert!(state.lock().unwrap().gl[&1].polygon_offset.fill_enabled());
    reg.dispatch(
        "glDisable",
        [
            glpolygonoffset::GL_POLYGON_OFFSET_FILL as u64,
            0,
            0,
            0,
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
    let ctx = &state.lock().unwrap().gl[&1];
    assert!(!ctx.polygon_offset.fill_enabled());
    assert_eq!(ctx.polygon_offset.factor(), -1.5);
    assert_eq!(ctx.polygon_offset.units(), 2.25);
}

#[test]
fn vertex_arrays_are_reserved_bound_deleted_and_context_local() {
    fn gl(r: &mut StubRegistry, m: &mut GuestMemory, name: &str, a: &[u64]) -> u64 {
        let mut args = [0; 8];
        args[..a.len()].copy_from_slice(a);
        match r.dispatch(name, args, 0, 0, 0, m) {
            Some(StubOutcome::Return(v)) => v,
            _ => panic!("missing {name}"),
        }
    }

    let mut reg = StubRegistry::with_builtins();
    let state = Arc::new(Mutex::new(FrameworkState::new()));
    install(&mut reg, state.clone());
    state.lock().unwrap().current_context = 1;
    let mut mem = GuestMemory::new();
    mem.map_region(0x1000, 0x1000);

    gl(&mut reg, &mut mem, "glGenVertexArraysOES", &[2, 0x1000]);
    let first = mem.read_u32(0x1000).unwrap();
    let second = mem.read_u32(0x1004).unwrap();
    assert!(first != 0 && second != 0 && first != second);
    assert_eq!(
        gl(&mut reg, &mut mem, "glIsVertexArrayOES", &[first.into()]),
        0
    );
    gl(&mut reg, &mut mem, "glBindVertexArrayOES", &[first.into()]);
    assert_eq!(
        gl(&mut reg, &mut mem, "glIsVertexArray", &[first.into()]),
        1
    );
    gl(&mut reg, &mut mem, "glGetIntegerv", &[0x85b5, 0x1010]);
    assert_eq!(mem.read_u32(0x1010).unwrap(), first);
    gl(&mut reg, &mut mem, "glBindVertexArrayOES", &[999]);
    assert_eq!(gl(&mut reg, &mut mem, "glGetError", &[]), 0x502);
    gl(&mut reg, &mut mem, "glGetIntegerv", &[0x85b5, 0x1010]);
    assert_eq!(mem.read_u32(0x1010).unwrap(), first);

    state.lock().unwrap().current_context = 2;
    assert_eq!(
        gl(&mut reg, &mut mem, "glIsVertexArrayOES", &[first.into()]),
        0
    );
    state.lock().unwrap().current_context = 1;
    gl(&mut reg, &mut mem, "glDeleteVertexArrays", &[1, 0x1000]);
    gl(&mut reg, &mut mem, "glGetIntegerv", &[0x85b5, 0x1010]);
    assert_eq!(mem.read_u32(0x1010).unwrap(), 0);
    assert_eq!(
        gl(&mut reg, &mut mem, "glIsVertexArrayOES", &[first.into()]),
        0
    );

    gl(&mut reg, &mut mem, "glGenVertexArraysOES", &[2, 0x1ffc]);
    assert_eq!(gl(&mut reg, &mut mem, "glGetError", &[]), 0x502);
    assert_eq!(mem.read_u32(0x1ffc).unwrap(), 0);
}

#[test]
fn buffer_data_and_bindings_are_kept_per_context_and_vertex_array() {
    fn gl(r: &mut StubRegistry, m: &mut GuestMemory, name: &str, a: &[u64]) -> u64 {
        let mut args = [0; 8];
        args[..a.len()].copy_from_slice(a);
        match r.dispatch(name, args, 0, 0, 0, m) {
            Some(StubOutcome::Return(v)) => v,
            _ => panic!("missing {name}"),
        }
    }

    let mut reg = StubRegistry::with_builtins();
    let state = Arc::new(Mutex::new(FrameworkState::new()));
    install(&mut reg, state.clone());
    state.lock().unwrap().current_context = 1;
    let mut mem = GuestMemory::new();
    mem.map_region(0x1000, 0x1000);
    gl(&mut reg, &mut mem, "glGenBuffers", &[2, 0x1000]);
    let first = mem.read_u32(0x1000).unwrap();
    let second = mem.read_u32(0x1004).unwrap();
    assert!(first != 0 && second != first);
    gl(&mut reg, &mut mem, "glBindBuffer", &[0x8892, first.into()]);
    mem.write_bytes(0x1100, &[1, 2, 3, 4]).unwrap();
    gl(
        &mut reg,
        &mut mem,
        "glBufferData",
        &[0x8892, 4, 0x1100, 0x88e4],
    );
    mem.write_bytes(0x1100, &[8, 9]).unwrap();
    gl(
        &mut reg,
        &mut mem,
        "glBufferSubData",
        &[0x8892, 1, 2, 0x1100],
    );
    gl(
        &mut reg,
        &mut mem,
        "glGetBufferParameteriv",
        &[0x8892, 0x8764, 0x1018],
    );
    assert_eq!(mem.read_u32(0x1018).unwrap(), 4);
    gl(
        &mut reg,
        &mut mem,
        "glBufferSubData",
        &[0x8892, 3, 2, 0x1100],
    );
    assert_eq!(gl(&mut reg, &mut mem, "glGetError", &[]), 0x501);
    gl(
        &mut reg,
        &mut mem,
        "glGetBufferParameteriv",
        &[0x8892, 0x8764, 0x1018],
    );
    assert_eq!(mem.read_u32(0x1018).unwrap(), 4);

    gl(&mut reg, &mut mem, "glGenVertexArraysOES", &[1, 0x1010]);
    let array = mem.read_u32(0x1010).unwrap() as u64;
    gl(&mut reg, &mut mem, "glBindVertexArrayOES", &[array]);
    gl(&mut reg, &mut mem, "glBindBuffer", &[0x8893, second.into()]);
    gl(&mut reg, &mut mem, "glGetIntegerv", &[0x8895, 0x1014]);
    assert_eq!(mem.read_u32(0x1014).unwrap(), second);
    gl(&mut reg, &mut mem, "glBindVertexArrayOES", &[0]);
    gl(&mut reg, &mut mem, "glGetIntegerv", &[0x8895, 0x1014]);
    assert_eq!(mem.read_u32(0x1014).unwrap(), 0);
    gl(&mut reg, &mut mem, "glGetIntegerv", &[0x8894, 0x1014]);
    assert_eq!(mem.read_u32(0x1014).unwrap(), first);
    gl(&mut reg, &mut mem, "glBindVertexArrayOES", &[array]);
    gl(&mut reg, &mut mem, "glGetIntegerv", &[0x8895, 0x1014]);
    assert_eq!(mem.read_u32(0x1014).unwrap(), second);

    state.lock().unwrap().current_context = 2;
    gl(&mut reg, &mut mem, "glGetIntegerv", &[0x8894, 0x1014]);
    assert_eq!(mem.read_u32(0x1014).unwrap(), 0);
    assert_eq!(gl(&mut reg, &mut mem, "glIsBuffer", &[first.into()]), 0);
}

#[test]
fn vertex_attributes_capture_the_buffer_and_follow_the_current_vertex_array() {
    fn gl(r: &mut StubRegistry, m: &mut GuestMemory, name: &str, a: &[u64]) -> u64 {
        let mut args = [0; 8];
        args[..a.len()].copy_from_slice(a);
        match r.dispatch(name, args, 0, 0, 0, m) {
            Some(StubOutcome::Return(v)) => v,
            _ => panic!("missing {name}"),
        }
    }

    let mut reg = StubRegistry::with_builtins();
    let state = Arc::new(Mutex::new(FrameworkState::new()));
    install(&mut reg, state.clone());
    state.lock().unwrap().current_context = 1;
    let mut mem = GuestMemory::new();
    mem.map_region(0x1000, 0x1000);

    gl(&mut reg, &mut mem, "glEnableVertexAttribArray", &[2]);
    gl(
        &mut reg,
        &mut mem,
        "glVertexAttribPointer",
        &[2, 2, 0x1406, 0, 0, 0x1100],
    );
    gl(
        &mut reg,
        &mut mem,
        "glGetVertexAttribPointerv",
        &[2, 0x8645, 0x1020],
    );
    assert_eq!(mem.read_u64(0x1020).unwrap(), 0x1100);

    gl(&mut reg, &mut mem, "glGenVertexArraysOES", &[1, 0x1000]);
    let array = mem.read_u32(0x1000).unwrap() as u64;
    gl(&mut reg, &mut mem, "glBindVertexArrayOES", &[array]);
    gl(
        &mut reg,
        &mut mem,
        "glGetVertexAttribiv",
        &[2, 0x8622, 0x1010],
    );
    assert_eq!(mem.read_u32(0x1010).unwrap(), 0);
    gl(
        &mut reg,
        &mut mem,
        "glVertexAttribPointer",
        &[2, 2, 0x1406, 0, 0, 0x1100],
    );
    assert_eq!(gl(&mut reg, &mut mem, "glGetError", &[]), 0x502);

    gl(&mut reg, &mut mem, "glGenBuffers", &[2, 0x1004]);
    let first = mem.read_u32(0x1004).unwrap() as u64;
    let other = mem.read_u32(0x1008).unwrap() as u64;
    gl(&mut reg, &mut mem, "glBindBuffer", &[0x8892, first]);
    gl(&mut reg, &mut mem, "glEnableVertexAttribArray", &[2]);
    gl(
        &mut reg,
        &mut mem,
        "glVertexAttribPointer",
        &[2, 4, 0x1401, 1, 16, 8],
    );
    gl(&mut reg, &mut mem, "glBindBuffer", &[0x8892, other]);
    gl(
        &mut reg,
        &mut mem,
        "glGetVertexAttribiv",
        &[2, 0x889f, 0x1010],
    );
    assert_eq!(mem.read_u32(0x1010).unwrap(), first as u32);
    gl(
        &mut reg,
        &mut mem,
        "glGetVertexAttribPointerv",
        &[2, 0x8645, 0x1020],
    );
    assert_eq!(mem.read_u64(0x1020).unwrap(), 8);
    gl(&mut reg, &mut mem, "glBindVertexArrayOES", &[0]);
    gl(
        &mut reg,
        &mut mem,
        "glGetVertexAttribiv",
        &[2, 0x8622, 0x1010],
    );
    assert_eq!(mem.read_u32(0x1010).unwrap(), 1);
    gl(
        &mut reg,
        &mut mem,
        "glGetVertexAttribPointerv",
        &[2, 0x8645, 0x1020],
    );
    assert_eq!(mem.read_u64(0x1020).unwrap(), 0x1100);
}

#[test]
fn writable_buffer_mapping_round_trips_bytes_in_guest_memory() {
    fn gl(r: &mut StubRegistry, m: &mut GuestMemory, name: &str, a: &[u64]) -> u64 {
        let mut args = [0; 8];
        args[..a.len()].copy_from_slice(a);
        match r.dispatch(name, args, 0, 0, 0, m) {
            Some(StubOutcome::Return(v)) => v,
            out => panic!("{name}: {out:?}"),
        }
    }
    let mut reg = StubRegistry::with_builtins();
    let state = Arc::new(Mutex::new(FrameworkState::new()));
    install(&mut reg, state.clone());
    state.lock().unwrap().current_context = 1;
    let mut mem = GuestMemory::new();
    mem.map_region(0x1000, 0x1000);
    mem.write_bytes(0x1100, &[1, 2, 3, 4]).unwrap();

    gl(&mut reg, &mut mem, "glBindBuffer", &[0x8892, 77]);
    gl(
        &mut reg,
        &mut mem,
        "glBufferData",
        &[0x8892, 4, 0x1100, 0x88e8],
    );
    let ptr = gl(&mut reg, &mut mem, "glMapBufferOES", &[0x8892, 0x88b9]);
    assert!(ptr != 0 && mem.is_mapped(ptr, 4));
    assert_eq!(mem.read_bytes(ptr, 4).unwrap(), [1, 2, 3, 4]);
    assert_eq!(
        gl(&mut reg, &mut mem, "glMapBufferOES", &[0x8892, 0x88b9]),
        0
    );
    assert_eq!(gl(&mut reg, &mut mem, "glGetError", &[]), 0x502);
    mem.write_bytes(ptr + 1, &[9, 8]).unwrap();
    gl(
        &mut reg,
        &mut mem,
        "glGetBufferPointervOES",
        &[0x8892, 0x88bd, 0x1010],
    );
    assert_eq!(mem.read_u64(0x1010).unwrap(), ptr);
    assert_eq!(gl(&mut reg, &mut mem, "glUnmapBufferOES", &[0x8892]), 1);
    assert!(!mem.is_mapped(ptr, 4));

    let ptr2 = gl(&mut reg, &mut mem, "glMapBufferOES", &[0x8892, 0x88b9]);
    assert_eq!(mem.read_bytes(ptr2, 4).unwrap(), [1, 9, 8, 4]);
    mem.write_u32(0x1000, 77).unwrap();
    gl(&mut reg, &mut mem, "glDeleteBuffers", &[1, 0x1000]);
    assert!(!mem.is_mapped(ptr2, 4));
    assert_eq!(gl(&mut reg, &mut mem, "glIsBuffer", &[77]), 0);
}

#[test]
fn framebuffer_texture_pixels_feed_later_window_draws_without_leaking_offscreen_batches() {
    fn gl(r: &mut StubRegistry, m: &mut GuestMemory, name: &str, a: &[u64]) -> u64 {
        let mut args = [0; 8];
        args[..a.len()].copy_from_slice(a);
        match r.dispatch(name, args, 0, 0, 0x10f0, m) {
            Some(StubOutcome::Return(v)) => v,
            out => panic!("{name}: {out:?}"),
        }
    }

    let mut reg = StubRegistry::with_builtins();
    let state = Arc::new(Mutex::new(FrameworkState::new()));
    install(&mut reg, state.clone());
    state.lock().unwrap().current_context = 1;
    let mut mem = GuestMemory::new();
    mem.map_region(0x1000, 0x3000);
    let fb = FRAMEBUFFER as u64;
    gl(&mut reg, &mut mem, "glBindFramebuffer", &[fb, 7]);
    assert_eq!(
        gl(&mut reg, &mut mem, "glCheckFramebufferStatus", &[fb]),
        0x8cd7
    );
    gl(&mut reg, &mut mem, "glClear", &[0x4000]);
    assert_eq!(gl(&mut reg, &mut mem, "glGetError", &[]), 0x506);
    gl(&mut reg, &mut mem, "glBindTexture", &[0xde1, 21]);
    gl(
        &mut reg,
        &mut mem,
        "glFramebufferTexture2D",
        &[fb, 0x8ce0, 0xde1, 21, 0],
    );
    assert_eq!(
        gl(&mut reg, &mut mem, "glCheckFramebufferStatus", &[fb]),
        0x8cd6
    );
    gl(
        &mut reg,
        &mut mem,
        "glTexImage2D",
        &[0xde1, 0, 0x1908, 4, 4, 0, 0x1908, 0x1401],
    );
    assert_eq!(
        gl(&mut reg, &mut mem, "glCheckFramebufferStatus", &[fb]),
        0x8cd5
    );
    let mut fp = [0; 8];
    for (out, x) in fp.iter_mut().zip([0.25f32, 0.5, 0.75, 1.0]) {
        *out = x.to_bits().into();
    }
    reg.dispatch_fp("glClearColor", [0; 8], fp, 0, 0, 0, [0; 31], &mut mem)
        .unwrap();
    gl(&mut reg, &mut mem, "glClear", &[0x4000]);

    let vertex = "attribute vec2 p; attribute vec2 t; varying vec2 uv; void main(){gl_Position=vec4(p,0.0,1.0); uv=t;}";
    let textured = "precision mediump float; varying vec2 uv; uniform sampler2D s; void main(){gl_FragColor=texture2D(s,uv);}";
    let solid = "precision mediump float; uniform vec4 color; void main(){gl_FragColor=color;}";
    let program = |r: &mut StubRegistry, m: &mut GuestMemory, fragment: &str| {
        let p = gl(r, m, "glCreateProgram", &[]);
        for (stage, source, address) in [(0x8b31, vertex, 0x1200), (0x8b30, fragment, 0x1400)] {
            m.write_bytes(address, source.as_bytes()).unwrap();
            m.write_u64(0x1100, address).unwrap();
            m.write_u32(0x1110, source.len() as u32).unwrap();
            let sh = gl(r, m, "glCreateShader", &[stage]);
            gl(r, m, "glShaderSource", &[sh, 1, 0x1100, 0x1110]);
            gl(r, m, "glCompileShader", &[sh]);
            gl(r, m, "glAttachShader", &[p, sh]);
        }
        for (slot, name) in [(0, b"p\0"), (1, b"t\0")] {
            m.write_bytes(0x1600, name).unwrap();
            gl(r, m, "glBindAttribLocation", &[p, slot, 0x1600]);
        }
        gl(r, m, "glLinkProgram", &[p]);
        p
    };
    let p = program(&mut reg, &mut mem, solid);
    gl(&mut reg, &mut mem, "glUseProgram", &[p]);
    mem.write_bytes(0x1600, b"color\0").unwrap();
    let loc = gl(&mut reg, &mut mem, "glGetUniformLocation", &[p, 0x1600]);
    let red: Vec<_> = [1.0f32, 0., 0., 1.]
        .into_iter()
        .flat_map(f32::to_le_bytes)
        .collect();
    mem.write_bytes(0x1640, &red).unwrap();
    gl(&mut reg, &mut mem, "glUniform4fv", &[loc, 1, 0x1640]);
    let xy: Vec<_> = [-1.0f32, -1.0, 0.9, -1.0, -1.0, 0.9]
        .into_iter()
        .flat_map(f32::to_le_bytes)
        .collect();
    mem.write_bytes(0x2000, &xy).unwrap();
    gl(
        &mut reg,
        &mut mem,
        "glVertexAttribPointer",
        &[0, 2, 0x1406, 0, 0, 0x2000],
    );
    gl(&mut reg, &mut mem, "glEnableVertexAttribArray", &[0]);
    gl(&mut reg, &mut mem, "glViewport", &[0, 0, 4, 4]);
    gl(&mut reg, &mut mem, "glDrawArrays", &[4, 0, 3]);
    assert_eq!(gl(&mut reg, &mut mem, "glGetError", &[]), 0);
    assert!(state.lock().unwrap().gl[&1].back.is_empty());

    let p = program(&mut reg, &mut mem, textured);
    gl(&mut reg, &mut mem, "glUseProgram", &[p]);
    mem.write_bytes(0x2040, &[0; 24]).unwrap();
    gl(
        &mut reg,
        &mut mem,
        "glVertexAttribPointer",
        &[1, 2, 0x1406, 0, 0, 0x2040],
    );
    gl(&mut reg, &mut mem, "glEnableVertexAttribArray", &[1]);
    gl(&mut reg, &mut mem, "glBindFramebuffer", &[fb, 0]);
    gl(&mut reg, &mut mem, "glDrawArrays", &[4, 0, 3]);
    assert_eq!(gl(&mut reg, &mut mem, "glGetError", &[]), 0);
    let g = state.lock().unwrap();
    let ctx = &g.gl[&1];
    assert_eq!(ctx.background, [0.; 4]);
    let tex = ctx.back[0].texture.as_ref().unwrap();
    assert_eq!(tex.size, [4, 4]);
    assert_eq!(tex.rgba[0..4], [255, 0, 0, 255]); // GL lower-left: triangle.
    assert_eq!(tex.rgba[60..64], [64, 128, 191, 255]); // Upper-right: clear.
}

#[test]
fn reset_pass_round_trips_clear_values_using_exact_guest_widths() {
    let mut reg = StubRegistry::with_builtins();
    let state = Arc::new(Mutex::new(FrameworkState::new()));
    install(&mut reg, state.clone());
    state.lock().unwrap().current_context = 1;
    let mut mem = GuestMemory::new();
    mem.map_region(0x1000, 0x100);
    mem.write_bytes(0x1000, &[0xa5; 0x100]).unwrap();

    let gl = |r: &mut StubRegistry, m: &mut GuestMemory, name, input: &[u64], floats: &[f32]| {
        let mut args = [0; 8];
        let mut fp = [0; 8];
        args[..input.len()].copy_from_slice(input);
        for (out, x) in fp.iter_mut().zip(floats) {
            *out = x.to_bits().into();
        }
        match r.dispatch_fp(name, args, fp, 0, 0, 0, [0; 31], m) {
            Some(StubOutcome::Return(v)) => v,
            out => panic!("{name}: {out:?}"),
        }
    };
    let get_floats = |m: &GuestMemory, address: u64, count: u64| -> Vec<f32> {
        (0..count)
            .map(|i| f32::from_bits(m.read_u32(address + i * 4).unwrap()))
            .collect()
    };

    gl(&mut reg, &mut mem, "glGetFloatv", &[0x0c22, 0x1010], &[]);
    gl(&mut reg, &mut mem, "glGetFloatv", &[0x0b73, 0x1004], &[]);
    gl(&mut reg, &mut mem, "glGetIntegerv", &[0x0b91, 0x1000], &[]);
    assert_eq!(get_floats(&mem, 0x1010, 4), [0.; 4]);
    assert_eq!(get_floats(&mem, 0x1004, 1), [1.]);
    assert_eq!(mem.read_u32(0x1000).unwrap(), 0);
    assert_eq!(mem.read_u32(0x1008).unwrap(), 0xa5a5a5a5);
    assert_eq!(mem.read_u32(0x1020).unwrap(), 0xa5a5a5a5);

    gl(
        &mut reg,
        &mut mem,
        "glClearColor",
        &[],
        &[-1., 0.125, 0.75, 2.],
    );
    gl(&mut reg, &mut mem, "glClearDepthf", &[], &[0.25]);
    gl(&mut reg, &mut mem, "glClearStencil", &[17], &[]);
    gl(&mut reg, &mut mem, "glGetFloatv", &[0x0c22, 0x1010], &[]);
    gl(&mut reg, &mut mem, "glGetFloatv", &[0x0b73, 0x1004], &[]);
    gl(&mut reg, &mut mem, "glGetIntegerv", &[0x0b91, 0x1000], &[]);
    assert_eq!(get_floats(&mem, 0x1010, 4), [0., 0.125, 0.75, 1.]);
    assert_eq!(get_floats(&mem, 0x1004, 1), [0.25]);
    assert_eq!(mem.read_u32(0x1000).unwrap(), 17);

    gl(&mut reg, &mut mem, "glClearDepthf", &[], &[3.]);
    gl(&mut reg, &mut mem, "glGetFloatv", &[0x0b73, 0x10fc], &[]);
    assert_eq!(get_floats(&mem, 0x10fc, 1), [1.]);
    assert_eq!(gl(&mut reg, &mut mem, "glGetError", &[], &[]), 0);
    gl(&mut reg, &mut mem, "glGetFloatv", &[0x0c22, 0x10f8], &[]);
    assert_eq!(gl(&mut reg, &mut mem, "glGetError", &[], &[]), 0x502);
    assert_eq!(mem.read_u32(0x10f8).unwrap(), 0xa5a5a5a5);
    assert_eq!(get_floats(&mem, 0x10fc, 1), [1.]);
    gl(&mut reg, &mut mem, "glGetFloatv", &[0x0c22, 0], &[]);
    assert_eq!(gl(&mut reg, &mut mem, "glGetError", &[], &[]), 0x502);
    gl(&mut reg, &mut mem, "glGetFloatv", &[0xffff, 0x1008], &[]);
    assert_eq!(gl(&mut reg, &mut mem, "glGetError", &[], &[]), 0x500);
    assert_eq!(mem.read_u32(0x1008).unwrap(), 0xa5a5a5a5);

    state.lock().unwrap().current_context = 2;
    gl(&mut reg, &mut mem, "glGetFloatv", &[0x0c22, 0x1010], &[]);
    gl(&mut reg, &mut mem, "glGetFloatv", &[0x0b73, 0x1004], &[]);
    gl(&mut reg, &mut mem, "glGetIntegerv", &[0x0b91, 0x1000], &[]);
    assert_eq!(get_floats(&mem, 0x1010, 4), [0.; 4]);
    assert_eq!(get_floats(&mem, 0x1004, 1), [1.]);
    assert_eq!(mem.read_u32(0x1000).unwrap(), 0);
}

pub(crate) fn set_live_resident_gpu(
    presenter: Option<std::sync::Arc<wineglass_graphics::resident_present::SharedPresentGpu>>,
) {
    framebuffers::set_live_resident_gpu(presenter);
}
