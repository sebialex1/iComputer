//! System-class encodings: hints, barriers, selected MRS/MSR, cache ops.
//!
//! The interpreter is single-memory-order, so barriers are no-ops. PAC
//! instructions are treated as identity (pointers are never signed).
use super::{ExecError, Machine};
use std::cell::Cell;
use std::sync::OnceLock;
use std::time::Instant;

/// Counter frequency reported by CNTFRQ_EL0 (24 MHz, as on Apple cores).
pub(super) const COUNTER_HZ: u64 = 24_000_000;

thread_local! {
    static TPIDR_EL0: Cell<u64> = const { Cell::new(0) };
    static TPIDRRO_EL0: Cell<u64> = const { Cell::new(0) };
}

const fn sysreg(op0: u32, op1: u32, crn: u32, crm: u32, op2: u32) -> u32 {
    (op0 << 14) | (op1 << 11) | (crn << 7) | (crm << 3) | op2
}
const TPIDR_EL0_KEY: u32 = sysreg(3, 3, 13, 0, 2);
const TPIDRRO_EL0_KEY: u32 = sysreg(3, 3, 13, 0, 3);
const CNTFRQ_EL0_KEY: u32 = sysreg(3, 3, 14, 0, 0);
const CNTPCT_EL0_KEY: u32 = sysreg(3, 3, 14, 0, 1);
const CNTVCT_EL0_KEY: u32 = sysreg(3, 3, 14, 0, 2);
const DCZID_EL0_KEY: u32 = sysreg(3, 3, 0, 0, 7);
const CTR_EL0_KEY: u32 = sysreg(3, 3, 0, 0, 1);

fn counter() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    let ns = START.get_or_init(Instant::now).elapsed().as_nanos();
    (ns * u128::from(COUNTER_HZ) / 1_000_000_000) as u64
}

