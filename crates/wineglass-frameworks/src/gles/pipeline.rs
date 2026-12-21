//! Lower the common 2D position/color/texture GLSL subset to the shell mesh.
use super::*;
#[path = "semantic_neutral.rs"]
mod semantic_neutral;
#[path = "shader_diagnostics.rs"]
mod shader_diagnostics;

#[derive(Clone, Debug, Default)]
struct Shader {
    kind: u32,
    source: Option<Vec<u8>>,
    compiled: bool,
}

impl Shader {
    fn source_text(&self) -> &str {
        // Source queries expose the original bytes. Only well-formed UTF-8
        // text participates in the existing GLSL subset recognizers.
        std::str::from_utf8(self.source.as_deref().unwrap_or_default()).unwrap_or_default()
    }

    fn source_length(&self) -> u32 {
        self.source
            .as_ref()
            .map_or(0, |bytes| bytes.len() as u32 + 1)
    }
}

#[derive(Clone, Debug, Default)]
struct Program {
    shaders: Vec<u32>,
    attrs: HashMap<u32, String>,
    source: String,
    uniforms: Vec<String>,
    values: HashMap<i32, UniformValue>,
    linked: bool,
    textured: bool,
    mesh: Option<mesh_shader::MeshPlan>,
    neutral_mesh: Option<NeutralMesh>,
    mesh_error: Option<&'static str>,
    trace_reported: Arc<std::sync::atomic::AtomicBool>,
}

#[derive(Clone, Debug)]
struct NeutralMesh {
    plan: mesh_shader::MeshPlan,
    proof: semantic_neutral::Proof,
}

impl Program {
    fn uniform(&self, name: &str) -> Option<&UniformValue> {
        let location = self.uniforms.iter().position(|v| v == name)? as i32;
        self.values.get(&location)
    }

    fn neutral_guard_value(
        &self,
        name: &str,
        boolean: bool,
        lanes: usize,
    ) -> Option<semantic_neutral::Uniform> {
        use semantic_neutral::Uniform;
        if boolean {
            return match self.uniform(name) {
                None => Some(Uniform::Bool(false)),
                Some(UniformValue::Int(v)) => Some(Uniform::Bool(*v != 0)),
                _ => None,
            };
        }
        let mut values = [0.0; 4];
        if let Some(value) = self.uniform(name) {
            let UniformValue::Floats(v) = value else {
                return None;
            };
            if v.len() != lanes {
                return None;
            }
            values[..lanes].copy_from_slice(v);
        }
        Some(Uniform::Float(values, lanes))
    }
}

fn sampled_uv_effects_enabled() -> bool {
    use std::sync::OnceLock;
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var_os("WINEGLASS_EXPERIMENTAL_SAMPLED_UV_EFFECTS")
            .is_some_and(|value| value == "1")
    })
}

fn shock_line(program: &Program) -> Option<super::offscreen::ShockLine> {
    let v = |name| match program.uniform(name) {
        Some(UniformValue::Floats(v))
            if v.len() == 1 && v[0].is_finite() && v[0].abs() <= 4096. =>
        {
            Some(v[0])
        }
        None => Some(0.),
        _ => None,
    };
    let pair = |name| match program.uniform(name) {
        Some(UniformValue::Floats(v))
            if v.len() == 2 && v.iter().all(|x| x.is_finite() && x.abs() <= 4096.) =>
        {
            Some([v[0], v[1]])
        }
        None => Some([0.; 2]),
        _ => None,
    };
    let boolean = |name| match program.uniform(name) {
        None => Some(false),
        Some(UniformValue::Int(i)) => Some(*i != 0),
        Some(UniformValue::Floats(v)) if v.as_slice() == [0.] => Some(false),
        Some(UniformValue::Floats(v)) if v.as_slice() == [1.] => Some(true),
        _ => None,
    };
    let edges = [
        v("_shockLineTime1")?,
        v("_shockLineTime2")?,
        v("_shockLineTime3")?,
        v("_shockLineTime4")?,
    ];
    if edges[1] == edges[0] || edges[3] == edges[2] {
        return None;
    }
    Some(super::offscreen::ShockLine {
        time: v("_shockLineTime")?,
        edges,
        waves: v("_shockLineWaves")?,
        strength: pair("_shockLineStrength")?,
        center: v("_shockLineCenter")?,
        max_distance: v("_shockLineMaxDistVal")?,
        axis_y: boolean("_shockLineAxis")?,
        dual: boolean("_shockLineDual")?,
        reverse: boolean("_shockLineDirection")?,
        scale_inv: pair("_textureScaleInv")?,
        aspect: v("_screenAspect")?,
        aspect_inv: v("_screenAspectInv")?,
    })
}

fn neutral_mesh(vs: &str, fs: &str, attrs: &HashMap<u32, String>) -> Option<NeutralMesh> {
    let proof = semantic_neutral::prove(fs)?;
    // The proof guarantees this exact control-free shader in its accepted
    // state, including symbols resolved from guest declarations. Only reuse
    // the existing genuine affine vertex and raw texture-sample machinery.
    let fragment = format!(
        "varying vec2 {uv}; uniform sampler2D {sampler}; void main() {{ gl_FragColor = texture2D({sampler}, {uv}); }}",
        uv = proof.uv, sampler = proof.sampler,
    );
    let plan = mesh_shader::lower(vs, &fragment, attrs).ok()?;
    Some(NeutralMesh { plan, proof })
}

#[derive(Clone, Debug, Default)]
pub(super) struct Pipeline {
    shaders: HashMap<u32, Shader>,
    programs: HashMap<u32, Program>,
    current: u32,
}

#[derive(Clone, Debug)]
enum UniformValue {
    Floats(Vec<f32>),
    Int(i32),
}

#[derive(Clone, Copy, Debug)]
pub(super) enum DrawColor {
    Attribute(usize),
    Solid([f32; 4]),
}

pub(super) struct MeshForDraw {
    pub(super) environment_unit: Option<u32>,
    pub(super) fog_range: [f32; 2],
    pub(super) fog: Option<[[f32; 4]; 2]>,
    pub(super) normal: Option<usize>,
    pub(super) depth_pass: bool,
    pub(super) material: Option<super::depth::Pass>,
    pub(super) alpha_attribute: Option<usize>,
    pub(super) gradient: Option<[[f32; 4]; 2]>,
    pub(super) projected: bool,
    pub(super) tint: [f32; 4],
    pub(super) uv_scale: [f32; 2],
    pub(super) uv_offset: [f32; 2],
    pub(super) position: usize,
    pub(super) layout: mesh_shader::PositionLayout,
    pub(super) color: DrawColor,
    pub(super) texture: Option<(usize, u32)>,
    pub(super) matrix: Option<[f32; 16]>,
    pub(super) shock_line: Option<super::offscreen::ShockLine>,
    pub(super) chromatic: [f32; 2],
    pub(super) invert_color: [f32; 3],
}

