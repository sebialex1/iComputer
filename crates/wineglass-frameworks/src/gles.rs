//! OpenGL ES 2 object state, scoped to the guest EAGLContext.
use super::*;

const FRAMEBUFFER: u32 = 0x8d40;
const RENDERBUFFER: u32 = 0x8d41;
#[derive(Clone, Debug, Default)]
pub struct Context {
    next: u32,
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
                    "glGenFramebuffers" | "glGenRenderbuffers" => {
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