impl Machine {
    pub(super) fn exec_system(&mut self, w: u32, _pc: u64) -> Option<Result<(), ExecError>> {
        // HINT space (NOP, YIELD, WFE, WFI, SEV, SEVL, BTI, PACIASP, ...).
        if w & 0xffff_f01f == 0xd503_201f {
            return Some(Ok(()));
        }
        // Barriers / CLREX / SB (CRn = 3): DSB, DMB, ISB are ordering no-ops.
        if w & 0xffff_f01f == 0xd503_301f {
            if (w >> 5) & 7 == 2 {
                self.memory.reservation = None;
            }
            return Some(Ok(()));
        }
        // DC ZVA, Xt: zero one 64-byte block (DCZID_EL0 reports 64 bytes).
        if w & 0xffff_ffe0 == 0xd50b_7420 {
            let addr = self.cpu.read(w & 31) & !63;
            return Some(
                self.memory
                    .write_bytes(addr, &[0u8; 64])
                    .map_err(Into::into),
            );
        }
        // Other cache maintenance (DC/IC): no caches to maintain.
        if w & 0xfff8_0000 == 0xd508_0000 && (w >> 12) & 15 == 7 {
            return Some(Ok(()));
        }
        // MRS Xt, <reg> (L=1) and MSR <reg>, Xt (L=0) for o0=1 system registers.
        if w & 0xffd0_0000 == 0xd510_0000 {
            let read = w & (1 << 21) != 0;
            let key = (w >> 5) & 0xffff;
            let rt = w & 31;
            if read {
                let v = match key {
                    TPIDR_EL0_KEY => TPIDR_EL0.with(Cell::get),
                    TPIDRRO_EL0_KEY => TPIDRRO_EL0.with(Cell::get),
                    CNTFRQ_EL0_KEY => COUNTER_HZ,
                    CNTPCT_EL0_KEY | CNTVCT_EL0_KEY => counter(),
                    DCZID_EL0_KEY => 4,
                    CTR_EL0_KEY => 0x8444_c004,
                    _ => return None,
                };
                self.cpu.write(rt, v);
                return Some(Ok(()));
            }
            let v = self.cpu.read(rt);
            match key {
                TPIDR_EL0_KEY => TPIDR_EL0.with(|c| c.set(v)),
                TPIDRRO_EL0_KEY => TPIDRRO_EL0.with(|c| c.set(v)),
                _ => return None,
            }
            return Some(Ok(()));
        }
        // Pointer authentication without signed pointers: identity.
        // PACIA/PACIB/PACDA/PACDB/AUT*/XPAC* (data-processing 1 source, opcode2=00001).
        if w & 0xffff_8000 == 0xdac1_0000 && (w >> 10) & 0x3f <= 0x11 {
            return Some(Ok(()));
        }
        // RETAA/RETAB: return through x30. BRAA/BLRAA(+Z): branch through Xn.
        if w & 0xffff_fbff == 0xd65f_0bff {
            self.cpu.pc = self.cpu.x[30];
            return Some(Ok(()));
        }
        if w & 0xfeff_f800 == 0xd61f_0800 || w & 0xfeff_f800 == 0xd63f_0800 {
            let target = self.cpu.read((w >> 5) & 31);
            if w & 0x0020_0000 != 0 {
                self.cpu.x[30] = self.cpu.pc;
            }
            self.cpu.pc = target;
            return Some(Ok(()));
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::super::exec_extra::testkit::*;
    use super::*;

    #[test]
    fn hints_and_barriers_are_architectural_nops() {
        let mut m = machine();
        m.cpu.x[1] = 0x1234;
        for w in [
            0xd503_203f, // YIELD
            0xd503_205f, // WFE
            0xd503_207f, // WFI
            0xd503_209f, // SEV
            0xd503_245f, // BTI C
            0xd503_233f, // PACIASP
            0xd503_23bf, // AUTIASP
            0xd503_3bbf, // DMB ISH
            0xd503_3f9f, // DSB SY
            0xd503_3fdf, // ISB
        ] {
            run(&mut m, w);
            assert_eq!(m.cpu.x[1], 0x1234);
            assert_eq!(m.cpu.pc, 0x1004);
        }
    }

    #[test]
    fn clrex_drops_reservation_but_dmb_keeps_it() {
        let mut m = machine();
        m.memory.reservation = Some((0x10_0000, 8));
        run(&mut m, 0xd503_3bbf);
        assert_eq!(m.memory.reservation, Some((0x10_0000, 8)));
        run(&mut m, 0xd503_3f5f); // CLREX #15
        assert_eq!(m.memory.reservation, None);
    }

    #[test]
    fn mrs_counter_registers() {
        let mut m = machine();
        run(&mut m, 0xd53b_e000); // MRS X0, CNTFRQ_EL0
        assert_eq!(m.cpu.x[0], 24_000_000);
        run(&mut m, 0xd53b_00e0); // MRS X0, DCZID_EL0
        assert_eq!(m.cpu.x[0], 4);
        run(&mut m, 0xd53b_0020); // MRS X0, CTR_EL0
        assert_eq!(m.cpu.x[0], 0x8444_c004);
        run(&mut m, 0xd53b_e041); // MRS X1, CNTVCT_EL0
        let a = m.cpu.x[1];
        std::thread::sleep(std::time::Duration::from_millis(5));
        run(&mut m, 0xd53b_e041);
        // 5 ms is at least 120_000 ticks at 24 MHz.
        assert!(m.cpu.x[1] >= a + 120_000, "{a} -> {}", m.cpu.x[1]);
    }

    #[test]
    fn tpidr_roundtrip_and_unknown_register_stays_unsupported() {
        let mut m = machine();
        m.cpu.x[5] = 0xdead_beef_0000_0010;
        run(&mut m, 0xd51b_d045); // MSR TPIDR_EL0, X5
        run(&mut m, 0xd53b_d046); // MRS X6, TPIDR_EL0
        assert_eq!(m.cpu.x[6], 0xdead_beef_0000_0010);
        run(&mut m, 0xd53b_d069); // MRS X9, TPIDRRO_EL0 (separate register)
        assert_eq!(m.cpu.x[9], 0);
        // MIDR_EL1 is EL1-only: not emulated.
        assert!(m.exec_extra(0xd538_0000, 0x1000).is_none());
    }

    #[test]
    fn dc_zva_zeroes_the_aligned_64_byte_block() {
        let mut m = machine();
        m.memory.write_bytes(0x10_0000, &[0xffu8; 192]).unwrap();
        m.cpu.x[0] = 0x10_0050; // inside the block at 0x100040
        run(&mut m, 0xd50b_7420); // DC ZVA, X0
        let d = m.memory.read_bytes(0x10_0000, 192).unwrap();
        assert!(d[..64].iter().all(|&b| b == 0xff));
        assert!(d[64..128].iter().all(|&b| b == 0));
        assert!(d[128..].iter().all(|&b| b == 0xff));
        run(&mut m, 0xd50b_7b20); // DC CVAU, X0: no-op
    }

    #[test]
    fn authenticated_branches_use_the_plain_target() {
        let mut m = machine();
        m.cpu.x[30] = 0x4000;
        run(&mut m, 0xd65f_0bff); // RETAA
        assert_eq!(m.cpu.pc, 0x4000);
        m.cpu.x[0] = 0x5000;
        run(&mut m, 0xd63f_081f); // BLRAAZ X0
        assert_eq!(m.cpu.pc, 0x5000);
        assert_eq!(m.cpu.x[30], 0x1004);
        m.cpu.x[2] = 0x6000;
        run(&mut m, 0xd61f_085f); // BRAAZ X2
        assert_eq!(m.cpu.pc, 0x6000);
        m.cpu.x[0] = 0x1234;
        run(&mut m, 0xdac1_0020); // PACIA X0, X1: identity
        assert_eq!(m.cpu.x[0], 0x1234);
    }
}