impl Pipeline {
    fn shader(&self, name: u32) -> Result<&Shader, u32> {
        self.shaders.get(&name).ok_or_else(|| {
            if self.programs.contains_key(&name) {
                0x502
            } else {
                0x501
            }
        })
    }

    pub(super) fn program_for_draw(&self) -> u32 {
        self.current
    }

    pub(super) fn log_rejected_textured_draw(
        &self,
        selector: &str,
        framebuffer: u32,
        draw_reason: &'static str,
        texture: impl FnMut(u32) -> (u32, Option<[usize; 2]>),
    ) {
        let Some(program) = self.programs.get(&self.current) else {
            return;
        };
        if !program.linked || !program.textured || program.mesh.is_some() {
            return;
        }
        let Some(fragment) = program.shaders.iter().find_map(|sid| {
            self.shaders
                .get(sid)
                .filter(|shader| shader.kind == 0x8b30 && shader.compiled)
        }) else {
            return;
        };
        shader_diagnostics::log(
            program,
            self.current,
            fragment.source_text(),
            selector,
            framebuffer,
            draw_reason,
            texture,
        );
    }

    pub(super) fn mesh_for_draw(&self) -> Result<MeshForDraw, &'static str> {
        let program = self
            .programs
            .get(&self.current)
            .ok_or("no current GLES program")?;
        if !program.linked {
            return Err("current GLES program was not linked");
        }
        let mut wave = None;
        let mut chromatic = [0.; 2];
        let mut invert_color = [0.; 3];
        let mut uv_scale = [1., 1.];
        let mut uv_offset = [0., 0.];
        let mut normal = None;
        let mut fog = None;
        let mut depth_pass = false;
        let mut material = None;
        let mut alpha_attribute = None;
        let mut gradient = None;
        let mut projected = false;
        let mut tint = [1.; 4];
        let combined;
        let plan = if let Some(plan) = &program.mesh {
            plan
        } else if program.source.contains("uMvpMatrix")
            && program.source.contains("aPosition")
            && program.source.contains("gl_Position")
            && program.source.contains("attribute")
        {
            let slot = |name: &str| {
                program
                    .attrs
                    .iter()
                    .find(|(_, value)| *value == name)
                    .map(|(&idx, _)| idx as usize)
                    .filter(|idx| *idx < 8)
                    .ok_or("missing vertex attribute")
            };
            // Combined GLSL sources can also supply vertex colors and a
            // perspective transform. Retain the primary texture and tint.
            if program.source.contains("aPosition * 2.0 - vec2(1.0, 1.0)")
                && program.source.contains("mix(lowerFog, upperFog, t)")
            {
                let fog = |name| match program.uniform(name) {
                    Some(UniformValue::Floats(v)) => v.as_slice().try_into().unwrap_or([0.; 4]),
                    _ => [0.; 4],
                };
                gradient = Some([fog("uLowerFog"), fog("uUpperFog")]);
            }
            use super::depth::Pass;
            // Keep opacity separate from baked light and per-vertex shadow strength.
            let src = &program.source;
            material = if src.contains("vBlur = nearBlur") && src.contains("1.0, vBlur)") {
                Some(Pass::BlurMask)
            } else if src.contains("p.y = min(0.0, -p.y)") {
                Some(if src.contains("vCol.a = 0.2") {
                    Pass::Reflection
                } else {
                    Pass::SpriteReflection
                })
            } else if src.contains("vAlpha") && src.contains(".a * vAlpha") {
                alpha_attribute = slot("aAlpha").ok();
                Some(if src.contains("vec4(0, 0, 0,") {
                    Pass::Shadow
                } else {
                    Pass::Highlight
                })
            } else if src.contains("vColor.a *= 0.3") {
                Some(Pass::Tint)
            } else if src.contains("vCol.a = 0.5 + 0.5*spec")
                || src.contains("bgColor * col + vFog")
            {
                Some(Pass::Glass)
            } else if src.contains("vCol = aColor * light") && src.contains("vNormal") {
                Some(Pass::Metal)
            } else if src.contains("vScreenTexCoord + normal.xy")
                && src.contains("c.a = b.a * vColor.a")
            {
                Some(Pass::Ball)
            } else if src.contains("vColor.a *= 1.0-fog") && src.contains("aAlpha") {
                Some(Pass::Sprite)
            } else if src.contains("vec4(aColor.rgb, 0.5)")
                || src.contains("vec4(aColor.rgb * uColor.rgb, 0.5)")
            {
                Some(if src.contains("1.0-vShadow*vShadow") {
                    Pass::ShadowedRoom
                } else if src.contains("light * 2.0") && src.contains("aNormal") {
                    Pass::Body
                } else if src.contains("* aColor.a;") {
                    Pass::Basic
                } else {
                    Pass::Opaque
                })
            } else {
                None
            };
            normal = slot("aNormal").ok();
            depth_pass = !program.source.contains("gl_FragColor");
            if program.source.contains("vFog") || material == Some(Pass::Reflection) {
                let read = |key| match program.uniform(key) {
                    Some(UniformValue::Floats(v)) => v.as_slice().try_into().ok(),
                    _ => None,
                };
                fog = match (read("uLowerFog"), read("uUpperFog")) {
                    (Some(a), Some(b)) => Some([a, b]),
                    _ if program.source.contains("room")
                        || program.source.contains("0.025 * (-40.0") =>
                    {
                        Some([[2.3, 2.2, 2., 1.], [-1.9, -0.95, -0.6, 1.]])
                    }
                    _ => None,
                };
            }
            let color_slot = slot("aColor").ok();
            projected = color_slot.is_some()
                || !program.source.contains("uTexScale0")
                || matches!(program.uniform("uMvpMatrix"), Some(UniformValue::Floats(m))
                    if m.len()==16 && (m[3]!=0. || m[7]!=0. || m[11]!=0.));
            if let Some(UniformValue::Floats(v)) = program.uniform("uColor") {
                if let Ok(value) = v.as_slice().try_into() {
                    tint = value;
                }
            }
            let texture = if program.textured && slot("aTexCoord").is_ok() {
                let vec2 = |name: &str, default| match program.uniform(name) {
                    Some(UniformValue::Floats(v)) if v.len() == 2 => [v[0], v[1]],
                    _ => default,
                };
                uv_scale = vec2("uTexScale0", uv_scale);
                uv_offset = vec2("uTexOffset0", uv_offset);
                Some(mesh_shader::MeshTexture {
                    uv: slot("aTexCoord")?,
                    sampler: "uTexture0".into(),
                })
            } else {
                None
            };
            combined = mesh_shader::MeshPlan {
                position: slot("aPosition")?,
                layout: if program.source.contains("aPosition.xy,") {
                    mesh_shader::PositionLayout::Vec2 { z: 0., w: 1. }
                } else {
                    mesh_shader::PositionLayout::Vec3 { w: 1. }
                },
                color: color_slot
                    .map(mesh_shader::MeshColor::Attribute)
                    .unwrap_or(mesh_shader::MeshColor::White),
                texture,
                matrix: Some("uMvpMatrix".into()),
            };
            &combined
        } else if let Some(neutral) = &program.neutral_mesh {
            if !neutral
                .proof
                .neutral(|name, boolean, lanes| program.neutral_guard_value(name, boolean, lanes))
            {
                if !sampled_uv_effects_enabled() {
                    return Err("shader effect is active or its neutral state could not be proven");
                }
                if !neutral.proof.uv_effects_supported(|name, boolean, lanes| {
                    program.neutral_guard_value(name, boolean, lanes)
                }) {
                    return Err("shader effect is active or its neutral state could not be proven");
                }
                if neutral.proof.has_shock_line() {
                    let active = match program.uniform("_shockLineTime") {
                        None => false,
                        Some(UniformValue::Floats(v)) if v.len() == 1 => v[0] != 0.,
                        _ => return Err("invalid shock-line time"),
                    };
                    if active {
                        wave = Some(shock_line(program).ok_or("invalid shock-line uniforms")?);
                    }
                }
                if neutral.proof.has_invert_color() {
                    match program.uniform("_invertColorValue") {
                        None => {}
                        Some(UniformValue::Floats(v))
                            if v.len() == 4 && v.iter().all(|x| x.is_finite()) && v[3] <= 0. => {}
                        Some(UniformValue::Floats(v))
                            if v.len() == 4 && v.iter().all(|x| (0. ..=1.).contains(x)) =>
                        {
                            invert_color.copy_from_slice(&v[..3]);
                        }
                        _ => return Err("unsupported invert color uniform"),
                    }
                }
                if neutral.proof.has_chromatic() {
                    for (axis, name) in ["_chromaticXOff", "_chromaticYOff"].into_iter().enumerate()
                    {
                        chromatic[axis] = match program.uniform(name) {
                            None => 0.,
                            Some(UniformValue::Floats(v))
                                if v.len() == 1 && v[0].is_finite() && v[0].abs() <= 1. =>
                            {
                                v[0]
                            }
                            _ => return Err("invalid chromatic offset"),
                        };
                    }
                }
            }
            &neutral.plan
        } else {
            return Err(program
                .mesh_error
                .unwrap_or("shader has no supported affine mesh plan"));
        };
        let value = |name: &str| program.uniform(name);
        let matrix = if let Some(name) = &plan.matrix {
            let Some(UniformValue::Floats(lanes)) = value(name) else {
                return Err("mat4 transform uniform was not uploaded");
            };
            let lanes: [f32; 16] = lanes
                .as_slice()
                .try_into()
                .map_err(|_| "mat4 transform uniform is not 16 floats")?;
            if !lanes.into_iter().all(f32::is_finite) {
                return Err("mat4 transform uniform is not finite");
            }
            Some(lanes)
        } else {
            None
        };
        let color = match &plan.color {
            mesh_shader::MeshColor::White => DrawColor::Solid([1.; 4]),
            mesh_shader::MeshColor::Attribute(slot) => DrawColor::Attribute(*slot),
            mesh_shader::MeshColor::Uniform(name) => {
                let lanes = match value(name) {
                    None => [0.; 4], // ES numeric uniforms start at zero on link.
                    Some(UniformValue::Floats(lanes)) => lanes
                        .as_slice()
                        .try_into()
                        .map_err(|_| "vec4 color uniform is not 4 floats")?,
                    Some(UniformValue::Int(_)) => {
                        return Err("vec4 color uniform was set as an integer")
                    }
                };
                if !lanes.into_iter().all(f32::is_finite) {
                    return Err("vec4 color uniform is not finite");
                }
                DrawColor::Solid(lanes)
            }
        };
        let texture = if let Some(texture) = &plan.texture {
            let unit = match value(&texture.sampler) {
                None => 0,
                Some(UniformValue::Int(unit)) if (0..8).contains(unit) => *unit as u32,
                _ => return Err("sampler uniform is not an integer texture unit from 0 to 7"),
            };
            Some((texture.uv, unit))
        } else {
            None
        };
        Ok(MeshForDraw {
            environment_unit: match program.uniform("uTexture1") {
                Some(UniformValue::Int(unit)) if (0..8).contains(unit) => Some(*unit as u32),
                _ => None,
            },
            fog_range: if program.source.contains("0.025 * (-40.0") {
                [40., 0.025]
            } else if program.source.contains("0.035 * (-55.0") {
                [55., 0.035]
            } else {
                [5., 0.05]
            },
            normal,
            fog,
            depth_pass,
            material,
            alpha_attribute,
            gradient,
            tint,
            projected,
            uv_scale,
            uv_offset,
            position: plan.position,
            layout: plan.layout,
            color,
            texture,
            matrix,
            shock_line: wave,
            chromatic,
            invert_color,
        })
    }
}
const MAX_SHADER_SOURCE: usize = 262_144;
const SHADER_SOURCE_LENGTH: u64 = 0x8b88;

