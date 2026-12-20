//! Synthetic ARM64 hot-loop benchmark and equivalence check (desktop only).
//! Run: cargo test -p wineglass-runtime --offline --locked hotloop -- --ignored --nocapture

use super::{CpuState, Machine, EXIT_SENTINEL};
use crate::{GuestMemory, StubRegistry};

const CODE: u64 = 0x10000;

fn program() -> Vec<u32> {
    let mut p = vec![
        0x9100_0421, // ADD X1,X1,#1
        0xca01_0042, // EOR X2,X2,X1
        0x8b02_0063, // ADD X3,X3,X2
        0x9240_1c64, // AND X4,X3,#0xff
        0xd37d_f085, // LSL X5,X4,#3
        0x9b01_7ca6, // MUL X6,X5,X1
        0xf900_07e6, // STR X6,[SP,#8]
        0xf940_07e7, // LDR X7,[SP,#8]
        0xeb09_003f, // CMP X1,X9
        0x9a82_3028, // CSEL X8,X1,X2,LO
        0xf100_0529, // SUBS X9? placeholder replaced below
    ];
    if std::env::var_os("HOTLOOP_NOMEM").is_some() {
        p[6] = 0x8b06_00e7; // ADD X7,X7,X6 (replaces STR)
        p[7] = 0x8b05_00e7; // ADD X7,X7,X5 (replaces LDR)
    }
    p[10] = 0xf100_054a; // SUBS X10,X10,#1
    let back = -(p.len() as i32); // branch from index 11 to index 0
    p.push(0x5400_0001 | (((back & 0x7_ffff) as u32) << 5)); // B.NE loop
    p.push(0xd65f_03c0); // RET
    p
}

fn machine(iters: u64) -> Machine {
    let mut mem = GuestMemory::new();
    mem.map_region(CODE, 0x1000);
    mem.map_region(0x7FFF_0000, 0x1_0000);
    for (i, w) in program().iter().enumerate() {
        mem.write_u32(CODE + 4 * i as u64, *w).unwrap();
    }
    let mut cpu = CpuState::new(CODE, 0x7FFF_8000);
    cpu.x[30] = EXIT_SENTINEL;
    cpu.x[9] = 1000;
    cpu.x[10] = iters;
    Machine::new(cpu, mem, StubRegistry::new(), vec![])
}

#[test]
fn hotloop_result_is_stable() {
    let mut m = machine(100_000);
    m.run(u64::MAX / 2).unwrap();
    assert_eq!(m.steps, 100_000 * 12 + 1);
    assert_eq!(m.cpu.x[10], 0);
    assert_eq!(m.cpu.x[1], 100_000);
    let r = (
        m.cpu.x[1], m.cpu.x[2], m.cpu.x[3], m.cpu.x[6], m.cpu.x[7], m.cpu.x[8],
    );
    eprintln!(
        "hotloop checksum {r:x?} nzcv={}{}{}{}",
        m.cpu.n as u8, m.cpu.z as u8, m.cpu.c as u8, m.cpu.v as u8
    );
}

fn cpu_ns() -> u64 {
    std::fs::read_to_string("/proc/thread-self/schedstat")
        .ok()
        .and_then(|s| s.split_whitespace().next().and_then(|v| v.parse().ok()))
        .unwrap_or(0)
}

#[test]
#[ignore]
fn hotloop_bench() {
    let iters = 3_000_000u64;
    for run in 0..5 {
        let mut m = machine(iters);
        let t = std::time::Instant::now();
        let c0 = cpu_ns();
        m.run(u64::MAX / 2).unwrap();
        let dt = t.elapsed().as_secs_f64();
        let cpu = (cpu_ns() - c0) as f64 / 1e9;
        eprintln!(
            "hotloop run {run}: {} instr wall {:.3}s cpu {:.3}s = {:.1} Minstr/s(cpu), {:.2} ns/instr(cpu)",
            m.steps, dt, cpu, m.steps as f64 / cpu / 1e6, cpu * 1e9 / m.steps as f64
        );
    }
}
