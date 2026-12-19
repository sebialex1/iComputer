//! The ordinary libc++ nothrow allocation overloads use the shared guest heap.

use crate::stubs::{stub_handler, HeapState, StubOutcome, StubRegistry};
use std::sync::{Arc, Mutex};

pub(super) fn install(reg: &mut StubRegistry, heap: &Arc<Mutex<HeapState>>) {
    // The exported empty std::nothrow_t is a data tag, not a function. Its
    // contents are unused; bind addressable zero-initialized guest storage.
    reg.data_words.insert("_ZSt7nothrow".into(), 0);

    for name in ["_ZnwmRKSt9nothrow_t", "_ZnamRKSt9nothrow_t"] {
        let heap = Arc::clone(heap);
        reg.register(
            name,
            stub_handler(move |args, _, _| {
                // x1 is a reference to the unused tag. Unlike throwing new,
                // bounded guest allocation failure is returned as nullptr.
                StubOutcome::Return(heap.lock().unwrap().alloc(args.args[0]))
            }),
        );
    }

    for name in ["_ZdlPvRKSt9nothrow_t", "_ZdaPvRKSt9nothrow_t"] {
        let heap = Arc::clone(heap);
        reg.register(
            name,
            stub_handler(move |args, _, _| {
                if args.args[0] != 0 {
                    heap.lock().unwrap().free(args.args[0]);
                }
                StubOutcome::Return(0)
            }),
        );
    }
}

#[cfg(test)]
mod tests {
    use crate::stubs::{GuestMemory, StubOutcome, StubRegistry, HEAP_BASE, HEAP_SIZE};

    const NOTHROW_NEW: &str = "__ZnwmRKSt9nothrow_t";
    const NOTHROW_NEW_ARRAY: &str = "__ZnamRKSt9nothrow_t";
    const NOTHROW_DELETE: &str = "__ZdlPvRKSt9nothrow_t";
    const NOTHROW_DELETE_ARRAY: &str = "__ZdaPvRKSt9nothrow_t";

    fn invoke(reg: &mut StubRegistry, mem: &mut GuestMemory, sym: &str, a: u64) -> u64 {
        match reg.dispatch(sym, [a, 0x1000, 0, 0, 0, 0, 0, 0], 0, 0, 0, mem) {
            Some(StubOutcome::Return(value)) => value,
            result => panic!("{sym} did not return normally: {result:?}"),
        }
    }

    fn allocation_fixture() -> (StubRegistry, GuestMemory) {
        let reg = StubRegistry::with_builtins();
        let mut mem = GuestMemory::new();
        mem.map_region(0x1000, 1);
        mem.map_region(HEAP_BASE, HEAP_SIZE);
        (reg, mem)
    }

    #[test]
    fn nothrow_scalar_new_returns_aligned_writeable_storage_for_the_editor_object() {
        let (mut reg, mut mem) = allocation_fixture();
        let p = invoke(&mut reg, &mut mem, NOTHROW_NEW, 0x298);
        assert!(p >= HEAP_BASE && p % 16 == 0);
        mem.write_bytes(p, &[0x5a; 0x298]).unwrap();
        assert_eq!(mem.read_bytes(p + 0x297, 1).unwrap(), [0x5a]);
        assert_eq!(invoke(&mut reg, &mut mem, "__ZdlPv", p), 0);
        assert_eq!(invoke(&mut reg, &mut mem, "__Znwm", 0x298), p);
    }

    #[test]
    fn nothrow_array_and_scalar_cleanup_reclaim_the_same_guest_heap() {
        let (mut reg, mut mem) = allocation_fixture();
        let scalar = invoke(&mut reg, &mut mem, NOTHROW_NEW, 0);
        let array = invoke(&mut reg, &mut mem, NOTHROW_NEW_ARRAY, 0);
        assert!(scalar >= HEAP_BASE && array >= HEAP_BASE && scalar != array);
        assert_eq!(invoke(&mut reg, &mut mem, NOTHROW_DELETE, scalar), 0);
        assert_eq!(invoke(&mut reg, &mut mem, NOTHROW_DELETE_ARRAY, array), 0);
        assert_eq!(invoke(&mut reg, &mut mem, NOTHROW_DELETE_ARRAY, 0), 0);
        assert_eq!(invoke(&mut reg, &mut mem, "malloc", 1), scalar);
        assert_eq!(invoke(&mut reg, &mut mem, "malloc", 1), array);
    }

    #[test]
    fn nothrow_new_returns_null_on_exhausted_or_overflowing_sizes() {
        let (mut reg, mut mem) = allocation_fixture();
        assert_eq!(invoke(&mut reg, &mut mem, NOTHROW_NEW, HEAP_SIZE), 0);
        assert_eq!(invoke(&mut reg, &mut mem, NOTHROW_NEW_ARRAY, u64::MAX), 0);
        assert_ne!(invoke(&mut reg, &mut mem, NOTHROW_NEW, 1), 0);
    }

    #[test]
    fn nothrow_tag_is_imported_data_and_not_a_callable_stub() {
        let (reg, _) = allocation_fixture();
        assert_eq!(reg.data_word_u32("__ZSt7nothrow"), Some(0));
        assert!(!reg.has_handler("__ZSt7nothrow"));
    }
}