fn source(mem: &GuestMemory, count: u32, strings: u64, lengths: u64) -> Option<Vec<u8>> {
    if count > 64 {
        return None;
    }
    let mut result = Vec::new();
    for i in 0..count as u64 {
        let p = mem.read_u64(strings.checked_add(i * 8)?).ok()?;
        let n = if lengths == 0 {
            -1
        } else {
            mem.read_u32(lengths.checked_add(i * 4)?).ok()? as i32
        };
        if n >= 0 {
            if n as usize > MAX_SHADER_SOURCE - result.len() || (p == 0 && n > 0) {
                return None;
            }
            result.extend(mem.read_bytes(p, n as usize).ok()?);
            continue;
        }
        if p == 0 {
            return None;
        }
        let mut address = p;
        loop {
            let span = (MAX_SHADER_SOURCE - result.len() + 1).min(256);
            // Do not require data beyond the terminator to be mapped.
            let span = if mem.is_mapped(address, span as u64) {
                span
            } else {
                1
            };
            let bytes = mem.read_bytes(address, span).ok()?;
            if let Some(end) = bytes.iter().position(|&b| b == 0) {
                result.extend_from_slice(&bytes[..end]);
                break;
            }
            if span > MAX_SHADER_SOURCE - result.len() {
                return None;
            }
            result.extend(bytes);
            address = address.checked_add(span as u64)?;
        }
    }
    Some(result)
}

fn get_shader_source(
    p: &Pipeline,
    key: u32,
    capacity: i32,
    length: u64,
    destination: u64,
    mem: &mut GuestMemory,
) -> Result<(), u32> {
    let source = p.shader(key)?.source.as_deref().unwrap_or_default();
    if capacity < 0 {
        return Err(0x501);
    }
    let copied = source.len().min((capacity as usize).saturating_sub(1));
    // Check both outputs first. A null length is optional; a null output
    // with zero capacity is safe because no byte is written.
    if (length != 0 && !mem.is_mapped(length, 4))
        || (capacity > 0 && (destination == 0 || !mem.is_mapped(destination, copied as u64 + 1)))
    {
        return Err(0x502);
    }
    if capacity > 0 {
        mem.write_bytes(destination, &source[..copied])
            .map_err(|_| 0x502u32)?;
        mem.write_bytes(destination + copied as u64, &[0])
            .map_err(|_| 0x502u32)?;
    }
    if length != 0 {
        mem.write_u32(length, copied as u32).map_err(|_| 0x502u32)?;
    }
    Ok(())
}

