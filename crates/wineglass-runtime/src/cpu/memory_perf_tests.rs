//! Fixed synthetic ARM64 instruction mixes used to measure/check CPU memory paths.

use super::{CpuState, ExecError, Machine};
use crate::{GuestMemory, StubRegistry};

const CODE: u64 = 0x1000;

fn make_machine(words: &[u32], ranges: &[(u64, u64)]) -> Machine {
    let mut memory = GuestMemory::new();
    memory.map_region(CODE, 0x1000);
    for &(base, len) in ranges {
        memory.map_region(base, len);
    }
    for (i, &word) in words.iter().enumerate() {
        memory.write_u32(CODE + i as u64 * 4, word).unwrap();
    }
    Machine::new(CpuState::new(CODE, 0), memory, StubRegistry::new(), vec![])
}

#[test]
fn scalar_and_vector_load_store_preserve_unaligned_guest_bytes_and_signs() {
    let mut m = make_machine(
        &[
            0x3980_0002, // LDRSB X2,[X0]
            0x39c0_0403, // LDRSB W3,[X0,#1]
            0x7980_0004, // LDRSH X4,[X0]
            0xb980_0005, // LDRSW X5,[X0]
            0xf940_0006, // LDR X6,[X0]
            0xf900_0026, // STR X6,[X1]
            0x3cc1_0400, // LDR Q0,[X0],#16
            0x3c81_0420, // STR Q0,[X1],#16
        ],
        &[(0x2000, 0x2000), (0x4000, 0x2000)],
    );
    let src = 0x2ffc;
    let dst = 0x4ffc;
    let bytes = [
        0x80, 0x81, 0x7f, 0x83, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15,
    ];
    m.memory.write_bytes(src, &bytes).unwrap();
    m.cpu.x[0] = src;
    m.cpu.x[1] = dst;
    for _ in 0..8 {
        m.step().unwrap();
    }
    assert_eq!(m.cpu.x[2], 0xffff_ffff_ffff_ff80);
    assert_eq!(m.cpu.x[3], 0x0000_0000_ffff_ff81);
    assert_eq!(m.cpu.x[4], 0xffff_ffff_ffff_8180);
    assert_eq!(m.cpu.x[5], 0xffff_ffff_837f_8180);
    assert_eq!(m.cpu.x[6], 0x0706_0504_837f_8180);
    assert_eq!(m.cpu.get_q(0), u128::from_le_bytes(bytes));
    assert_eq!(m.memory.read_bytes(dst, 16).unwrap(), bytes);
    assert_eq!((m.cpu.x[0], m.cpu.x[1]), (src + 16, dst + 16));
}

#[test]
fn cross_mapping_simd_access_faults_before_changing_bytes_or_index() {
    use crate::memory::MemoryError;
    let mut m = make_machine(
        &[0x3cc1_0400, 0x3c81_0420], // LDR Q0,[X0],#16; STR Q0,[X1],#16
        &[(0x2000, 0x1000), (0x3000, 0x1000)],
    );
    let address = 0x2ff8;
    m.cpu.x[0] = address;
    m.cpu.x[1] = address;
    m.cpu.set_q(0, u128::MAX);
    m.memory.write_u64(address, 0x1122_3344_5566_7788).unwrap();
    let fault = Err(ExecError::Memory(MemoryError::Unmapped {
        addr: address,
        len: 16,
    }));
    assert_eq!(m.step(), fault);
    assert_eq!(m.cpu.get_q(0), u128::MAX);
    assert_eq!(m.cpu.x[0], address);
    assert_eq!(m.step(), fault);
    assert_eq!(m.cpu.x[1], address);
    assert_eq!(m.memory.read_u64(address).unwrap(), 0x1122_3344_5566_7788);
}

