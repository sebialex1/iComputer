//! Darwin strdup backed by the same guest allocator as malloc/free.

use super::{stub_handler, GuestMemory, HeapState, StubOutcome, StubRegistry};
use std::sync::{Arc, Mutex};

const ENOMEM: u32 = 12;
const EFAULT: u32 = 14;
const MAX_STRING_BYTES: usize = 16 * 1024 * 1024;

fn read_terminated_bytes(mem: &GuestMemory, source: u64) -> Result<Vec<u8>, u32> {
    if source == 0 {
        return Err(EFAULT);
    }
    let mut bytes = Vec::new();
    let mut cursor = source;
    for _ in 0..MAX_STRING_BYTES {
        let byte = mem.read_u8(cursor).map_err(|_| EFAULT)?;
        bytes.push(byte);
        if byte == 0 {
            return Ok(bytes);
        }
        cursor = cursor.checked_add(1).ok_or(EFAULT)?;
    }
    // Runtime allocation limit: do not produce a truncated duplicate.
    Err(ENOMEM)
}

pub(super) fn install(reg: &mut StubRegistry, heap: Arc<Mutex<HeapState>>) {
    reg.register(
        "strdup",
        stub_handler(move |a, mem, _| {
            let failure = |errno| StubOutcome::ReturnWithErrno { value: 0, errno };
            let bytes = match read_terminated_bytes(mem, a.args[0]) {
                Ok(bytes) => bytes,
                Err(errno) => return failure(errno),
            };
            let pointer = heap.lock().unwrap().alloc(bytes.len() as u64);
            if pointer == 0 {
                return failure(ENOMEM);
            }
            if mem.write_bytes(pointer, &bytes).is_err() {
                heap.lock().unwrap().free(pointer);
                return failure(EFAULT);
            }
            StubOutcome::Return(pointer)
        }),
    );
}