pub(super) fn install(reg: &mut StubRegistry, state: Arc<Mutex<FrameworkState>>) {
    for op in [
        "glCreateProgram",
        "glCreateShader",
        "glShaderSource",
        "glCompileShader",
        "glAttachShader",
        "glBindAttribLocation",
        "glLinkProgram",
        "glUseProgram",
        "glGetUniformLocation",
        "glGetShaderiv",
        "glGetShaderSource",
        "glGetProgramiv",
        "glDeleteShader",
        "glDeleteProgram",
        "glUniform1f",
        "glUniform1i",
        "glUniform2f",
        "glUniform3f",
        "glUniform4f",
        "glUniform2fv",
        "glUniform3fv",
        "glGetAttribLocation",
        "glDetachShader",
        "glGetShaderInfoLog",
        "glUniform4fv",
        "glUniformMatrix3fv",
        "glUniformMatrix4fv",
    ] {
        let st = state.clone();
        reg.register(
            op,
            stub_handler(move |a, mem, _| {
                let mut g = st.lock().unwrap();
                let id = g.current_context;
                if id == 0 {
                    return StubOutcome::Return(0);
                }
                let ctx = g.gl.entry(id).or_default();
                let p = &mut ctx.pipeline;
                let [x, y, z, t, ..] = a.args;
                let key = x as u32;
                let result = match op {
                    "glCreateProgram" => {
                        ctx.next += 1;
                        p.programs.insert(ctx.next, Program::default());
                        ctx.next
                    }
                    "glCreateShader" => {
                        ctx.next += 1;
                        p.shaders.insert(
                            ctx.next,
                            Shader {
                                kind: key,
                                ..Default::default()
                            },
                        );
                        ctx.next
                    }
                    "glShaderSource" => {
                        if let Err(code) = p.shader(key) {
                            ctx.fail(code);
                        } else if (y as i32) < 0 {
                            ctx.fail(0x501);
                        } else if let Some(bytes) = source(mem, y as u32, z, t) {
                            let shader = p.shaders.get_mut(&key).unwrap();
                            shader.source = Some(bytes);
                            shader.compiled = false;
                        } else {
                            ctx.fail(0x502);
                        }
                        0
                    }
                    "glCompileShader" => {
                        if let Some(shader) = p.shaders.get_mut(&key) {
                            let output = if shader.kind == 0x8b31 {
                                "gl_Position"
                            } else {
                                "gl_FragColor"
                            };
                            let text = shader.source_text();
                            // Fragment programs may deliberately omit color in a depth pass.
                            let depth_pass=shader.kind==0x8b30 && text.split_once("#ifdef FRAGMENT").or_else(||text.rsplit_once("#if 1")).is_some_and(|(_,body)| {
                                let compact:String=body.chars().filter(|c| !c.is_whitespace()).collect();
                                compact.starts_with("voidmain(void){}") || compact.starts_with("voidmain(){}")
                            });
                            shader.compiled = text.contains("main") && (text.contains(output)||depth_pass);
                            eprintln!(
                                "[gles] shader {key} bytes={} stage={:#x} 2D candidate={}",
                                shader.source.as_ref().map_or(0, Vec::len),
                                shader.kind,
                                shader.compiled
                            );
                        }
                        0
                    }
                    "glGetShaderSource" => {
                        if let Err(code) = get_shader_source(p, key, y as i32, z, t, mem) {
                            ctx.fail(code);
                        }
                        0
                    }
                    "glGetShaderiv" if y == SHADER_SOURCE_LENGTH => {
                        match p.shader(key) {
                            Ok(shader) if z != 0 && mem.write_u32(z, shader.source_length()).is_ok() => {}
                            Ok(_) => ctx.fail(0x502),
                            Err(code) => ctx.fail(code),
                        }
                        0
                    }
                    "glGetShaderiv" | "glGetProgramiv" => {
                        let value = match y {
                            0x8b81 => p.shaders.get(&key).is_some_and(|s| s.compiled) as u32,
                            0x8b82 => p.programs.get(&key).is_some_and(|s| s.linked) as u32,
                            _ => 0,
                        };
                        let _ = mem.write_u32(z, value);
                        0
                    }
                    "glAttachShader" => {
                        if let Some(prog) = p.programs.get_mut(&key) {
                            prog.shaders.push(y as u32);
                        }
                        0
                    }
                    "glBindAttribLocation" => {
                        if let Some(prog) = p.programs.get_mut(&key) {
                            prog.attrs
                                .insert(y as u32, mem.read_cstring(z, 256).unwrap_or_default());
                        }
                        0
                    }
                    "glLinkProgram" => {
                        if let Some(prog) = p.programs.get_mut(&key) {
                            prog.source.clear();
                            let mut stages = 0;
                            for sid in &prog.shaders {
                                if let Some(shader) = p.shaders.get(sid).filter(|s| s.compiled) {
                                    stages |= if shader.kind == 0x8b31 { 1 } else { 2 };
                                    prog.source.push_str(shader.source_text());
                                    prog.source.push(' ');
                                }
                            }
                            prog.linked = stages == 3;
                            prog.textured = prog.source.contains("texture2D");
                            let lowered = if prog.linked && prog.shaders.len() == 2 {
                                let stage = |kind| {
                                    prog.shaders.iter().find_map(|sid| {
                                        p.shaders.get(sid).filter(|s| s.compiled && s.kind == kind)
                                    })
                                };
                                stage(0x8b31).zip(stage(0x8b30))
                                    .ok_or("expected one vertex and one fragment shader")
                                    .and_then(|(vs, fs)| mesh_shader::lower(vs.source_text(), fs.source_text(), &prog.attrs))
                            } else {
                                Err("expected two compiled shader stages")
                            };
                            // Relinking resets the uniform locations and values.
                            prog.uniforms.clear();
                            prog.values.clear();
                            prog.trace_reported = Arc::default();
                            prog.neutral_mesh = None;
                            match lowered {
                                Ok(mesh) => {
                                    prog.mesh = Some(mesh);
                                    prog.mesh_error = None;
                                }
                                Err(reason) => {
                                    prog.mesh = None;
                                    prog.mesh_error = Some(reason);
                                    if prog.linked && prog.textured && prog.shaders.len() == 2 {
                                        let stage = |kind| {
                                            prog.shaders.iter().find_map(|sid| {
                                                p.shaders.get(sid).filter(|s| s.compiled && s.kind == kind)
                                            })
                                        };
                                        prog.neutral_mesh = stage(0x8b31).zip(stage(0x8b30))
                                            .and_then(|(vs, fs)| neutral_mesh(vs.source_text(), fs.source_text(), &prog.attrs));
                                    }
                                }
                            }

                            eprintln!(
                                "[gles] program {key} linked={} texture={} affine_mesh={} verified_neutral_candidate={} reason={} attributes={:?}",
                                prog.linked, prog.textured, prog.mesh.is_some(), prog.neutral_mesh.is_some(),
                                prog.mesh_error.unwrap_or("supported"), prog.attrs
                            );
                        }
                        0
                    }
                    "glUseProgram" => {
                        p.current = key;
                        0
                    }
                    "glGetShaderInfoLog" => {
                        if z != 0 { let _ = mem.write_u32(z, 0); }
                        if (y as i32) > 0 { let _ = mem.write_bytes(t, &[0]); }
                        0
                    }
                    "glDetachShader" => {
                        if let Some(prog) = p.programs.get_mut(&key) {
                            prog.shaders.retain(|&sid| sid != y as u32);
                        }
                        0
                    }
                    "glGetAttribLocation" => {
                        let name = mem.read_cstring(y, 256).unwrap_or_default();
                        let Some(prog) = p.programs.get_mut(&key) else {
                            return StubOutcome::Return(u32::MAX as u64);
                        };
                        if name.is_empty() || !prog.linked || !prog.source.contains(&name) {
                            u32::MAX
                        } else if let Some((&idx, _)) = prog.attrs.iter().find(|(_, n)| **n == name) {
                            idx
                        } else if let Some(idx) = (0..16).find(|i| !prog.attrs.contains_key(i)) {
                            prog.attrs.insert(idx, name);
                            idx
                        } else { u32::MAX }
                    }
                    "glGetUniformLocation" => {
                        let name = mem.read_cstring(y, 256).unwrap_or_default();
                        let Some(prog) = p.programs.get_mut(&key) else {
                            return StubOutcome::Return(u32::MAX as u64);
                        };
                        if name.is_empty() || !prog.source.contains(&name) {
                            u32::MAX
                        } else if let Some(idx) = prog.uniforms.iter().position(|v| *v == name) {
                            idx as u32
                        } else {
                            prog.uniforms.push(name);
                            prog.uniforms.len() as u32 - 1
                        }
                    }
                    "glDeleteShader" => {
                        if !p.programs.values().any(|v| v.shaders.contains(&key)) {
                            p.shaders.remove(&key);
                        }
                        0
                    }
                    "glDeleteProgram" => {
                        p.programs.remove(&key);
                        0
                    }
                    _ => {
                        if let Some(prog) = p
                            .programs
                            .get_mut(&p.current)
                            .filter(|v| (key as usize) < v.uniforms.len())
                        {
                            let value = match op {
                                "glUniform1i" => UniformValue::Int(y as i32),
                                "glUniformMatrix4fv" | "glUniformMatrix3fv" | "glUniform2fv" | "glUniform3fv" | "glUniform4fv" => {
                                    let (ptr, n) = match op {
                                        "glUniform2fv" => (z, 2),
                                        "glUniform3fv" => (z, 3),
                                        "glUniform4fv" => (z, 4),
                                        "glUniformMatrix3fv" => (t, 9),
                                        _ => (t, 16),
                                    };
                                    let Some(bytes) = mem.read_bytes(ptr, n * 4).ok() else {
                                        ctx.fail(0x502);
                                        return StubOutcome::Return(0);
                                    };
                                    UniformValue::Floats(bytes.chunks_exact(4).map(|p| {
                                        f32::from_le_bytes(p.try_into().unwrap())
                                    }).collect())
                                }
                                _ => UniformValue::Floats(a.fp[..(op.as_bytes()[9] - b'0') as usize]
                                    .iter()
                                    .map(|&v| f32::from_bits(v as u32))
                                    .collect()),
                            };
                            prog.values.insert(key as i32, value);
                        }
                        0
                    }
                };
                StubOutcome::Return(result as u64)
            }),
        );
    }
}

