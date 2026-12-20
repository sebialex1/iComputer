//! OpenGL ES vertex and index buffer stores.
use super::*;

const LIMIT_NAMES: usize = 65_536;
const LIMIT_BUFFER: usize = 32 * 1024 * 1024;
const LIMIT_CONTEXT: usize = 128 * 1024 * 1024;
const ENUM: u32 = 0x500;
const VALUE: u32 = 0x501;
const OP: u32 = 0x502;
const OOM: u32 = 0x505;
const WRITE_ONLY: u32 = 0x88b9;
const BUFFER_ACCESS: u32 = 0x88bb;
const BUFFER_MAPPED: u32 = 0x88bc;
const MAP_POINTER: u32 = 0x88bd;
const ARRAY: u32 = 0x8892;
const ELEMENT: u32 = 0x8893;
pub(super) const ARRAY_BINDING: u32 = 0x8894;
pub(super) const ELEMENT_BINDING: u32 = 0x8895;
pub(super) type Binding = Option<Arc<Buffer>>;

#[derive(Debug)]
struct Storage {
    revision: u64,
    bytes: Vec<u8>,
    usage: u32,
    mapping: Option<u64>,
}

#[derive(Debug)]
pub(super) struct Buffer {
    name: u32,
    storage: Mutex<Storage>,
    budget: Arc<Mutex<usize>>,
}

pub(super) struct ReadView<'a>(std::sync::MutexGuard<'a, Storage>);

fn revision() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

impl ReadView<'_> {
    pub(super) fn revision(&self) -> Option<u64> {
        self.0.mapping.is_none().then_some(self.0.revision)
    }
    pub(super) fn range(&self, offset: u64, len: usize) -> Option<&[u8]> {
        let start = usize::try_from(offset).ok()?;
        if self.0.mapping.is_some() {
            return None;
        }
        self.0.bytes.get(start..start.checked_add(len)?)
    }
}

impl Buffer {
    pub(super) fn read_view(&self) -> ReadView<'_> {
        ReadView(self.storage.lock().unwrap())
    }

    pub(super) fn with_range<T>(
        &self,
        offset: u64,
        len: usize,
        read: impl FnOnce(&[u8]) -> T,
    ) -> Option<T> {
        let start = usize::try_from(offset).ok()?;
        let store = self.storage.lock().unwrap();
        if store.mapping.is_some() {
            return None;
        }
        Some(read(store.bytes.get(start..start.checked_add(len)?)?))
    }

    fn replace(&self, size: usize, ptr: u64, usage: u32, mem: &mut GuestMemory) -> Result<(), u32> {
        if size > LIMIT_BUFFER {
            return Err(OOM);
        }
        if size != 0 && ptr != 0 && !mem.is_mapped(ptr, size as u64) {
            return Err(OP);
        }
        let mut storage = self.storage.lock().unwrap();
        let mut budget = self.budget.lock().unwrap();
        let used = *budget - storage.bytes.len() + size;
        if used > LIMIT_CONTEXT {
            return Err(OOM);
        }
        let mut data = Vec::new();
        data.try_reserve_exact(size).map_err(|_| OOM)?;
        if ptr == 0 {
            data.resize(size, 0);
        } else {
            for i in (0..size).step_by(4096) {
                let chunk = mem
                    .read_bytes(ptr + i as u64, (size - i).min(4096))
                    .map_err(|_| OP)?;
                data.extend_from_slice(&chunk);
            }
        }
        if let Some(addr) = storage.mapping.take() {
            mem.release_scratch(addr);
        }
        storage.revision = revision();
        storage.bytes = data;
        storage.usage = usage;
        *budget = used;
        Ok(())
    }

    fn update(&self, offset: usize, size: usize, ptr: u64, mem: &GuestMemory) -> Result<(), u32> {
        let mut storage = self.storage.lock().unwrap();
        if storage.mapping.is_some() {
            return Err(OP);
        }
        let end = offset.checked_add(size).ok_or(VALUE)?;
        storage.revision = revision();
        let dest = storage.bytes.get_mut(offset..end).ok_or(VALUE)?;
        if size == 0 {
            return Ok(());
        }
        if ptr == 0 || !mem.is_mapped(ptr, size as u64) {
            return Err(OP);
        }
        for (i, dest) in dest.chunks_mut(4096).enumerate() {
            let chunk = mem
                .read_bytes(ptr + (i * 4096) as u64, dest.len())
                .map_err(|_| OP)?;
            dest.copy_from_slice(&chunk);
        }
        Ok(())
    }
    fn map(&self, mem: &mut GuestMemory) -> Result<u64, u32> {
        let mut storage = self.storage.lock().unwrap();
        if storage.mapping.is_some() {
            return Err(OP);
        }
        let addr = mem
            .allocate_scratch(storage.bytes.len() as u64)
            .ok_or(OOM)?;
        if mem.write_bytes(addr, &storage.bytes).is_err() {
            mem.release_scratch(addr);
            return Err(OOM);
        }
        storage.mapping = Some(addr);
        Ok(addr)
    }

    fn unmap(&self, mem: &mut GuestMemory) -> Result<u64, u32> {
        let mut storage = self.storage.lock().unwrap();
        let addr = storage.mapping.take().ok_or(OP)?;
        let copied = match mem.read_bytes(addr, storage.bytes.len()) {
            Ok(data) => {
                storage.revision = revision();
                storage.bytes.copy_from_slice(&data);
                true
            }
            Err(_) => false,
        };
        mem.release_scratch(addr);
        Ok(u64::from(copied))
    }
}

