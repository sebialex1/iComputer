//! Narrow Darwin libc++ thread ownership and synchronization ABI.
//! The process-wide pthread key, actual wait queues and thread-exit dispatch
//! are provided by the cooperative CPU scheduler, not native host threads.
use super::{stub_handler, GuestMemory, HeapState, StubOutcome, StubRegistry};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

pub(crate) const CXX_THREAD_EXIT: &str = "__wineglass_cxx_thread_struct_delete";

// libc++ __thread_struct contains one __p_ pointer. Its private implementation
// owns two vectors of at-thread-exit actions. Those action-registration imports
// are outside this module; the vectors are legitimately empty on this path.
// Reference: LLVM libcxx/src/thread.cpp, __thread_struct_imp.
const EMPTY_THREAD_STATE: [u8; 48] = [0; 48];

#[derive(Default)]
struct ThreadObjects {
    backing: BTreeMap<u64, u64>,
}

impl ThreadObjects {
    fn construct(&mut self, mem: &mut GuestMemory, heap: &mut HeapState, object: u64) -> bool {
        if object == 0 || !mem.is_mapped(object, 8) || self.backing.contains_key(&object) {
            return false;
        }
        let p = heap.alloc(EMPTY_THREAD_STATE.len() as u64);
        if p == 0 {
            return false;
        }
        if mem.write_bytes(p, &EMPTY_THREAD_STATE).is_err() || mem.write_u64(object, p).is_err() {
            heap.free(p);
            return false;
        }
        self.backing.insert(object, p);
        true
    }

    fn destruct(
        &mut self,
        mem: &mut GuestMemory,
        heap: &mut HeapState,
        object: u64,
        delete: bool,
    ) -> bool {
        if object == 0 && delete {
            return true;
        }
        if delete && heap.live.get(&object).is_none_or(|&n| n < 8) {
            return false;
        }
        let Some(&p) = self.backing.get(&object) else {
            return false;
        };
        if mem.read_u64(object).ok() != Some(p)
            || mem.read_bytes(p, EMPTY_THREAD_STATE.len()).ok().as_deref()
                != Some(EMPTY_THREAD_STATE.as_slice())
            || mem.write_u64(object, 0).is_err()
        {
            // Do not free an arbitrary guest-supplied pointer or silently drop
            // an unsupported nonempty action queue.
            return false;
        }
        self.backing.remove(&object);
        heap.free(p);
        if delete {
            heap.free(object);
        }
        true
    }
}

fn fail(what: &str, site: u64) -> StubOutcome {
    eprintln!("[libc++] {what} at {site:#x}");
    // The guest C++ exception unwinder is not implemented. Terminate rather
    // than pretending C1 succeeded or deleting an unrelated guest allocation.
    StubOutcome::Exit(134)
}