#[test]
fn scalar_fp_ldp_keeps_ordered_faults_and_index_writeback() {
    // LDP S0,S1,[X0],#8 (plus equivalent pre-index for successful transfer).
    let words = [0x2cc1_0400, 0x2dc1_0400];
    let mut m = make_machine(
        &words,
        &[
            (0x2000, 0x1000),
            (0x3000, 0x1000),
            (0x5000, 0x1000),
            (0x6000, 0x2000),
        ],
    );
    let reset = |m: &mut Machine, pc: u64, base: u64| {
        m.cpu.pc = pc;
        m.cpu.x[0] = base;
        m.cpu.fp[0..2].copy_from_slice(&[0xfeed, 0xf00d]);
        m.cpu.fp_hi[0..2].copy_from_slice(&[0x1111, 0x2222]);
    };
    let fault = |addr| {
        Err(ExecError::Memory(crate::memory::MemoryError::Unmapped {
            addr,
            len: 4,
        }))
    };

    // Crossing neighboring *distinct* maps is supported by individual reads.
    m.memory.write_u32(0x2ffc, 0x1122_3344).unwrap();
    m.memory.write_u32(0x3000, 0x8000_0000).unwrap();
    reset(&mut m, CODE, 0x2ffc);
    assert_eq!(m.step(), Ok(None));
    assert_eq!(&m.cpu.fp[0..2], &[0x1122_3344, 0x8000_0000]);
    assert_eq!(&m.cpu.fp_hi[0..2], &[0x1111, 0x2222]);
    assert_eq!(m.cpu.x[0], 0x3004);

    // Only the second load faults. The first register retires but the base
    // writeback has not happened. The original exact length/address survive.
    m.memory.write_u32(0x3ffc, 0xcafe_f00d).unwrap();
    reset(&mut m, CODE, 0x3ffc);
    assert_eq!(m.step(), fault(0x4000));
    assert_eq!(&m.cpu.fp[0..2], &[0xcafe_f00d, 0xf00d]);
    assert_eq!(m.cpu.x[0], 0x3ffc);

    // No effects for the first load's fault, even when the second maps.
    reset(&mut m, CODE, 0x4ffc);
    assert_eq!(m.step(), fault(0x4ffc));
    assert_eq!(&m.cpu.fp[0..2], &[0xfeed, 0xf00d]);
    assert_eq!(m.cpu.x[0], 0x4ffc);

    // Complete pre-index transfer across a page boundary inside one mapping
    // with an unallocated (zero-filled) second page.
    m.memory.write_u32(0x6ffc, 0x1af0_0001).unwrap();
    reset(&mut m, CODE + 4, 0x6ff4);
    assert_eq!(m.step(), Ok(None));
    assert_eq!(&m.cpu.fp[0..2], &[0x1af0_0001, 0]);
    assert_eq!(&m.cpu.fp_hi[0..2], &[0x1111, 0x2222]);
    assert_eq!(m.cpu.x[0], 0x6ffc);

    // Successful single-page unaligned pair interprets both little-endian lanes.
    m.memory.write_u64(0x5001, 0x4444_3322_ffff_0123).unwrap();
    reset(&mut m, CODE, 0x5001);
    assert_eq!(m.step(), Ok(None));
    assert_eq!(&m.cpu.fp[0..2], &[0xffff_0123, 0x4444_3322]);
    assert_eq!(&m.cpu.fp_hi[0..2], &[0x1111, 0x2222]);
    assert_eq!(m.cpu.x[0], 0x5009);
}

#[test]
#[ignore = "isolated interpreter throughput benchmark; run explicitly"]
fn scalar_memory_microbenchmark() {
    let words = [
        0xf940_0408, // LDR X8,[X0,#8]
        0x9100_0508, // ADD X8,X8,#1
        0xf900_0428, // STR X8,[X1,#8]
        0xb940_1009, // LDR W9,[X0,#16]
        0x1100_0529, // ADD W9,W9,#1
        0xb900_1029, // STR W9,[X1,#16]
        0x3940_500a, // LDRB W10,[X0,#20]
        0x3900_502a, // STRB W10,[X1,#20]
        0x7940_2c0b, // LDRH W11,[X0,#22]
        0x7900_2c2b, // STRH W11,[X1,#22]
        0xbd40_1800, // LDR S0,[X0,#24]
        0x1e20_2800, // FADD S0,S0,S0
        0xbd00_1820, // STR S0,[X1,#24]
        0xfd40_1001, // LDR D1,[X0,#32]
        0xfd00_1021, // STR D1,[X1,#32]
        0x3dc0_0c02, // LDR Q2,[X0,#48]
        0x3d80_0c22, // STR Q2,[X1,#48]
        0xca08_016b, // EOR X11,X11,X8
        0xf100_0442, // SUBS X2,X2,#1
        0x54ff_fda1, // B.NE to first LDR
        0xd65f_03c0, // RET
    ];
    let mut m = make_machine(&words, &[(0x2000, 0x3000)]);
    let source = 0x2000;
    let destination = 0x3000;
    m.memory.write_u64(source + 8, 41).unwrap();
    m.memory.write_u32(source + 24, 1.25f32.to_bits()).unwrap();
    m.memory.write_bytes(source + 48, &[0x5a; 16]).unwrap();

    let mut samples = Vec::new();
    const ITERATIONS: u64 = 150_000;
    const GUEST_STEPS: u64 = 20 * ITERATIONS + 1;
    for sample in 0..8 {
        let start_steps = m.steps;
        let t = std::time::Instant::now();
        let value = m.call_guest_callback(
            CODE,
            &[source, destination, std::hint::black_box(ITERATIONS)],
            &[],
            GUEST_STEPS + 1,
        );
        let duration = t.elapsed();
        assert_eq!(value, Ok(source as i64));
        assert_eq!(m.steps - start_steps, GUEST_STEPS);
        assert_eq!(m.memory.read_u64(destination + 8).unwrap(), 42);
        assert_eq!(
            m.memory.read_u32(destination + 24).unwrap(),
            2.5f32.to_bits()
        );
        assert_eq!(
            m.memory.read_bytes(destination + 48, 16).unwrap(),
            [0x5a; 16]
        );
        if sample != 0 {
            samples.push(duration.as_secs_f64() * 1.0e9 / GUEST_STEPS as f64);
        }
    }
    let raw = samples.clone();
    samples.sort_by(f64::total_cmp);
    println!("scalar_memory_microbenchmark: steps_per_sample={GUEST_STEPS} ns/step_median={:.2} raw={raw:?}", samples[samples.len()/2]);
}

