//! Vertex array object names and binding, shared by the OES and core spellings.
use super::*;

pub(super) const VERTEX_ARRAY_BINDING: u32 = 0x85b5;
const MAX_ARRAYS: u32 = 65_536;
const INVALID_VALUE: u32 = 0x501;
const INVALID_OPERATION: u32 = 0x502;
const OUT_OF_MEMORY: u32 = 0x505;

#[derive(Clone, Debug, Default)]
pub(super) struct VertexArrays {
    next: u32,
    pub(super) bound: u32,
    // A name allocated by Gen is not an object until it is first bound.
    names: HashMap<u32, Option<VertexArray>>,
    default: VertexArray,
}

#[derive(Clone, Debug, Default)]
pub(super) struct VertexArray {
    pub(super) element: buffers::Binding,
    pub(super) attrs: [vertex_attributes::Attribute; vertex_attributes::MAX_ATTRS],
}

impl VertexArrays {
    pub(super) fn current(&self) -> &VertexArray {
        if self.bound == 0 {
            &self.default
        } else {
            self.names[&self.bound].as_ref().unwrap()
        }
    }

    pub(super) fn current_mut(&mut self) -> &mut VertexArray {
        if self.bound == 0 {
            &mut self.default
        } else {
            self.names.get_mut(&self.bound).unwrap().as_mut().unwrap()
        }
    }

    pub(super) fn generate(
        &mut self,
        n: i32,
        ptr: u64,
        memory: &mut GuestMemory,
    ) -> Result<(), u32> {
        if n < 0 {
            return Err(INVALID_VALUE);
        }
        if n == 0 {
            return Ok(());
        }
        let count = n as u32;
        let last = self
            .next
            .checked_add(count)
            .filter(|_| count as usize + self.names.len() <= MAX_ARRAYS as usize)
            .ok_or(OUT_OF_MEMORY)?;
        if ptr == 0 || !memory.is_mapped(ptr, u64::from(count) * 4) {
            return Err(INVALID_OPERATION);
        }
        let mut bytes = Vec::with_capacity(count as usize * 4);
        for id in self.next + 1..=last {
            bytes.extend_from_slice(&id.to_le_bytes());
        }
        memory
            .write_bytes(ptr, &bytes)
            .map_err(|_| INVALID_OPERATION)?;
        for id in self.next + 1..=last {
            self.names.insert(id, None);
        }
        self.next = last;
        Ok(())
    }

    pub(super) fn bind(&mut self, name: u32) -> Result<(), u32> {
        if name != 0 {
            let active = self.names.get_mut(&name).ok_or(INVALID_OPERATION)?;
            active.get_or_insert_with(VertexArray::default);
        }
        self.bound = name;
        Ok(())
    }

    pub(super) fn delete(&mut self, n: i32, ptr: u64, memory: &GuestMemory) -> Result<(), u32> {
        if n < 0 {
            return Err(INVALID_VALUE);
        }
        if n == 0 {
            return Ok(());
        }
        let count = n as u32;
        if count > MAX_ARRAYS {
            return Err(OUT_OF_MEMORY);
        }
        if ptr == 0 {
            return Err(INVALID_OPERATION);
        }
        let bytes = memory
            .read_bytes(ptr, count as usize * 4)
            .map_err(|_| INVALID_OPERATION)?;
        for chunk in bytes.chunks_exact(4) {
            let id = u32::from_le_bytes(chunk.try_into().expect("chunk length"));
            if id == 0 {
                continue;
            }
            self.names.remove(&id);
            if self.bound == id {
                self.bound = 0;
            }
        }
        Ok(())
    }

    pub(super) fn is_object(&self, name: u32) -> bool {
        self.names.get(&name).is_some_and(Option::is_some)
    }
}

pub(super) fn install(reg: &mut StubRegistry, state: Arc<Mutex<FrameworkState>>) {
    #[derive(Copy, Clone)]
    enum Operation {
        Generate,
        Bind,
        Delete,
        Is,
    }
    for (name, op) in [
        ("glGenVertexArrays", Operation::Generate),
        ("glGenVertexArraysOES", Operation::Generate),
        ("glBindVertexArray", Operation::Bind),
        ("glBindVertexArrayOES", Operation::Bind),
        ("glDeleteVertexArrays", Operation::Delete),
        ("glDeleteVertexArraysOES", Operation::Delete),
        ("glIsVertexArray", Operation::Is),
        ("glIsVertexArrayOES", Operation::Is),
    ] {
        let state = state.clone();
        reg.register(
            name,
            stub_handler(move |a, mem, _| {
                let mut framework = state.lock().unwrap();
                let id = framework.current_context;
                if id == 0 {
                    return StubOutcome::Return(0);
                }
                let context = framework.gl.entry(id).or_default();
                let [value, ptr, ..] = a.args;
                let result = match op {
                    Operation::Generate => context.vaos.generate(value as i32, ptr, mem),
                    Operation::Bind => context.vaos.bind(value as u32),
                    Operation::Delete => context.vaos.delete(value as i32, ptr, mem),
                    Operation::Is => {
                        return StubOutcome::Return(context.vaos.is_object(value as u32) as u64);
                    }
                };
                if let Err(code) = result {
                    context.fail(code);
                }
                StubOutcome::Return(0)
            }),
        );
    }
}
