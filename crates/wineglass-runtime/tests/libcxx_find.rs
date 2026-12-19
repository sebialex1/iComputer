use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
    hint::black_box,
    time::Instant,
};
use wineglass_runtime::{stubs::StubOutcome, GuestMemory, StubRegistry, HEAP_SIZE};

const FIND: &str = "__ZNKSt3__112basic_stringIcNS_11char_traitsIcEENS_9allocatorIcEEE4findEcm";
const OBJECT: u64 = 0x1000;
const LONG: u64 = 1 << 63;
const DATA: u64 = 0x20_0803;

thread_local! {
    static ALLOCATED: Cell<Option<usize>> = const { Cell::new(None) };
}

// Count only allocations in the tracked call and this integration-test binary.
struct CountingAllocator;
#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _ = ALLOCATED.try_with(|count| {
            if let Some(n) = count.get() {
                count.set(Some(n.saturating_add(layout.size())));
            }
        });
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

fn fixture() -> (StubRegistry, GuestMemory) {
    let reg = StubRegistry::with_builtins();
    let mut mem = GuestMemory::new();
    mem.map_region(OBJECT, 24);
    (reg, mem)
}

fn long(mem: &mut GuestMemory, object: u64, base: u64, len: u64) {
    mem.write_u64(object, base).unwrap();
    mem.write_u64(object + 8, len).unwrap();
    mem.write_u64(object + 16, LONG | (len + 1)).unwrap();
}

fn find(reg: &mut StubRegistry, mem: &mut GuestMemory, c: u64, pos: u64) -> u64 {
    match reg.dispatch(FIND, [OBJECT, c, pos, 0, 0, 0, 0, 0], 0, 0, 0, mem) {
        Some(StubOutcome::Return(offset)) => offset,
        other => panic!("unexpected find outcome: {other:?}"),
    }
}

#[test]
fn short_find_matches_binary_bytes_and_respects_inclusive_position() {
    let (mut reg, mut mem) = fixture();
    mem.write_bytes(OBJECT, &[b'a', 0, 0xff, 0, b'a', 0])
        .unwrap();
    mem.write_bytes(OBJECT + 23, &[5]).unwrap();
    for (needle, pos, expected) in [
        (u64::from(b'a'), 0, 0),
        (u64::from(b'a'), 1, 4),
        (0, 1, 1),
        (0, 2, 3),
        (0x1ff, 2, 2),
        (0, 4, u64::MAX),
        (0, 5, u64::MAX),
        (0, u64::MAX, u64::MAX),
    ] {
        assert_eq!(find(&mut reg, &mut mem, needle, pos), expected);
    }
}

#[test]
fn long_find_crosses_pages_and_observes_sparse_zeroes() {
    let (mut reg, mut mem) = fixture();
    let base = 0x7ffc;
    mem.map_region(base, 0x1008);
    long(&mut mem, OBJECT, base, 0x1008);
    mem.write_bytes(base, b"|aBC").unwrap();
    mem.write_bytes(0x9000, b"Q|9!").unwrap();
    assert_eq!(find(&mut reg, &mut mem, u64::from(b'|'), 1), 0x1005);
    assert_eq!(find(&mut reg, &mut mem, 0, 1), 4);
    assert_eq!(find(&mut reg, &mut mem, 0, 123), 123);
    assert_eq!(find(&mut reg, &mut mem, 0, 0x1004), u64::MAX);
}

#[test]
fn unreadable_or_invalid_string_is_npos_even_if_one_part_contains_a_match() {
    let (mut reg, mut mem) = fixture();
    mem.map_region(DATA, 4);
    mem.map_region(DATA + 4, 4);
    mem.write_bytes(DATA, b"hit!").unwrap();
    mem.write_bytes(DATA + 4, b"hit!").unwrap();
    long(&mut mem, OBJECT, DATA, 8);
    assert_eq!(find(&mut reg, &mut mem, u64::from(b'h'), 0), u64::MAX);
    assert_eq!(find(&mut reg, &mut mem, u64::from(b'h'), 4), u64::MAX);
    long(&mut mem, OBJECT, DATA, HEAP_SIZE + 1);
    assert_eq!(find(&mut reg, &mut mem, u64::from(b'h'), 0), u64::MAX);
    long(&mut mem, OBJECT, u64::MAX - 2, 8);
    assert_eq!(find(&mut reg, &mut mem, 0, 0), u64::MAX);
    mem.write_bytes(OBJECT + 23, &[23]).unwrap();
    assert_eq!(find(&mut reg, &mut mem, 0, 0), u64::MAX);

    let mut unmapped_header = GuestMemory::new();
    assert_eq!(find(&mut reg, &mut unmapped_header, 0, 0), u64::MAX);
}

#[test]
fn find_does_not_materialize_a_large_guest_string() {
    const LENGTH: u64 = 1024 * 1024;
    let (mut reg, mut mem) = fixture();
    mem.map_region(DATA, LENGTH);
    long(&mut mem, OBJECT, DATA, LENGTH);
    mem.write_bytes(DATA, b"first;second").unwrap();
    ALLOCATED.set(Some(0));
    let offset = find(&mut reg, &mut mem, u64::from(b';'), 1);
    let bytes = ALLOCATED.replace(None).unwrap();
    assert_eq!(offset, 5);
    assert!(
        bytes < 4096,
        "find allocated {bytes} bytes for a {LENGTH}-byte string"
    );
}

#[test]
#[ignore = "manual timing, compare the same command before and after the change"]
fn benchmark_repeated_delimiter_find() {
    const RECORD: usize = 257;
    const RECORDS: usize = 2048;
    let (mut reg, mut mem) = fixture();
    let mut content = vec![b'x'; RECORD * RECORDS];
    for record in content.chunks_exact_mut(RECORD) {
        record[RECORD - 1] = b';';
    }
    mem.map_region(DATA, content.len() as u64);
    long(&mut mem, OBJECT, DATA, content.len() as u64);
    mem.write_bytes(DATA, &content).unwrap();
    let mut samples = [0.0; 7];
    for sample in &mut samples {
        let started = Instant::now();
        let mut next = 0;
        let mut sum = 0;
        for _ in 0..RECORDS {
            let offset = find(&mut reg, &mut mem, u64::from(b';'), black_box(next));
            assert_ne!(offset, u64::MAX);
            next = offset + 1;
            sum += offset;
        }
        *sample = started.elapsed().as_secs_f64() * 1_000.0;
        assert_eq!(next, (RECORD * RECORDS) as u64);
        assert_eq!(sum, 539_229_184);
    }
    samples.sort_by(f64::total_cmp);
    eprintln!(
        "median {:.3}ms for {RECORDS} finds on {} bytes; range {:.3}–{:.3}ms",
        samples[3],
        content.len(),
        samples[0],
        samples[6]
    );
}