fn branch_fixture(callee: u64) -> Machine {
    let data = 0x4000;
    let delta = callee.wrapping_sub(CODE + 4);
    let words = [
        0xaa1e_03f3,                                       // MOV X19,X30
        0x9400_0000 | ((delta >> 2) as u32 & 0x03ff_ffff), // BL callee
        0xf940_0048,                                       // LDR X8,[X2]
        0x9100_0508,                                       // ADD X8,X8,#1
        0xf900_0048,                                       // STR X8,[X2]
        0xf100_0421,                                       // SUBS X1,X1,#1
        0x54ff_ff61,                                       // B.NE to BL
        0xaa13_03fe,                                       // MOV X30,X19
        0xd65f_03c0,                                       // RET
    ];
    let mut m = make_machine(&words, &[(callee, 0x1000), (data, 0x1000)]);
    for (i, word) in [
        0x9100_0400, // ADD X0,X0,#1
        0xfd40_0440, // LDR D0,[X2,#8]
        0x1e60_2800, // FADD D0,D0,D0
        0xfd00_0840, // STR D0,[X2,#16]
        0xd65f_03c0, // RET
    ]
    .into_iter()
    .enumerate()
    {
        m.memory.write_u32(callee + (i * 4) as u64, word).unwrap();
    }
    m.memory.write_u64(data + 8, 1.25f64.to_bits()).unwrap();
    m
}

#[test]
fn same_set_guest_branch_return_observes_rewritten_callee() {
    let callee = CODE + 32 * 0x1000;
    let mut m = branch_fixture(callee);
    let run = |m: &mut Machine| m.call_guest_callback(CODE, &[0, 3, 0x4000], &[], 40);
    assert_eq!(run(&mut m), Ok(3));
    m.memory.write_u32(callee, 0x9100_0800).unwrap(); // ADD X0,X0,#2
    assert_eq!(run(&mut m), Ok(6));
}

#[test]
#[ignore = "isolated interpreter throughput benchmark; run explicitly"]
fn code_cache_branch_microbenchmark() {
    use std::{hint::black_box, time::Instant};

    const REPETITIONS: u64 = 120_000;
    const GUEST_STEPS: u64 = 11 * REPETITIONS + 3;
    for (kind, callee) in [
        ("same_set", CODE + 32 * 0x1000),
        ("different_set", CODE + 33 * 0x1000),
    ] {
        let mut m = branch_fixture(callee);
        let mut samples = Vec::new();
        let mut fills = Vec::new();
        for warm in 0..6 {
            let start_steps = m.steps;
            let start_fills = m.memory.code_cache_fill_count();
            let start = Instant::now();
            let result = m.call_guest_callback(
                CODE,
                &[0, black_box(REPETITIONS), 0x4000],
                &[],
                GUEST_STEPS + 1,
            );
            let elapsed = start.elapsed();
            assert_eq!(result, Ok(REPETITIONS as i64));
            assert_eq!(m.steps - start_steps, GUEST_STEPS);
            assert_eq!(m.memory.read_u64(0x4000).unwrap(), (warm + 1) * REPETITIONS);
            assert_eq!(m.memory.read_u64(0x4010).unwrap(), 2.5f64.to_bits());
            if warm != 0 {
                samples.push(elapsed.as_secs_f64() * 1.0e9 / GUEST_STEPS as f64);
                fills.push(m.memory.code_cache_fill_count() - start_fills);
            }
        }
        let raw = samples.clone();
        samples.sort_by(f64::total_cmp);
        let median = samples[samples.len() / 2];
        println!("code_cache_branch_microbenchmark kind={kind} steps={GUEST_STEPS} ns/step_median={median:.2} cache_fills={fills:?} raw={raw:?}");
    }
}

