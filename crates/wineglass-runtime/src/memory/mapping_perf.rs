use super::*;
use crate::{CpuState, Machine, StubRegistry};

// The indexed region lookup must make exactly the same decisions as the
// original closed-end containment test, even with overlapping mappings.
#[test]
fn region_queries_match_original_containment_under_overlaps_and_remaps() {
    let mut m = GuestMemory::new();
    let ranges: [(u64, u64); 9] = [
        (0x2200, 0x10),
        (0x2000, 0x300),
        (0x2010, 0x30),
        (0x2020, 0x40),
        (0x2300, 0x40),
        (0x2330, 0x20),
        (0x3000, 0x10),
        (u64::MAX - 0x40, 0x80),
        (0x4000, 0),
    ];
    let mut expected = Vec::new();
    let points = [
        0,
        0x1fff,
        0x2000,
        0x200f,
        0x22ff,
        0x2300,
        0x232f,
        0x2330,
        0x234f,
        0x2350,
        0x3000,
        0x4000,
        u64::MAX - 65,
        u64::MAX - 64,
        u64::MAX - 1,
        u64::MAX,
    ];
    for (start, size) in ranges {
        m.map_region(start, size);
        if size != 0 {
            expected.push((start, start.saturating_add(size)));
        }
        for start in points.into_iter().chain(0x1ff0..0x2360) {
            for len in [0, 1, 2, 4, 8, 16, 32, 64, 128, 256, 512, u64::MAX] {
                let old = start
                    .checked_add(len)
                    .is_some_and(|end| expected.iter().any(|&(lo, hi)| lo <= start && end <= hi));
                assert_eq!(m.is_mapped(start, len), old, "addr={start:#x} len={len:#x}");
            }
        }
    }

    let buf = m.allocate_scratch(4096).unwrap();
    let neighbor = m.allocate_scratch(4096).unwrap();
    assert_eq!(neighbor, buf + PAGE_SIZE);
    assert!(m.is_mapped(buf + PAGE_SIZE - 1, 1));
    assert!(
        !m.is_mapped(buf + PAGE_SIZE - 1, 2),
        "adjacent regions cannot be merged"
    );
    // A real later mapping can span the released scratch independently.
    m.map_region(buf + PAGE_SIZE - 0x30, PAGE_SIZE + 0x30);
    assert!(m.is_mapped(buf + PAGE_SIZE - 1, 2));
    m.release_scratch(buf);
    assert!(!m.is_mapped(buf, 1));
    assert!(m.is_mapped(buf + PAGE_SIZE - 1, 2));
    m.release_scratch(neighbor);
    assert!(
        m.is_mapped(neighbor, 1),
        "ordinary covering mapping survives"
    );
}

#[test]
#[ignore = "isolated interpreter throughput benchmark; run explicitly"]
fn mapped_memory_microbenchmark() {
    use std::{hint::black_box, time::Instant};

    const CODE: u64 = 0x1_0000_0000;
    const HEAP: u64 = 0x3000_0000;
    const STACK: u64 = 0x7fe0_0000;
    const CONST_DATA: u64 = CODE + 0x10000;
    let words = [
        0x2d40_0400, // LDP S0,S1,[X0]
        0x2d41_0c02, // LDP S2,S3,[X0,#8]
        0xbd40_0024, // LDR S4,[X1]
        0x1e21_0804, // FMUL S4,S0,S1
        0x1e21_4085, // FNEG S5,S4
        0x1f01_1404, // FMADD S4,S0,S1,S5
        0x2d00_1444, // STP S4,S5,[X2]
        0xbd00_0442, // STR S2,[X2,#4]
        0xbd40_0866, // LDR S6,[X3,#8]
        0xbd00_0c46, // STR S6,[X2,#12]
        0xf100_0484, // SUBS X4,X4,#1
        0x54ff_fea1, // B.NE to first LDP
        0xd65f_03c0, // RET
    ];
    let mut memory = GuestMemory::new();
    // Loader-sized categories plus a modest set of live worker/framework
    // scratch mappings. Scratch regions lie below stack/segments as in runtime.
    for (start, size) in [
        (0x7f00_0000, 0x3000),
        (STACK, 0x1ff000),
        (0x7fff_f000, 0x1000),
        (HEAP, 0x1000_0000),
        (CODE, 0xc000),
        (CONST_DATA, 0x3000),
        (CODE + 0x15000, 0x4000),
        (CODE + 0x1a000, 0x1000),
    ] {
        memory.map_region(start, size);
    }
    for i in 0..12 {
        memory
            .allocate_scratch(if i < 6 { 0x80000 } else { 0x1000 })
            .unwrap();
    }
    for (i, &word) in words.iter().enumerate() {
        memory.write_u32(CODE + 4 * i as u64, word).unwrap();
    }
    for ptr in [HEAP + 0xfffc, HEAP + 0x8000, STACK + 0x5000, CONST_DATA] {
        for (i, n) in [2.0f32, 3.0, 4.0, 5.0].into_iter().enumerate() {
            memory.write_u32(ptr + i as u64 * 4, n.to_bits()).unwrap();
        }
    }
    let mut m = Machine::new(
        CpuState::new(CODE, STACK + 0x100000),
        memory,
        StubRegistry::new(),
        vec![],
    );
    const REPETITIONS: u64 = 160_000;
    const STEPS: u64 = REPETITIONS * 12 + 1;
    let setups = [
        (
            "heap_only",
            [HEAP + 0x8000, HEAP + 0x8000, HEAP + 0xa018, HEAP + 0x8000],
        ),
        (
            "stack_heap",
            [
                HEAP + 0x8000,
                STACK + 0x5000,
                STACK + 0x4000,
                STACK + 0x5000,
            ],
        ),
        (
            "mixed",
            [HEAP + 0xfffc, STACK + 0x5000, STACK + 0x4000, CONST_DATA],
        ),
    ];
    let mut results = [Vec::new(), Vec::new(), Vec::new()];
    for warm in 0..=7 {
        for i in 0..setups.len() {
            let slot = (warm + i) % setups.len();
            let (_, [a, b, d, c]) = setups[slot];
            let steps_before = m.steps;
            let start = Instant::now();
            let value =
                m.call_guest_callback(CODE, &[a, b, d, c, black_box(REPETITIONS)], &[], STEPS + 1);
            let elapsed = start.elapsed();
            assert_eq!(value, Ok(a as i64));
            assert_eq!(m.steps - steps_before, STEPS);
            assert_eq!(m.memory.read_u32(d).unwrap(), 0.0f32.to_bits());
            assert_eq!(m.memory.read_u32(d + 4).unwrap(), 4.0f32.to_bits());
            assert_eq!(m.memory.read_u32(d + 12).unwrap(), 4.0f32.to_bits());
            if warm > 0 {
                results[slot].push(elapsed.as_secs_f64() * 1.0e9 / STEPS as f64);
            }
        }
    }
    for (slot, (name, _)) in setups.iter().enumerate() {
        let v = &mut results[slot];
        let raw = v.clone();
        v.sort_by(f64::total_cmp);
        println!(
            "mapped_memory_microbenchmark kind={name} steps={STEPS} median_ns={:.3} raw={raw:?}",
            v[v.len() / 2]
        );
    }
}
