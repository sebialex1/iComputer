//! Vertex attribute formats and VAO-local enable/source state.
use super::*;

pub(super) const MAX_ATTRS: usize = 8;
const ENUM: u32 = 0x500;
const VALUE: u32 = 0x501;
const OP: u32 = 0x502;

#[derive(Clone, Debug)]
pub(super) struct Attribute {
    pub(super) enabled: bool,
    pub(super) size: u32,
    pub(super) kind: u32,
    pub(super) normalized: bool,
    pub(super) stride: u32,
    pub(super) offset: u64,
    pub(super) buffer: buffers::Binding,
}

impl Default for Attribute {
    fn default() -> Self {
        Self {
            enabled: false,
            size: 4,
            kind: 0x1406,
            normalized: false,
            stride: 0,
            offset: 0,
            buffer: None,
        }
    }
}

fn invoke(
    context: &mut Context,
    op: &str,
    values: [u64; 8],
    mem: &mut GuestMemory,
) -> Result<(), u32> {
    let [index, a, b, c, d, e, ..] = values;
    let index = index as u32 as usize;
    if index >= MAX_ATTRS {
        return Err(VALUE);
    }
    match op {
        "glEnableVertexAttribArray" => context.vaos.current_mut().attrs[index].enabled = true,
        "glDisableVertexAttribArray" => context.vaos.current_mut().attrs[index].enabled = false,
        "glVertexAttribPointer" => {
            let size = a as i32;
            let kind = b as u32;
            let stride = d as i32;
            if !matches!(kind, 0x1400 | 0x1401 | 0x1402 | 0x1403 | 0x1406 | 0x140c) {
                return Err(ENUM);
            }
            if !(1..=4).contains(&size) || stride < 0 {
                return Err(VALUE);
            }
            let buffer = context.buffers.array.clone();
            if context.vaos.bound != 0 && buffer.is_none() && e != 0 {
                return Err(OP);
            }
            let attr = &mut context.vaos.current_mut().attrs[index];
            *attr = Attribute {
                enabled: attr.enabled,
                size: size as u32,
                kind,
                normalized: c as u8 != 0,
                stride: stride as u32,
                offset: e,
                buffer,
            };
        }
        "glGetVertexAttribiv" => {
            let attr = &context.vaos.current().attrs[index];
            let out = match a as u32 {
                0x8622 => u32::from(attr.enabled),
                0x8623 => attr.size,
                0x8624 => attr.stride,
                0x8625 => attr.kind,
                0x886a => u32::from(attr.normalized),
                0x889f => buffers::name(&attr.buffer),
                _ => return Err(ENUM),
            };
            if b == 0 {
                return Err(OP);
            }
            mem.write_u32(b, out).map_err(|_| OP)?;
        }
        "glGetVertexAttribPointerv" => {
            if a as u32 != 0x8645 {
                return Err(ENUM);
            }
            if b == 0 {
                return Err(OP);
            }
            mem.write_u64(b, context.vaos.current().attrs[index].offset)
                .map_err(|_| OP)?;
        }
        _ => return Err(ENUM),
    }
    Ok(())
}

pub(super) fn install(reg: &mut StubRegistry, state: Arc<Mutex<FrameworkState>>) {
    for op in [
        "glEnableVertexAttribArray",
        "glDisableVertexAttribArray",
        "glVertexAttribPointer",
        "glGetVertexAttribiv",
        "glGetVertexAttribPointerv",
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
                if let Err(code) = invoke(context, op, a.args, mem) {
                    context.fail(code);
                }
                StubOutcome::Return(0)
            }),
        );
    }
}