#[cfg(test)]
fn shader_query_gl(reg: &mut StubRegistry, mem: &mut GuestMemory, name: &str, a: &[u64]) -> u64 {
    let mut args = [0; 8];
    args[..a.len()].copy_from_slice(a);
    match reg.dispatch(name, args, 0, 0, 0, mem) {
        Some(StubOutcome::Return(v)) => v,
        out => panic!("{name}: {out:?}"),
    }
}

#[test]
fn shader_source_query_preserves_submitted_bytes_and_capacity() {
    let mut reg = StubRegistry::with_builtins();
    let state = Arc::new(Mutex::new(FrameworkState::new()));
    super::install(&mut reg, state.clone());
    state.lock().unwrap().current_context = 1;
    let mut mem = GuestMemory::new();
    mem.map_region(0x1000, 0x1000);
    let gl = shader_query_gl;
    let shader = gl(&mut reg, &mut mem, "glCreateShader", &[0x8b31]);

    // The source is not shader compiler input yet; both explicit-length and
    // NUL-terminated source strings are copied as guest bytes, not UTF-8.
    mem.write_bytes(0x1100, b"a\0\xff").unwrap();
    mem.write_bytes(0x1120, b"\xfez\0ignored").unwrap();
    mem.write_u64(0x1200, 0x1100).unwrap();
    mem.write_u64(0x1208, 0x1120).unwrap();
    mem.write_u32(0x1220, 3).unwrap();
    mem.write_u32(0x1224, (-7_i32) as u32).unwrap();
    gl(
        &mut reg,
        &mut mem,
        "glShaderSource",
        &[shader, 2, 0x1200, 0x1220],
    );
    gl(
        &mut reg,
        &mut mem,
        "glGetShaderiv",
        &[shader, 0x8b88, 0x1300],
    );
    assert_eq!(mem.read_u32(0x1300).unwrap(), 6);

    mem.write_bytes(0x1310, &[0xa5; 8]).unwrap();
    gl(
        &mut reg,
        &mut mem,
        "glGetShaderSource",
        &[shader, 4, 0x1300, 0x1310],
    );
    assert_eq!(mem.read_u32(0x1300).unwrap(), 3);
    assert_eq!(
        mem.read_bytes(0x1310, 8).unwrap(),
        b"a\0\xff\0\xa5\xa5\xa5\xa5"
    );
    gl(
        &mut reg,
        &mut mem,
        "glGetShaderSource",
        &[shader, 8, 0, 0x1310],
    );
    assert_eq!(
        mem.read_bytes(0x1310, 8).unwrap(),
        b"a\0\xff\xfez\0\xa5\xa5"
    );
    assert_eq!(gl(&mut reg, &mut mem, "glGetError", &[]), 0);
}

