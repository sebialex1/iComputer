//! Lower the common 2D position/color/texture GLSL subset to the shell mesh.
use super::*;

#[derive(Clone, Debug, Default)]
struct Shader {
    kind: u32,
    source: String,
    compiled: bool,
}

#[derive(Clone, Debug, Default)]
struct Program {
    shaders: Vec<u32>,
    attrs: HashMap<u32, String>,
    source: String,
    uniforms: Vec<String>,
    values: HashMap<i32, Vec<f32>>,
    linked: bool,
    textured: bool,
}

#[derive(Clone, Debug, Default)]
pub(super) struct Pipeline {
    shaders: HashMap<u32, Shader>,
    programs: HashMap<u32, Program>,
    current: u32,
}

fn source(mem: &GuestMemory, count: u32, strings: u64, lengths: u64) -> Option<String> {
    if count > 64 {
        return None;
    }
    let mut result = String::new();
    for i in 0..count as u64 {
        let p = mem.read_u64(strings.checked_add(i * 8)?).ok()?;
        let n = if lengths == 0 {
            -1
        } else {
            mem.read_u32(lengths.checked_add(i * 4)?).ok()? as i32
        };
        if n > 262144 {
            return None;
        }
        if n < 0 {
            result += &mem.read_cstring(p, 262144).ok()?;
        } else {
            result += std::str::from_utf8(&mem.read_bytes(p, n as usize).ok()?).ok()?;
        }
        if result.len() > 262144 {
            return None;
        }
    }
    Some(result)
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
        "glGetProgramiv",
        "glDeleteShader",
        "glDeleteProgram",
        "glUniform1f",
        "glUniform1i",
        "glUniform2f",
        "glUniform3f",
        "glUniform4f",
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
                let Some(ctx) = g.gl.get_mut(&id) else {
                    return StubOutcome::Return(0);
                };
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
                        if let Some(shader) = p.shaders.get_mut(&key) {
                            shader.source = source(mem, y as u32, z, t).unwrap_or_default();
                            shader.compiled = false;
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
                            shader.compiled =
                                shader.source.contains("main") && shader.source.contains(output);
                            eprintln!(
                                "[gles] shader {key} bytes={} stage={:#x} 2D candidate={}",
                                shader.source.len(),
                                shader.kind,
                                shader.compiled
                            );
                        }
                        0
                    }
                    "glGetShaderiv" | "glGetProgramiv" => {
                        let value = match y {
                            0x8b81 => p.shaders.get(&key).is_some_and(|s| s.compiled) as u32,
                            0x8b82 => p.programs.get(&key).is_some_and(|s| s.linked) as u32,
                            0x8b88 => p.shaders.get(&key).map_or(0, |s| s.source.len() as u32 + 1),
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
                                    prog.source.push_str(&shader.source);
                                    prog.source.push(' ');
                                }
                            }
                            prog.linked = stages == 3;
                            prog.textured = prog.source.contains("texture2D");
                            eprintln!(
                                "[gles] program {key} linked={} texture={} attributes={:?}",
                                prog.linked, prog.textured, prog.attrs
                            );
                        }
                        0
                    }
                    "glUseProgram" => {
                        p.current = key;
                        0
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
                            let values = match op {
                                "glUniform1i" => vec![y as i32 as f32],
                                "glUniformMatrix4fv" | "glUniformMatrix3fv" | "glUniform4fv" => {
                                    let (ptr, n) = match op {
                                        "glUniform4fv" => (z, 4),
                                        "glUniformMatrix3fv" => (t, 9),
                                        _ => (t, 16),
                                    };
                                    (0..n)
                                        .filter_map(|i| {
                                            mem.read_u32(ptr.wrapping_add(i * 4))
                                                .ok()
                                                .map(f32::from_bits)
                                        })
                                        .collect()
                                }
                                _ => a.fp[..(op.as_bytes()[9] - b'0') as usize]
                                    .iter()
                                    .map(|&v| f32::from_bits(v as u32))
                                    .collect(),
                            };
                            prog.values.insert(key as i32, values);
                        }
                        0
                    }
                };
                StubOutcome::Return(result as u64)
            }),
        );
    }
}