pub(super) fn install(reg: &mut StubRegistry, heap: Arc<Mutex<HeapState>>) {
    let objects = Arc::new(Mutex::new(ThreadObjects::default()));
    for name in [
        "_ZNSt3__115__thread_structC1Ev",
        "_ZNSt3__115__thread_structC2Ev",
    ] {
        let objects = objects.clone();
        let heap = heap.clone();
        reg.register(
            name,
            stub_handler(move |a, mem, _| {
                let object = a.args[0];
                if objects
                    .lock()
                    .unwrap()
                    .construct(mem, &mut heap.lock().unwrap(), object)
                {
                    StubOutcome::Return(object)
                } else {
                    fail("unable to construct thread state", a.call_site)
                }
            }),
        );
    }

    for (name, delete) in [
        ("_ZNSt3__115__thread_structD1Ev", false),
        ("_ZNSt3__115__thread_structD2Ev", false),
        (CXX_THREAD_EXIT, true),
    ] {
        let objects = objects.clone();
        let heap = heap.clone();
        reg.register(
            name,
            stub_handler(move |a, mem, _| {
                if objects.lock().unwrap().destruct(
                    mem,
                    &mut heap.lock().unwrap(),
                    a.args[0],
                    delete,
                ) {
                    // Apple arm64 D1/D2 return this. The synthetic pthread
                    // cleanup helper has a separate, ordinary void ABI.
                    StubOutcome::Return(if delete { 0 } else { a.args[0] })
                } else {
                    fail(
                        "invalid or unsupported thread state destruction",
                        a.call_site,
                    )
                }
            }),
        );
    }

    reg.register(
        "_ZNSt3__119__thread_local_dataEv",
        stub_handler(|_, _, _| StubOutcome::CxxThreadKey),
    );

    for name in [
        "_ZNSt3__15mutex4lockEv",
        "_ZNSt3__15mutex6unlockEv",
        "_ZNSt3__15mutexD1Ev",
        "_ZNSt3__118condition_variable10notify_oneEv",
        "_ZNSt3__118condition_variable10notify_allEv",
        "_ZNSt3__118condition_variable4waitERNS_11unique_lockINS_5mutexEEE",
        "_ZNSt3__118condition_variableD1Ev",
        "_ZNSt3__16thread4joinEv",
    ] {
        reg.register(name, stub_handler(|_, _, _| StubOutcome::Pthread));
    }

    reg.register(
        "_ZNSt3__16threadD1Ev",
        stub_handler(|a, mem, _| {
            // As in libc++ std::thread::~thread(), a live native handle means
            // joinable, and destruction in that state invokes terminate().
            if a.args[0] != 0 && mem.read_u64(a.args[0]).ok() == Some(0) {
                // In the Apple arm64 C++ ABI a complete destructor returns
                // this in x0, even when its implementation is a no-op.
                StubOutcome::Return(a.args[0])
            } else {
                fail(
                    "std::thread destructor on a joinable or invalid thread",
                    a.call_site,
                )
            }
        }),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stubs::{HEAP_BASE, HEAP_SIZE};

    fn setup() -> (StubRegistry, GuestMemory, Arc<Mutex<HeapState>>) {
        let heap = Arc::new(Mutex::new(HeapState::new()));
        let mut r = StubRegistry::new();
        install(&mut r, heap.clone());
        let mut m = GuestMemory::new();
        m.map_region(HEAP_BASE, HEAP_SIZE);
        (r, m, heap)
    }

    fn call(r: &mut StubRegistry, m: &mut GuestMemory, op: &str, address: u64) -> StubOutcome {
        r.dispatch(op, [address, 0, 0, 0, 0, 0, 0, 0], 0, 0, 0, m)
            .unwrap()
    }

    #[test]
    fn constructor_and_d1_own_real_distinct_backing_without_deleting_outer() {
        let (mut r, mut m, h) = setup();
        let outer = h.lock().unwrap().alloc(8);
        assert_eq!(
            call(&mut r, &mut m, "__ZNSt3__115__thread_structC1Ev", outer),
            StubOutcome::Return(outer)
        );
        let p = m.read_u64(outer).unwrap();
        assert_ne!(outer, p);
        assert_eq!(m.read_bytes(p, 48).unwrap(), [0; 48]);
        assert!(h.lock().unwrap().live.contains_key(&p));
        assert_eq!(
            call(&mut r, &mut m, "__ZNSt3__115__thread_structD1Ev", outer),
            StubOutcome::Return(outer)
        );
        assert_eq!(m.read_u64(outer).unwrap(), 0);
        let h = h.lock().unwrap();
        assert!(!h.live.contains_key(&p));
        assert!(h.live.contains_key(&outer));
    }

    #[test]
    fn tls_cleanup_deletes_both_allocations_and_rejects_mismatched_metadata() {
        let (mut r, mut m, h) = setup();
        let outer = h.lock().unwrap().alloc(8);
        assert_eq!(
            call(&mut r, &mut m, "__ZNSt3__115__thread_structC1Ev", outer),
            StubOutcome::Return(outer)
        );
        let p = m.read_u64(outer).unwrap();
        m.write_u64(outer, outer).unwrap();
        assert_eq!(
            call(&mut r, &mut m, CXX_THREAD_EXIT, outer),
            StubOutcome::Exit(134)
        );
        m.write_u64(outer, p).unwrap();
        assert_eq!(
            call(&mut r, &mut m, CXX_THREAD_EXIT, outer),
            StubOutcome::Return(0)
        );
        let h = h.lock().unwrap();
        assert!(!h.live.contains_key(&outer));
        assert!(!h.live.contains_key(&p));
    }

    #[test]
    fn guest_can_advance_through_two_moved_from_threads_using_d1_return() {
        use crate::{CpuState, Machine, ResolvedImport};

        let mut m = GuestMemory::new();
        m.map_region(0x1000, 0x1000);
        let start = 0x1000;
        let stub = 0x1800;
        let objects = 0x1100;
        let end = objects + 16;
        // Two moved-from thread objects have null handles. Like a compiled
        // Darwin container relocation, advance using x0 returned by D1.
        for (i, word) in [
            0xaa1e_03f4, // mov x20, x30
            0xaa01_03f6, // mov x22, x1
            0x9400_01fe, // loop: bl stub
            0x9100_2000, // add x0, x0, #8
            0xeb16_001f, // cmp x0, x22
            0x54ff_ffa1, // b.ne loop
            0xd65f_0280, // ret x20
        ]
        .into_iter()
        .enumerate()
        {
            m.write_u32(start + 4 * i as u64, word).unwrap();
        }
        let mut guest = Machine::new(
            CpuState::new(start, 0),
            m,
            StubRegistry::with_builtins(),
            vec![ResolvedImport {
                name: "__ZNSt3__16threadD1Ev".into(),
                library: None,
                stub_addr: stub,
                known: true,
            }],
        );
        assert_eq!(
            guest.call_guest_callback(start, &[objects, end], &[], 32),
            Ok(end as i64)
        );
    }

    #[test]
    fn libcxx_forwards_real_scheduler_operations_and_d1_requires_nonjoinable() {
        let (mut r, mut m, h) = setup();
        let outer = h.lock().unwrap().alloc(8);
        assert_eq!(
            call(&mut r, &mut m, "__ZNSt3__119__thread_local_dataEv", 0),
            StubOutcome::CxxThreadKey
        );
        assert_eq!(
            call(
                &mut r,
                &mut m,
                "__ZNSt3__118condition_variable4waitERNS_11unique_lockINS_5mutexEEE",
                outer
            ),
            StubOutcome::Pthread
        );
        assert_eq!(
            call(&mut r, &mut m, "__ZNSt3__16thread4joinEv", outer),
            StubOutcome::Pthread
        );
        m.write_u64(outer, 3).unwrap();
        assert_eq!(
            call(&mut r, &mut m, "__ZNSt3__16threadD1Ev", outer),
            StubOutcome::Exit(134)
        );
        m.write_u64(outer, 0).unwrap();
        assert_eq!(
            call(&mut r, &mut m, "__ZNSt3__16threadD1Ev", outer),
            StubOutcome::Return(outer)
        );
    }
}