#[test]
fn shader_source_query_handles_empty_capacity_and_errors_without_writes() {
    let mut reg = StubRegistry::with_builtins();
    let state = Arc::new(Mutex::new(FrameworkState::new()));
    super::install(&mut reg, state.clone());
    state.lock().unwrap().current_context = 1;
    let mut mem = GuestMemory::new();
    mem.map_region(0x1000, 0x1000);
    let gl = shader_query_gl;
    let shader = gl(&mut reg, &mut mem, "glCreateShader", &[0x8b30]);
    let program = gl(&mut reg, &mut mem, "glCreateProgram", &[]);
    gl(
        &mut reg,
        &mut mem,
        "glGetShaderiv",
        &[shader, 0x8b88, 0x1300],
    );
    assert_eq!(mem.read_u32(0x1300).unwrap(), 0);

    mem.write_bytes(0x1310, &[0xa5; 4]).unwrap();
    mem.write_u32(0x1300, 7).unwrap();
    gl(
        &mut reg,
        &mut mem,
        "glGetShaderSource",
        &[shader, 0, 0x1300, 0],
    );
    assert_eq!(mem.read_u32(0x1300).unwrap(), 0);
    assert_eq!(mem.read_bytes(0x1310, 4).unwrap(), [0xa5; 4]);
    gl(
        &mut reg,
        &mut mem,
        "glGetShaderSource",
        &[shader, 1, 0x1300, 0x1310],
    );
    assert_eq!(mem.read_bytes(0x1310, 4).unwrap(), [0, 0xa5, 0xa5, 0xa5]);
    assert_eq!(gl(&mut reg, &mut mem, "glGetError", &[]), 0);

    // Empty source explicitly submitted differs from a newly created shader.
    gl(&mut reg, &mut mem, "glShaderSource", &[shader, 0, 0, 0]);
    gl(
        &mut reg,
        &mut mem,
        "glGetShaderiv",
        &[shader, 0x8b88, 0x1300],
    );
    assert_eq!(mem.read_u32(0x1300).unwrap(), 1);
    mem.write_bytes(0x1310, &[0xa5; 4]).unwrap();
    for (a, expected) in [
        ([shader, u32::MAX as u64, 0x1300, 0x1310], 0x501),
        ([63, 4, 0x1300, 0x1310], 0x501),
        ([program, 4, 0x1300, 0x1310], 0x502),
        ([shader, 4, 0x1ffe, 0x1310], 0x502),
        ([shader, 4, 0x1300, 0], 0x502),
    ] {
        gl(&mut reg, &mut mem, "glGetShaderSource", &a);
        assert_eq!(gl(&mut reg, &mut mem, "glGetError", &[]), expected);
        assert_eq!(mem.read_u32(0x1300).unwrap(), 1);
        assert_eq!(mem.read_bytes(0x1310, 4).unwrap(), [0xa5; 4]);
    }
    for (key, destination, expected) in [
        (63, 0x1300, 0x501),
        (program, 0x1300, 0x502),
        (shader, 0, 0x502),
    ] {
        gl(
            &mut reg,
            &mut mem,
            "glGetShaderiv",
            &[key, 0x8b88, destination],
        );
        assert_eq!(gl(&mut reg, &mut mem, "glGetError", &[]), expected);
        assert_eq!(mem.read_u32(0x1300).unwrap(), 1);
    }
}

#[test]
fn first_gl_call_allocates_the_current_context() {
    let mut reg = StubRegistry::with_builtins();
    let state = Arc::new(Mutex::new(FrameworkState::new()));
    install(&mut reg, state.clone());
    let mut mem = GuestMemory::new();
    assert_eq!(
        reg.dispatch("glCreateProgram", [0; 8], 0, 0, 0, &mut mem),
        Some(StubOutcome::Return(0))
    );
    state.lock().unwrap().current_context = 1;
    assert_eq!(
        reg.dispatch("glCreateProgram", [0; 8], 0, 0, 0, &mut mem),
        Some(StubOutcome::Return(1))
    );
    state.lock().unwrap().current_context = 2;
    assert_eq!(
        reg.dispatch(
            "glCreateShader",
            [0x8b31, 0, 0, 0, 0, 0, 0, 0],
            0,
            0,
            0,
            &mut mem
        ),
        Some(StubOutcome::Return(1))
    );
    let g = state.lock().unwrap();
    assert!(g.gl[&1].pipeline.programs.contains_key(&1));
    assert!(g.gl[&1].pipeline.shaders.is_empty());
    assert!(g.gl[&2].pipeline.shaders.contains_key(&1));
    assert!(g.gl[&2].pipeline.programs.is_empty());
}