#[test]
#[ignore = "isolated interpreter throughput benchmark; run explicitly"]
fn scalar_fp_dispatch_microbenchmark() {
    use std::{hint::black_box, time::Instant};

    let words = [
        0x2d40_0400, // LDP S0,S1,[X0]
        0x6d41_0c02, // LDP D2,D3,[X0,#16]
        0x1e21_0804, // FMUL S4,S0,S1
        0x1e21_4085, // FNEG S5,S4
        0x1f01_1404, // FMADD S4,S0,S1,S5
        0x2d00_1424, // STP S4,S5,[X1]
        0x1e63_0844, // FMUL D4,D2,D3
        0x1e61_4085, // FNEG D5,D4
        0x1f63_1444, // FNMADD D4,D2,D3,D5
        0x6d01_1424, // STP D4,D5,[X1,#16]
        0xf100_0442, // SUBS X2,X2,#1
        0x54ff_fea1, // B.NE to first LDP
        0xd65f_03c0, // RET
    ];
    let integer = [
        0x9100_0400, // ADD X0,X0,#1
        0xaa00_03e3, // MOV X3,X0
        0xca01_0063, // EOR X3,X3,X1
        0xf100_0421, // SUBS X1,X1,#1
        0x54ff_ff81, // B.NE to first ADD
        0xd65f_03c0, // RET
    ];
    const REPETITIONS: u64 = 150_000;
    for (kind, words, guest_steps) in [
        ("scalar_dsp", words.as_slice(), 12 * REPETITIONS + 1),
        ("integer_control", integer.as_slice(), 5 * REPETITIONS + 1),
    ] {
        let mut m = make_machine(words, &[(0x2000, 0x2000)]);
        let src = 0x2000;
        let dst = 0x3000;
        m.memory.write_u32(src, 2.0f32.to_bits()).unwrap();
        m.memory.write_u32(src + 4, 3.0f32.to_bits()).unwrap();
        m.memory.write_u64(src + 16, 4.0f64.to_bits()).unwrap();
        m.memory.write_u64(src + 24, 5.0f64.to_bits()).unwrap();
        let mut samples = Vec::new();
        for warm in 0..7 {
            let args = if kind == "scalar_dsp" {
                [src, dst, black_box(REPETITIONS)]
            } else {
                [0, black_box(REPETITIONS), 0]
            };
            let start_steps = m.steps;
            let start = Instant::now();
            let value = m.call_guest_callback(CODE, &args, &[], guest_steps + 1);
            let elapsed = start.elapsed();
            assert_eq!(m.steps - start_steps, guest_steps);
            if kind == "scalar_dsp" {
                assert_eq!(value, Ok(src as i64));
                assert_eq!(m.memory.read_u32(dst).unwrap(), 0.0f32.to_bits());
                assert_eq!(m.memory.read_u32(dst + 4).unwrap(), (-6.0f32).to_bits());
                assert_eq!(m.memory.read_u64(dst + 16).unwrap(), 0.0f64.to_bits());
                assert_eq!(m.memory.read_u64(dst + 24).unwrap(), (-20.0f64).to_bits());
            } else {
                assert_eq!(value, Ok(REPETITIONS as i64));
            }
            if warm > 0 {
                samples.push(elapsed.as_secs_f64() * 1.0e9 / guest_steps as f64);
            }
        }
        let raw = samples.clone();
        samples.sort_by(f64::total_cmp);
        let median = (samples[2] + samples[3]) / 2.0;
        println!("scalar_fp_dispatch_microbenchmark kind={kind} steps={guest_steps} ns/step_median={median:.2} raw={raw:?}");
    }
}
