//! OpenGL ES 2 object state, scoped to the guest EAGLContext.
mod pipeline;
use super::*;
use wineglass_graphics::scene::{Draw, Texture};

const FRAMEBUFFER: u32 = 0x8d40;
const RENDERBUFFER: u32 = 0x8d41;
#[derive(Clone, Debug, Default)]
pub struct Context {
    next: u32,
    pipeline: pipeline::Pipeline,
    active: u32,
    textures: HashMap<u32, Arc<Texture>>,
    texture_units: HashMap<u32, u32>,
    unpack: u32,
    parameters: HashMap<(u32, u32), u32>,
    back: Vec<Draw>,
    background: [f32; 4],
    pub front: Option<SceneNode>,
    caps: std::collections::HashSet<u32>,
    blend: (u32, u32),
    clear: [f32; 4],
    viewport: Option<[i32; 4]>,
    depth_func: u32,
    depth_clear: f32,
    scissor: [i32; 4],
    bound: HashMap<u32, u32>,
    attachments: HashMap<(u32, u32), u32>,
    error: u32,
}

impl Context {
    pub fn present(&mut self, screen: (f32, f32)) {
        let (width, height) = screen;
        let draws = std::mem::take(&mut self.back);
        eprintln!("[gles] present {} batches on {width}x{height}", draws.len());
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

    fn upload(&mut self, args: [u32; 8], ptr: u64, mem: &GuestMemory) {
        let [_, level, _, w, h, _, format, ty] = args;
        if level != 0 || w == 0 || h == 0 || w > 4096 || h > 4096 || ty != 0x1401 {
            self.fail(0x501);
            return;
        }
        let n = match format {
            0x1908 | 0x80e1 => 4,
            0x1907 => 3,
            0x1906 => 1,
            _ => {
                self.fail(0x500);
                return;
            }
        };
        let id = self.texture_units.get(&self.active).copied().unwrap_or(0);
        let align = if self.unpack == 0 { 4 } else { self.unpack };
        let stride = (w * n).div_ceil(align) * align;
        let mut rgba = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            let row = if ptr == 0 {
                vec![0; (w * n) as usize]
            } else {
                let Ok(bytes) =
                    mem.read_bytes(ptr.wrapping_add((stride * y) as u64), (w * n) as usize)
                else {
                    self.fail(0x502);
                    return;
                };
                bytes
            };
            for p in row.chunks_exact(n as usize) {
                match format {
                    0x1908 => rgba.extend_from_slice(p),
                    0x80e1 => rgba.extend_from_slice(&[p[2], p[1], p[0], p[3]]),
                    0x1907 => rgba.extend_from_slice(&[p[0], p[1], p[2], 255]),
                    _ => rgba.extend_from_slice(&[255, 255, 255, p[0]]),
                }
            }
        }
        self.textures.insert(
            id,
            Arc::new(Texture {
                size: [w as usize, h as usize],
                rgba,
            }),
        );
        eprintln!("[gles] texture {id} uploaded {w}x{h}");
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
    for (name, target) in [
        ("glGenFramebuffers", FRAMEBUFFER),
        ("glGenRenderbuffers", RENDERBUFFER),
        ("glBindFramebuffer", FRAMEBUFFER),
        ("glBindRenderbuffer", RENDERBUFFER),
        ("glFramebufferRenderbuffer", FRAMEBUFFER),
        ("glEnable", 0),
        ("glDisable", 0),
        ("glIsEnabled", 0),
        ("glBlendFunc", 0),
        ("glDepthFunc", 0),
        ("glClearDepthf", 0),
        ("glViewport", 0),
        ("glScissor", 0),
        ("glClearColor", 0),
        ("glClear", 0),
        ("glActiveTexture", 0),
        ("glBindTexture", 0),
        ("glTexImage2D", 0),
        ("glTexParameteri", 0),
        ("glGenTextures", 0),
        ("glPixelStorei", 0),
        ("glDeleteTextures", 0),
        ("glGetString", 0),
        ("glGetIntegerv", 0),
        ("glGetError", 0),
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
                let ctx = g.gl.entry(id).or_default();
                let arg = a.args.map(|v| v as u32);
                match name {
                    "glClear" if arg[0] & 0x4000 != 0 => {
                        ctx.back.clear();
                        ctx.background = ctx.clear;
                    }
                    "glClear" => {}
                    "glActiveTexture" => ctx.active = arg[0].saturating_sub(0x84c0),
                    "glBindTexture" => {
                        ctx.texture_units.insert(ctx.active, arg[1]);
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
                        ctx.parameters.insert((id, arg[1]), arg[2]);
                    }
                    "glTexImage2D" => ctx.upload(arg, mem.read_u64(a.sp).unwrap_or(0), mem),
                    "glDeleteTextures" => {
                        for i in 0..arg[0].min(65536) {
                            if let Ok(id) = mem.read_u32(a.args[1].wrapping_add(i as u64 * 4)) {
                                ctx.textures.remove(&id);
                            }
                        }
                    }
                    "glEnable" => {
                        ctx.caps.insert(arg[0]);
                    }
                    "glDisable" => {
                        ctx.caps.remove(&arg[0]);
                    }
                    "glIsEnabled" => return StubOutcome::Return(ctx.caps.contains(&arg[0]) as u64),
                    "glBlendFunc" => ctx.blend = (arg[0], arg[1]),
                    "glDepthFunc" => ctx.depth_func = arg[0],
                    "glClearDepthf" => ctx.depth_clear = f32::from_bits(a.fp[0] as u32),
                    "glViewport" => ctx.viewport = Some(std::array::from_fn(|i| arg[i] as i32)),
                    "glScissor" => ctx.scissor = std::array::from_fn(|i| arg[i] as i32),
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
                    "glGetIntegerv" => {
                        let v = match arg[0] {
                            0x8ca6 => ctx.bound.get(&FRAMEBUFFER).copied().unwrap_or(0),
                            0x8ca7 => ctx.bound.get(&RENDERBUFFER).copied().unwrap_or(0),
                            0xd33 | 0x84e8 => 4096,
                            0x8872 | 0x8869 | 0x8b4d => 8,
                            _ => {
                                ctx.fail(0x500);
                                return StubOutcome::Return(0);
                            }
                        };
                        let _ = mem.write_u32(a.args[1], v);
                    }
                    "glGetError" => {
                        return StubOutcome::Return(std::mem::take(&mut ctx.error) as u64)
                    }
                    "glGenTextures" | "glGenFramebuffers" | "glGenRenderbuffers" => {
                        ctx.generate(arg[0] as i32, a.args[1], mem)
                    }
                    _ if arg[0] != target => ctx.fail(0x500),
                    "glFramebufferRenderbuffer" => {
                        let fb = ctx.bound.get(&FRAMEBUFFER).copied().unwrap_or(0);
                        if arg[2] != RENDERBUFFER {
                            ctx.fail(0x500)
                        } else if fb == 0 {
                            ctx.fail(0x502)
                        } else if arg[3] == 0 {
                            ctx.attachments.remove(&(fb, arg[1]));
                        } else {
                            ctx.attachments.insert((fb, arg[1]), arg[3]);
                        }
                    }
                    _ => {
                        ctx.bound.insert(target, arg[1]);
                    }
                }
                StubOutcome::Return(0)
            }),
        );
    }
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