#[test]
fn textured_triangle_strip_submits_guest_bytes_only_after_present() {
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
    super::install(&mut reg, state.clone());
    state.lock().unwrap().current_context = 1;
    let mut mem = GuestMemory::new();
    mem.map_region(0x1000, 0x3000);
    let prog = gl(&mut reg, &mut mem, "glCreateProgram", &[]);
    for (stage, source, address) in [
        (
            0x8b31,
            "attribute vec4 p; attribute vec4 pigment; attribute vec2 coord; uniform mat4 world; varying lowp vec4 shade; varying mediump vec2 lookup; void main(){shade=pigment; gl_Position=world*p; lookup=coord;}\0",
            0x1200,
        ),
        (
            0x8b30,
            "precision mediump float; uniform sampler2D page; varying mediump vec2 lookup; varying lowp vec4 shade; void main(){gl_FragColor=shade*texture2D(page,lookup);}\0",
            0x1400,
        ),
    ] {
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
        gl(&mut reg, &mut mem, "glAttachShader", &[prog, shader]);
    }
    for (slot, name) in [
        (5, b"p\0".as_slice()),
        (2, &b"pigment\0"[..]),
        (6, &b"coord\0"[..]),
    ] {
        mem.write_bytes(0x1600, name).unwrap();
        gl(
            &mut reg,
            &mut mem,
            "glBindAttribLocation",
            &[prog, slot, 0x1600],
        );
    }
    gl(&mut reg, &mut mem, "glLinkProgram", &[prog]);
    gl(&mut reg, &mut mem, "glUseProgram", &[prog]);
    mem.write_bytes(0x1600, b"world\0").unwrap();
    let mvp = gl(&mut reg, &mut mem, "glGetUniformLocation", &[prog, 0x1600]);
    let matrix: Vec<u8> = [
        2.0f32, 0., 0., 0., 0., 2., 0., 0., 0., 0., 1., 0., -1., -1., 0., 1.,
    ]
    .into_iter()
    .flat_map(f32::to_le_bytes)
    .collect();
    mem.write_bytes(0x1700, &matrix).unwrap();
    gl(
        &mut reg,
        &mut mem,
        "glUniformMatrix4fv",
        &[mvp, 1, 0, 0x1700],
    );
    mem.write_bytes(0x1600, b"page\0").unwrap();
    let sampler = gl(&mut reg, &mut mem, "glGetUniformLocation", &[prog, 0x1600]);
    gl(&mut reg, &mut mem, "glUniform1i", &[sampler, 3]);

    let tex = Arc::new(Texture {
        size: [1, 1],
        rgba: vec![21, 89, 134, 255],
    });
    {
        let mut g = state.lock().unwrap();
        let ctx = g.gl.get_mut(&1).unwrap();
        ctx.textures.insert(99, tex.clone());
        ctx.texture_units.insert(3, 99);
    }
    let mut bytes = Vec::new();
    for (x, y) in [(0.0f32, 0.0f32), (1.0, 0.0), (0.0, 1.0), (1.0, 1.0)] {
        bytes.extend(x.to_le_bytes());
        bytes.extend(y.to_le_bytes());
        bytes.extend([255, 128, 64, 255]);
        bytes.extend(x.to_le_bytes());
        bytes.extend(y.to_le_bytes());
    }
    mem.write_bytes(0x1900, &bytes).unwrap();
    gl(&mut reg, &mut mem, "glBindBuffer", &[0x8892, 77]);
    gl(
        &mut reg,
        &mut mem,
        "glBufferData",
        &[0x8892, bytes.len() as u64, 0x1900, 0x88e4],
    );
    for (slot, size, ty, normalized, offset) in [
        (5, 2, 0x1406, 0, 0),
        (2, 4, 0x1401, 1, 8),
        (6, 2, 0x1406, 0, 12),
    ] {
        gl(
            &mut reg,
            &mut mem,
            "glVertexAttribPointer",
            &[slot, size, ty, normalized, 20, offset],
        );
        gl(&mut reg, &mut mem, "glEnableVertexAttribArray", &[slot]);
    }
    gl(&mut reg, &mut mem, "glDrawArrays", &[5, 0, 4]);
    let mut g = state.lock().unwrap();
    let ctx = g.gl.get_mut(&1).unwrap();
    assert!(ctx.front.is_none());
    ctx.present((390., 844.));
    let SceneNode::Surface { draws, .. } = ctx.front.as_ref().unwrap() else {
        panic!("no presented surface")
    };
    assert_eq!(draws.len(), 1);
    let batch = &draws[0];
    assert_eq!(batch.texture.as_deref(), Some(tex.as_ref()));
    assert_eq!(batch.vertices.len(), 6);
    assert_eq!(batch.vertices[0].pos, [0., 1.]);
    assert_eq!(batch.vertices[2].pos, [0., 0.]);
    assert_eq!(batch.vertices[5].uv, [1., 1.]);
    assert_eq!(batch.vertices[0].color, [255, 128, 64, 255]);

    // GL viewport offsets are measured from the drawable's bottom-left.
    drop(g);
    gl(&mut reg, &mut mem, "glViewport", &[30, 110, 210, 320]);
    gl(&mut reg, &mut mem, "glDrawArrays", &[5, 0, 4]);
    assert_eq!(gl(&mut reg, &mut mem, "glGetError", &[]), 0);
    let mut g = state.lock().unwrap();
    let ctx = g.gl.get_mut(&1).unwrap();
    ctx.present((390., 844.));
    let SceneNode::Surface { draws, .. } = ctx.front.as_ref().unwrap() else {
        panic!("no presented surface")
    };
    assert_eq!(draws.len(), 1);
    let vertices = &draws[0].vertices;
    assert_eq!(vertices.len(), 6);
    assert_eq!(vertices[0].pos, [30. / 390., 734. / 844.]);
    assert_eq!(vertices[2].pos, [30. / 390., 414. / 844.]);
    assert_eq!(vertices[5].pos, [240. / 390., 414. / 844.]);
}