impl Drop for Buffer {
    fn drop(&mut self) {
        *self.budget.lock().unwrap() -= self.storage.get_mut().unwrap().bytes.len();
    }
}

pub(super) fn name(binding: &Binding) -> u32 {
    binding.as_ref().map_or(0, |p| p.name)
}

fn clear_if(binding: &mut Binding, deleted: &Arc<Buffer>) {
    if binding.as_ref().is_some_and(|p| Arc::ptr_eq(p, deleted)) {
        *binding = None;
    }
}

#[derive(Clone, Debug, Default)]
pub(super) struct Buffers {
    next: u32,
    names: HashMap<u32, Binding>,
    budget: Arc<Mutex<usize>>,
    pub(super) array: Binding,
}

impl Buffers {
    fn generate(&mut self, n: i32, ptr: u64, mem: &mut GuestMemory) -> Result<(), u32> {
        let count = usize::try_from(n).map_err(|_| VALUE)?;
        if count == 0 {
            return Ok(());
        }
        if count + self.names.len() > LIMIT_NAMES {
            return Err(OOM);
        }
        if ptr == 0 || !mem.is_mapped(ptr, count as u64 * 4) {
            return Err(OP);
        }
        let mut next = self.next;
        let mut reserved = Vec::with_capacity(count);
        while reserved.len() < count {
            next = next.checked_add(1).ok_or(OOM)?;
            if !self.names.contains_key(&next) {
                reserved.push(next);
            }
        }
        let data: Vec<u8> = reserved
            .iter()
            .copied()
            .flat_map(u32::to_le_bytes)
            .collect();
        mem.write_bytes(ptr, &data).map_err(|_| OP)?;
        self.names.extend(reserved.into_iter().map(|n| (n, None)));
        self.next = next;
        Ok(())
    }

    fn bind(&mut self, n: u32) -> Result<Binding, u32> {
        if n == 0 {
            return Ok(None);
        }
        if self.names.len() >= LIMIT_NAMES && !self.names.contains_key(&n) {
            return Err(OOM);
        }
        let budget = &self.budget;
        let slot = self.names.entry(n).or_default();
        Ok(Some(Arc::clone(slot.get_or_insert_with(|| {
            Arc::new(Buffer {
                name: n,
                storage: Mutex::new(Storage {
                    revision: revision(),
                    bytes: Vec::new(),
                    usage: 0x88e4,
                    mapping: None,
                }),
                budget: budget.clone(),
            })
        }))))
    }

    fn delete_names(
        &mut self,
        n: i32,
        ptr: u64,
        mem: &GuestMemory,
    ) -> Result<Vec<Arc<Buffer>>, u32> {
        let n = usize::try_from(n).map_err(|_| VALUE)?;
        if n == 0 {
            return Ok(Vec::new());
        }
        if n > LIMIT_NAMES {
            return Err(OOM);
        }
        if ptr == 0 {
            return Err(OP);
        }
        let bytes = mem.read_bytes(ptr, n * 4).map_err(|_| OP)?;
        let mut deleted = Vec::new();
        for word in bytes.chunks_exact(4) {
            let id = u32::from_le_bytes(word.try_into().expect("chunk length"));
            if let Some(Some(object)) = self.names.remove(&id) {
                deleted.push(object);
            }
        }
        Ok(deleted)
    }
}

fn binding(context: &mut Context, target: u32) -> Result<&mut Binding, u32> {
    match target {
        ARRAY => Ok(&mut context.buffers.array),
        ELEMENT => Ok(&mut context.vaos.current_mut().element),
        _ => Err(ENUM),
    }
}

