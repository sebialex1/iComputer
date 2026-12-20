//! Coverage additions for AArch64 encodings the legacy decoder rejects.
//!
//! Everything here is reached only from the final "unsupported" fallthrough of
//! `Machine::execute_legacy` (and `execute_fp_fused`), so it can never change
//! the behaviour of an encoding that already worked. See
//! docs/android-port-handoff/agents/arm64_coverage.md for the list.
use super::{CpuState, ExecError, Machine};

impl Machine {
    /// Try the extra decoders. `None` means "still unsupported".
    pub(super) fn exec_extra(&mut self, w: u32, pc: u64) -> Option<Result<(), ExecError>> {
        if let Some(r) = self.exec_system(w, pc) {
            return Some(r);
        }
        if let Some(r) = self.exec_atomics(w) {
            return Some(r);
        }
        if let Some(r) = self.exec_structs(w) {
            return Some(r);
        }
        if self.cpu.exec_neon_int(w).is_some()
            || self.cpu.exec_neon_fp(w).is_some()
            || self.cpu.exec_crypto(w).is_some()
        {
            return Some(Ok(()));
        }
        None
    }
}

#[cfg(test)]
mod hw;

/// Shared test scaffolding for the exec_* modules.
#[cfg(test)]
pub(super) mod testkit {
    use super::super::*;

    pub fn machine() -> Machine {
        let mut mem = GuestMemory::new();
        mem.map_region(0x1000, 0x1000);
        mem.map_region(0x10_0000, 0x1_0000);
        let mut cpu = CpuState::new(0x1000, 0x10_F000);
        cpu.x[30] = 0x1_0000_0000;
        Machine::new(cpu, mem, StubRegistry::with_builtins(), vec![])
    }

    /// Run one word through the extra decoders; panics if unsupported.
    pub fn run(m: &mut Machine, w: u32) {
        m.cpu.pc = 0x1004;
        m.exec_extra(w, 0x1000)
            .unwrap_or_else(|| panic!("{w:08x} not handled"))
            .unwrap_or_else(|e| panic!("{w:08x} failed: {e:?}"));
    }

    pub fn q(m: &Machine, r: usize) -> u128 {
        m.cpu.get_q(r)
    }
    pub fn set_q(m: &mut Machine, r: usize, v: u128) {
        m.cpu.set_q(r, v)
    }
    /// Build a u128 from 32-bit lanes (lane 0 first).
    pub fn s4(l: [u32; 4]) -> u128 {
        l.iter()
            .enumerate()
            .fold(0, |a, (i, &x)| a | (x as u128) << (32 * i))
    }
    pub fn h8(l: [u16; 8]) -> u128 {
        l.iter()
            .enumerate()
            .fold(0, |a, (i, &x)| a | (x as u128) << (16 * i))
    }
    pub fn b16(l: [u8; 16]) -> u128 {
        u128::from_le_bytes(l)
    }
    pub fn d2(l: [u64; 2]) -> u128 {
        l[0] as u128 | (l[1] as u128) << 64
    }
    #[allow(dead_code)]
    pub fn _unused(_: &CpuState) {}
}
