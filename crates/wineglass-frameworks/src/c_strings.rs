use std::collections::HashMap;
use wineglass_runtime::GuestMemory;

const SLAB: u64 = 64 * 1024;
const MAX_CAPACITY: u64 = 32 * 1024 * 1024;

/// Read-only C representations of NSString values, kept for the life of the guest.
/// Keep these separate from the finite Objective-C instance area and the libc heap.
#[derive(Debug, Default, Clone)]
pub(super) struct CStringPool {
    entries: HashMap<String, u64>,
    next: u64,
    end: u64,
    capacity: u64,
}

impl CStringPool {
    pub(super) fn get(&mut self, text: &str, mem: &mut GuestMemory) -> Option<u64> {
        if let Some(&address) = self.entries.get(text) {
            return Some(address);
        }
        let len = (text.len() as u64).checked_add(1)?;
        if len > self.end - self.next {
            let capacity = len.max(SLAB).checked_add(4095)? & !4095;
            let total = self.capacity.checked_add(capacity)?;
            if total > MAX_CAPACITY {
                return None;
            }
            self.next = mem.allocate_scratch(capacity)?;
            self.end = self.next.checked_add(capacity)?;
            self.capacity = total;
        }
        let ptr = self.next;
        let mut bytes = Vec::with_capacity(len as usize);
        bytes.extend_from_slice(text.as_bytes());
        bytes.push(0);
        mem.write_bytes(ptr, &bytes).ok()?;
        self.next += len;
        self.entries.insert(text.to_owned(), ptr);
        Some(ptr)
    }
}