fn execute(op: &str, c: &mut Context, args: [u64; 8], mem: &mut GuestMemory) -> Result<u64, u32> {
    let [a, b, d, e, ..] = args;
    let key = a as u32;
    match op {
        "glGenBuffers" => c.buffers.generate(a as i32, b, mem)?,
        "glIsBuffer" => return Ok(c.buffers.names.get(&key).is_some_and(Option::is_some) as u64),
        "glDeleteBuffers" => {
            for deleted in c.buffers.delete_names(a as i32, b, mem)? {
                if let Some(addr) = deleted.storage.lock().unwrap().mapping.take() {
                    mem.release_scratch(addr);
                }
                clear_if(&mut c.buffers.array, &deleted);
                let active = c.vaos.current_mut();
                clear_if(&mut active.element, &deleted);
                for attr in &mut active.attrs {
                    clear_if(&mut attr.buffer, &deleted);
                }
            }
        }
        "glBindBuffer" => {
            if !matches!(key, ARRAY | ELEMENT) {
                return Err(ENUM);
            }
            let active = c.buffers.bind(b as u32)?;
            *binding(c, key)? = active;
        }
        _ => {
            if (op == "glMapBufferOES" && b as u32 != WRITE_ONLY)
                || (op == "glGetBufferPointervOES" && b as u32 != MAP_POINTER)
            {
                return Err(ENUM);
            }
            let object = binding(c, key)?.as_ref().ok_or(OP)?;
            match op {
                "glBufferData" => {
                    let usage = e as u32;
                    if !matches!(usage, 0x88e0 | 0x88e4 | 0x88e8) {
                        return Err(ENUM);
                    }
                    object.replace(usize::try_from(b as i64).map_err(|_| VALUE)?, d, usage, mem)?;
                }
                "glBufferSubData" => object.update(
                    usize::try_from(b as i64).map_err(|_| VALUE)?,
                    usize::try_from(d as i64).map_err(|_| VALUE)?,
                    e,
                    mem,
                )?,
                "glMapBufferOES" => return object.map(mem),
                "glUnmapBufferOES" | "glUnmapBuffer" => return object.unmap(mem),
                "glGetBufferPointervOES" => {
                    let ptr = object.storage.lock().unwrap().mapping.unwrap_or(0);
                    if d == 0 {
                        return Err(OP);
                    }
                    mem.write_u64(d, ptr).map_err(|_| OP)?;
                }
                "glGetBufferParameteriv" => {
                    let s = object.storage.lock().unwrap();
                    let out = match b as u32 {
                        0x8764 => s.bytes.len() as u32,
                        0x8765 => s.usage,
                        BUFFER_ACCESS => WRITE_ONLY,
                        BUFFER_MAPPED => u32::from(s.mapping.is_some()),
                        _ => return Err(ENUM),
                    };
                    if d == 0 {
                        return Err(OP);
                    }
                    mem.write_u32(d, out).map_err(|_| OP)?;
                }
                _ => return Err(ENUM),
            }
        }
    }
    Ok(0)
}

pub(super) fn install(reg: &mut StubRegistry, state: Arc<Mutex<FrameworkState>>) {
    for op in [
        "glGenBuffers",
        "glBindBuffer",
        "glBufferData",
        "glBufferSubData",
        "glDeleteBuffers",
        "glIsBuffer",
        "glGetBufferParameteriv",
        "glMapBufferOES",
        "glUnmapBufferOES",
        "glUnmapBuffer",
        "glGetBufferPointervOES",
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
                match execute(op, context, a.args, mem) {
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

#[test]
fn room_input_revisions_follow_buffer_edits_and_reuse() {
    let mut buffers = Buffers::default();
    let mut mem = GuestMemory::new();
    mem.map_region(0x1000, 16);
    let b = buffers.bind(7).unwrap().unwrap();
    let rev = || b.read_view().revision();
    let empty = rev();
    b.replace(16, 0, 0x88e4, &mut mem).unwrap();
    let initial = rev();
    assert_ne!(empty, initial);
    b.update(0, 4, 0x1000, &mut mem).unwrap();
    let edited = rev();
    assert_ne!(initial, edited);
    b.map(&mut mem).unwrap();
    assert_eq!(rev(), None);
    b.unmap(&mut mem).unwrap();
    assert_ne!(edited, rev());
    buffers.names.remove(&7);
    assert_ne!(
        rev(),
        buffers.bind(7).unwrap().unwrap().read_view().revision()
    );
}