#[test]
fn solid_and_texture_only_meshes_use_guest_color_uv_and_sampler_state() {
    fn gl(r: &mut StubRegistry, m: &mut GuestMemory, name: &str, a: &[u64]) -> u64 {
        let mut args = [0; 8];
        args[..a.len()].copy_from_slice(a);
        match r.dispatch(name, args, 0, 0, 0, m) {
            Some(StubOutcome::Return(v)) => v,
            out => panic!("{name}: {out:?}"),
        }
    }

    let position = "attribute vec2 p; void main(){gl_Position=vec4(p,0.0,1.0);}";
    let attr = "attribute vec2 p; attribute vec4 pigment; varying lowp vec4 shade; void main(){shade=pigment; gl_Position=vec4(p,0.0,1.0);}";
    let uv = "attribute vec2 p; attribute vec2 coord; varying vec2 q; void main(){gl_Position=vec4(p,0.0,1.0); q=coord;}";
    let tint = "precision mediump float; uniform vec4 fill; void main(){gl_FragColor=fill;}";
    let vertex_uniform = "attribute vec4 idle; attribute vec4 position; uniform float dotSize; uniform mat4 camera; uniform vec4 fill; varying vec4 flatColor; void main(){gl_Position=camera*position; gl_PointSize=dotSize; flatColor=fill;}";
    for (mode, vs, fs) in [
        ("vertex-uniform", vertex_uniform, "precision mediump float; varying vec4 flatColor; void main(){gl_FragColor=flatColor;}"),
        ("uniform", position, tint),
        ("default-uniform", position, tint),
        ("attribute", attr, "precision mediump float; varying lowp vec4 shade; void main(){gl_FragColor=shade;}"),
        ("texture", uv, "precision mediump float; varying vec2 q; uniform sampler2D page; void main(){gl_FragColor=texture2D(page,q);}"),
        ("neutral", uv, "precision mediump float; varying vec2 q; uniform sampler2D page; uniform float tiles; void main(){vec2 sampled=q; if(tiles!=1.0){sampled.x+=0.125;} gl_FragColor=texture2D(page,sampled);}"),
        ("unsupported", uv, "precision mediump float; varying vec2 q; uniform sampler2D page; void main(){gl_FragColor=texture2D(page,q).bgra;}"),
    ] {
        let mut reg = StubRegistry::with_builtins();
        let state = Arc::new(Mutex::new(FrameworkState::new()));
        super::install(&mut reg, state.clone());
        state.lock().unwrap().current_context = 1;
        let mut mem = GuestMemory::new();
        mem.map_region(0x1000, 0x3000);
        let prog = gl(&mut reg, &mut mem, "glCreateProgram", &[]);
        for (stage, source, address) in [(0x8b31, vs, 0x1200), (0x8b30, fs, 0x1400)] {
            mem.write_bytes(address, source.as_bytes()).unwrap();
            mem.write_u64(0x1100, address).unwrap();
            mem.write_u32(0x1110, source.len() as u32).unwrap();
            let shader = gl(&mut reg, &mut mem, "glCreateShader", &[stage]);
            gl(&mut reg, &mut mem, "glShaderSource", &[shader, 1, 0x1100, 0x1110]);
            gl(&mut reg, &mut mem, "glCompileShader", &[shader]);
            gl(&mut reg, &mut mem, "glAttachShader", &[prog, shader]);
        }
        let bindings: &[(u64, &[u8])] = if mode == "vertex-uniform" {
            &[(0, b"unused_requested_name\0")]
        } else {
            &[(5, b"p\0"), (2, b"pigment\0"), (7, b"coord\0")]
        };
        for &(slot, name) in bindings {
            mem.write_bytes(0x1600, name).unwrap();
            gl(&mut reg, &mut mem, "glBindAttribLocation", &[prog, slot, 0x1600]);
        }
        gl(&mut reg, &mut mem, "glLinkProgram", &[prog]);
        gl(&mut reg, &mut mem, "glUseProgram", &[prog]);

        let tex = Arc::new(Texture { size: [1, 1], rgba: vec![30, 60, 90, 255] });
        if mode == "uniform" || mode == "vertex-uniform" {
            mem.write_bytes(0x1600, b"fill\0").unwrap();
            let loc = gl(&mut reg, &mut mem, "glGetUniformLocation", &[prog, 0x1600]);
            let rgba: Vec<_> = [0.25f32, 0.5, 0.75, 1.0].into_iter().flat_map(f32::to_le_bytes).collect();
            mem.write_bytes(0x1700, &rgba).unwrap();
            gl(&mut reg, &mut mem, "glUniform4fv", &[loc, 1, 0x1700]);
        } else if matches!(mode, "texture" | "neutral") {
            mem.write_bytes(0x1600, b"page\0").unwrap();
            let loc = gl(&mut reg, &mut mem, "glGetUniformLocation", &[prog, 0x1600]);
            gl(&mut reg, &mut mem, "glUniform1i", &[loc, 3]);
            let mut g = state.lock().unwrap();
            let ctx = g.gl.get_mut(&1).unwrap();
            ctx.textures.insert(99, tex.clone());
            ctx.texture_units.insert(3, 99);
        }

        if mode == "vertex-uniform" {
            mem.write_bytes(0x1600, b"camera\0").unwrap();
            let loc = gl(&mut reg, &mut mem, "glGetUniformLocation", &[prog, 0x1600]);
            let transform: Vec<_> = [
                1.0f32, 0.0, 0.0, 0.0,
                0.0, 1.0, 0.0, 0.0,
                0.0, 0.0, 1.0, 0.0,
                0.0, 0.0, 0.0, 1.0,
            ].into_iter().flat_map(f32::to_le_bytes).collect();
            mem.write_bytes(0x1740, &transform).unwrap();
            gl(&mut reg, &mut mem, "glUniformMatrix4fv", &[loc, 1, 0, 0x1740]);
        }
        let positions: Vec<_> = [-1.0f32, -1.0, 1.0, -1.0, -1.0, 1.0]
            .into_iter().flat_map(f32::to_le_bytes).collect();
        mem.write_bytes(0x2000, &positions).unwrap();
        mem.write_bytes(0x2040, &[255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255]).unwrap();
        let coords: Vec<_> = [0.125f32, 0.25, 0.5, 0.25, 0.75, 0.5]
            .into_iter().flat_map(f32::to_le_bytes).collect();
        mem.write_bytes(0x2080, &coords).unwrap();
        for (slot, size, kind, normalized, ptr) in [
            (if mode == "vertex-uniform" { 0 } else { 5 }, 2, 0x1406, 0, 0x2000),
            (2, 4, 0x1401, 1, 0x2040),
            (7, 2, 0x1406, 0, 0x2080),
        ] {
            if (slot == 2 && mode != "attribute") || (slot == 7 && !matches!(mode, "texture" | "neutral")) {
                continue;
            }
            gl(&mut reg, &mut mem, "glVertexAttribPointer", &[slot, size, kind, normalized, 0, ptr]);
            gl(&mut reg, &mut mem, "glEnableVertexAttribArray", &[slot]);
        }
        let set_tiles = |reg: &mut StubRegistry, mem: &mut GuestMemory, loc, value: f32| {
            assert_eq!(reg.dispatch_fp(
                "glUniform1f", [loc, 0, 0, 0, 0, 0, 0, 0],
                [u64::from(value.to_bits()), 0, 0, 0, 0, 0, 0, 0], 0, 0, 0, [0; 31], mem
            ), Some(StubOutcome::Return(0)));
        };
        let guard = if mode == "neutral" {
            mem.write_bytes(0x1600, b"tiles\0").unwrap();
            let loc = gl(&mut reg, &mut mem, "glGetUniformLocation", &[prog, 0x1600]);
            assert_ne!(loc, u64::from(u32::MAX));
            // GL initializes tiles to 0; the actual guarded operation is active.
            gl(&mut reg, &mut mem, "glDrawArrays", &[4, 0, 3]);
            assert_eq!(gl(&mut reg, &mut mem, "glGetError", &[]), 0x502);
            assert!(state.lock().unwrap().gl[&1].back.is_empty());
            set_tiles(&mut reg, &mut mem, loc, 1.0);
            Some(loc)
        } else {
            None
        };
        gl(&mut reg, &mut mem, "glDrawArrays", &[4, 0, 3]);
        let error = gl(&mut reg, &mut mem, "glGetError", &[]);
        let g = state.lock().unwrap();
        let ctx = &g.gl[&1];
        if mode == "unsupported" {
            assert_eq!(error, 0x502);
            assert!(ctx.back.is_empty());
            assert_eq!(ctx.pipeline.programs[&(prog as u32)].mesh_error,
                Some("unsupported fragment color expression"));
            continue;
        }
        assert_eq!(error, 0, "{mode}");
        let [draw] = ctx.back.as_slice() else { panic!("{mode}: expected one draw") };
        assert_eq!(draw.vertices.len(), 3);
        assert_eq!(draw.vertices[0].pos, [0.0, 1.0]);
        assert_eq!(draw.vertices[1].pos, [1.0, 1.0]);
        assert_eq!(draw.vertices[2].pos, [0.0, 0.0]);
        if matches!(mode, "texture" | "neutral") {
            assert_eq!(draw.texture.as_deref(), Some(tex.as_ref()));
            assert_eq!(draw.vertices[0].uv, [0.125, 0.25]);
            assert_eq!(draw.vertices[2].uv, [0.75, 0.5]);
            assert!(draw.vertices.iter().all(|v| v.color == [255; 4]));
        } else {
            assert!(draw.texture.is_none());
            let actual: Vec<_> = draw.vertices.iter().map(|v| v.color).collect();
            let expected = match mode {
                "uniform" | "vertex-uniform" => [[64, 128, 191, 255]; 3],
                "default-uniform" => [[0; 4]; 3],
                _ => [[255, 0, 0, 255], [0, 255, 0, 255], [0, 0, 255, 255]],
            };
            assert_eq!(actual, expected);
        }
        drop(g);
        if let Some(loc) = guard {
            set_tiles(&mut reg, &mut mem, loc, 0.5);
            gl(&mut reg, &mut mem, "glDrawArrays", &[4, 0, 3]);
            assert_eq!(gl(&mut reg, &mut mem, "glGetError", &[]), 0x502);
            assert_eq!(state.lock().unwrap().gl[&1].back.len(), 1);
            set_tiles(&mut reg, &mut mem, loc, 1.0);
            gl(&mut reg, &mut mem, "glDrawArrays", &[4, 0, 3]);
            assert_eq!(gl(&mut reg, &mut mem, "glGetError", &[]), 0);
            assert_eq!(state.lock().unwrap().gl[&1].back.len(), 2);
        }
    }
}
