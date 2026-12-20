//! Large System Extension atomics (LD<op>, ST<op>, SWP, CAS, CASP), LDAPR,
//! LDAPUR/STLUR, and the integer-memory words the legacy load/store path
//! would otherwise misdecode (PRFM must not write its "register").
//!
//! Guest threads are cooperative, so read-modify-write sequences are atomic.
use super::{ExecError, Machine};

fn sext(v: u64, bytes: usize) -> i64 {
    let s = 64 - 8 * bytes as u32;
    ((v << s) as i64) >> s
}
fn trunc(v: u64, bytes: usize) -> u64 {
    if bytes == 8 {
        v
    } else {
        v & ((1u64 << (8 * bytes)) - 1)
    }
}

impl Machine {
    /// True for words in the 0x38000000 load/store class that the legacy
    /// `execute_integer_memory` decodes wrongly (atomics, LDAPR, PRFM/PRFUM).
    /// The caller should route these to `exec_extra` instead.
    pub(super) fn is_extra_integer_memory(w: u32) -> bool {
        if w & 0x3e00_0000 != 0x3800_0000 {
            return false;
        }
        let size = (w >> 30) & 3;
        let opc = (w >> 22) & 3;
        // PRFM/PRFUM/PRFM(register): size=3, opc=2 - a hint, never a load.
        if size == 3 && opc == 2 && w & 0x0100_0000 != 0 {
            return true;
        }
        if w & 0x0100_0000 != 0 {
            return false;
        }
        if size == 3 && opc == 2 {
            return true;
        }
        // Register-offset form requires bits 11:10 == 10; 00 is atomics/LDAPR,
        // 01/11 are LDRAA/LDRAB.
        w & 0x0020_0000 != 0 && w & 0x0c00 != 0x0800
    }

    pub(super) fn exec_atomics(&mut self, w: u32) -> Option<Result<(), ExecError>> {
        // PRFM literal.
        if w & 0xff00_0000 == 0xd800_0000 {
            return Some(Ok(()));
        }
        // PRFM / PRFUM (immediate, unscaled, register): no architectural effect.
        if w & 0xffc0_0000 == 0xf980_0000
            || (w & 0xffe0_0c00 == 0xf880_0000)
            || (w & 0xffe0_0c00 == 0xf8a0_0800)
        {
            return Some(Ok(()));
        }
        // LD<op>/ST<op>/SWP/LDAPR: size 111 0 00 A R 1 Rs o3 opc 00 Rn Rt.
        if w & 0x3f20_0c00 == 0x3820_0000 {
            return Some(self.atomic_rmw(w));
        }
        // CAS / CASA / CASAL / CASL (+B/H): size 001000 1 L 1 Rs o0 11111 Rn Rt.
        if w & 0x3fa0_7c00 == 0x08a0_7c00 {
            return Some(self.cas(w));
        }
        // CASP: 0 sz 001000 0 L 1 Rs o0 11111 Rn Rt.
        if w & 0xbfa0_7c00 == 0x0820_7c00 {
            return Some(self.casp(w));
        }
        // LDAPUR / STLUR / LDAPURS*: size 011001 opc 0 imm9 00 Rn Rt.
        if w & 0x3f20_0c00 == 0x1900_0000 {
            return Some(self.rcpc_unscaled(w));
        }
        None
    }

    fn atomic_rmw(&mut self, w: u32) -> Result<(), ExecError> {
        let bytes = 1usize << (w >> 30);
        let rs = self.cpu.read((w >> 16) & 31);
        let rn = (w >> 5) & 31;
        let rt = w & 31;
        let addr = self.cpu.read_sp(rn);
        let o3 = w & (1 << 15) != 0;
        let opc = (w >> 12) & 7;
        if o3 {
            return match opc {
                // SWP
                0 => {
                    let old = self.memory.read_scalar(addr, bytes)?;
                    self.memory.write_bytes(addr, &rs.to_le_bytes()[..bytes])?;
                    self.cpu.write(rt, old);
                    Ok(())
                }
                // LDAPR (A=1, R=0, Rs=31)
                4 if (w >> 16) & 31 == 31 => {
                    let v = self.memory.read_scalar(addr, bytes)?;
                    self.cpu.write(rt, v);
                    Ok(())
                }
                _ => Err(ExecError::UnsupportedInstruction {
                    pc: self.cpu.pc.wrapping_sub(4),
                    word: w,
                }),
            };
        }
        let old = self.memory.read_scalar(addr, bytes)?;
        let s = trunc(rs, bytes);
        let new = match opc {
            0 => old.wrapping_add(s),
            1 => old & !s,
            2 => old ^ s,
            3 => old | s,
            4 => {
                if sext(old, bytes) >= sext(s, bytes) {
                    old
                } else {
                    s
                }
            }
            5 => {
                if sext(old, bytes) <= sext(s, bytes) {
                    old
                } else {
                    s
                }
            }
            6 => old.max(s),
            _ => old.min(s),
        };
        self.memory
            .write_bytes(addr, &trunc(new, bytes).to_le_bytes()[..bytes])?;
        self.cpu.write(rt, old);
        Ok(())
    }

    fn cas(&mut self, w: u32) -> Result<(), ExecError> {
        let bytes = 1usize << (w >> 30);
        let rs = (w >> 16) & 31;
        let addr = self.cpu.read_sp((w >> 5) & 31);
        let old = self.memory.read_scalar(addr, bytes)?;
        if old == trunc(self.cpu.read(rs), bytes) {
            let new = trunc(self.cpu.read(w & 31), bytes);
            self.memory.write_bytes(addr, &new.to_le_bytes()[..bytes])?;
        }
        self.cpu.write(rs, old);
        Ok(())
    }

    fn casp(&mut self, w: u32) -> Result<(), ExecError> {
        let bytes = if w & (1 << 30) != 0 { 8 } else { 4 };
        let rs = (w >> 16) & 31;
        let rt = w & 31;
        if rs & 1 != 0 || rt & 1 != 0 {
            return Err(ExecError::UnsupportedInstruction {
                pc: self.cpu.pc.wrapping_sub(4),
                word: w,
            });
        }
        let addr = self.cpu.read_sp((w >> 5) & 31);
        let lo = self.memory.read_scalar(addr, bytes)?;
        let hi = self.memory.read_scalar(addr + bytes as u64, bytes)?;
        let (cl, ch) = (
            trunc(self.cpu.read(rs), bytes),
            trunc(self.cpu.read(rs + 1), bytes),
        );
        if lo == cl && hi == ch {
            let (nl, nh) = (
                trunc(self.cpu.read(rt), bytes),
                trunc(self.cpu.read(rt + 1), bytes),
            );
            self.memory.write_bytes(addr, &nl.to_le_bytes()[..bytes])?;
            self.memory
                .write_bytes(addr + bytes as u64, &nh.to_le_bytes()[..bytes])?;
        }
        self.cpu.write(rs, lo);
        self.cpu.write(rs + 1, hi);
        Ok(())
    }

    fn rcpc_unscaled(&mut self, w: u32) -> Result<(), ExecError> {
        let size = (w >> 30) & 3;
        let bytes = 1usize << size;
        let opc = (w >> 22) & 3;
        let imm9 = ((((w >> 12) & 0x1ff) as i64) << 55) >> 55;
        let addr = self.cpu.read_sp((w >> 5) & 31).wrapping_add(imm9 as u64);
        let rt = w & 31;
        match opc {
            0 => {
                let v = self.cpu.read(rt);
                self.memory.write_bytes(addr, &v.to_le_bytes()[..bytes])?;
            }
            1 => {
                let v = self.memory.read_scalar(addr, bytes)?;
                self.cpu.write(rt, v);
            }
            2 if size < 3 => {
                let v = self.memory.read_scalar(addr, bytes)?;
                self.cpu.write(rt, sext(v, bytes) as u64);
            }
            3 if size < 2 => {
                let v = self.memory.read_scalar(addr, bytes)?;
                self.cpu.write(rt, u64::from(sext(v, bytes) as u32));
            }
            _ => {
                return Err(ExecError::UnsupportedInstruction {
                    pc: self.cpu.pc.wrapping_sub(4),
                    word: w,
                })
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::exec_extra::testkit::*;

    const A: u64 = 0x10_0100;

    fn setup(init: u64) -> super::super::Machine {
        let mut m = machine();
        m.memory.write_bytes(A, &init.to_le_bytes()).unwrap();
        m.cpu.x[3] = A;
        m
    }
    fn mem(m: &super::super::Machine) -> u64 {
        m.memory.read_u64(A).unwrap()
    }
    /// LD<op> Xs/Ws, Xt, [X3] built from fields: size A R Rs o3 opc Rt.
    fn ld(size: u32, a: u32, r: u32, rs: u32, o3: u32, opc: u32, rt: u32) -> u32 {
        size << 30 | 0x3820_0000 | a << 23 | r << 22 | rs << 16 | o3 << 15 | opc << 12 | 3 << 5 | rt
    }

    #[test]
    fn ldadd_matches_llvm_mc_word_and_returns_old_value() {
        let mut m = setup(10);
        m.cpu.x[1] = 5;
        run(&mut m, 0xf821_0062); // LDADD X1, X2, [X3]
        assert_eq!(m.cpu.x[2], 10);
        assert_eq!(mem(&m), 15);
        assert_eq!(ld(3, 0, 0, 1, 0, 0, 2), 0xf821_0062);
    }

    #[test]
    fn ldadd_w_wraps_at_32_bits_and_zero_extends_old() {
        let mut m = setup(0xaaaa_bbbb_ffff_ffff);
        m.cpu.x[1] = 1;
        m.cpu.x[2] = u64::MAX;
        run(&mut m, ld(2, 1, 1, 1, 0, 0, 2)); // LDADDAL W1, W2, [X3]
        assert_eq!(m.cpu.x[2], 0xffff_ffff);
        assert_eq!(mem(&m), 0xaaaa_bbbb_0000_0000);
    }

    #[test]
    fn logical_and_minmax_ops() {
        let cases: [(u32, u64, u64, u64); 7] = [
            (1, 0xff00, 0x0ff0, 0xf000),        // LDCLR: old & !s
            (2, 0xff00, 0x0ff0, 0xf0f0),        // LDEOR
            (3, 0xff00, 0x0ff0, 0xfff0),        // LDSET
            (4, u64::MAX - 2, 2, 2),            // LDSMAX: -3 vs 2 -> 2
            (5, u64::MAX - 2, 2, u64::MAX - 2), // LDSMIN: -3
            (6, u64::MAX - 2, 2, u64::MAX - 2), // LDUMAX
            (7, u64::MAX - 2, 2, 2),            // LDUMIN
        ];
        for (opc, init, s, want) in cases {
            let mut m = setup(init);
            m.cpu.x[1] = s;
            run(&mut m, ld(3, 0, 0, 1, 0, opc, 2));
            assert_eq!(m.cpu.x[2], init, "opc {opc}");
            assert_eq!(mem(&m), want, "opc {opc}");
        }
    }

    #[test]
    fn byte_signed_max_compares_at_byte_width() {
        // Memory byte 0xfe (-2) vs Rs low byte 0x01: signed max is 0x01.
        let mut m = setup(0x1122_3344_5566_77fe);
        m.cpu.x[1] = 0xffff_ff01;
        run(&mut m, ld(0, 0, 0, 1, 0, 4, 2)); // LDSMAXB W1, W2, [X3]
        assert_eq!(m.cpu.x[2], 0xfe);
        assert_eq!(mem(&m), 0x1122_3344_5566_7701);
    }

    #[test]
    fn swp_and_store_alias_without_result_register() {
        let mut m = setup(7);
        m.cpu.x[1] = 99;
        run(&mut m, ld(3, 1, 1, 1, 1, 0, 2)); // SWPAL X1, X2, [X3]
        assert_eq!((m.cpu.x[2], mem(&m)), (7, 99));
        m.cpu.x[1] = 1;
        run(&mut m, 0xf821_007f); // STADD X1, [X3] (Rt = XZR)
        assert_eq!(mem(&m), 100);
    }

    #[test]
    fn cas_success_and_failure_update_rs_with_memory() {
        let cas = |size: u32, rs: u32, rt: u32| size << 30 | 0x08a0_7c00 | rs << 16 | 3 << 5 | rt;
        assert_eq!(cas(3, 1, 2), 0xc8a1_7c62); // CAS X1, X2, [X3]
        let mut m = setup(0x55);
        m.cpu.x[1] = 0x55;
        m.cpu.x[2] = 0x77;
        run(&mut m, cas(3, 1, 2));
        assert_eq!((mem(&m), m.cpu.x[1]), (0x77, 0x55));
        m.cpu.x[1] = 0x55; // expected is stale now
        m.cpu.x[2] = 0x99;
        run(&mut m, cas(3, 1, 2));
        assert_eq!((mem(&m), m.cpu.x[1]), (0x77, 0x77));
        // CASB compares only the low byte and leaves the rest of memory alone.
        let mut m = setup(0xaabb_ccdd_1122_3344);
        m.cpu.x[1] = 0xffff_0044;
        m.cpu.x[2] = 0x1ee;
        run(&mut m, cas(0, 1, 2));
        assert_eq!(mem(&m), 0xaabb_ccdd_1122_33ee);
        assert_eq!(m.cpu.x[1], 0x44);
    }

    #[test]
    fn casp_compares_and_swaps_both_halves() {
        let mut m = setup(0);
        m.memory.write_u64(A, 1).unwrap();
        m.memory.write_u64(A + 8, 2).unwrap();
        m.cpu.x[4] = A;
        m.cpu.x[0] = 1;
        m.cpu.x[1] = 2;
        m.cpu.x[2] = 10;
        m.cpu.x[3] = 20;
        // CASP X0, X1, X2, X3, [X4]
        let w = 0x4820_7c82u32; // llvm-mc: casp x0, x1, x2, x3, [x4]
        run(&mut m, w);
        assert_eq!(m.memory.read_u64(A).unwrap(), 10);
        assert_eq!(m.memory.read_u64(A + 8).unwrap(), 20);
        // Mismatch on the second half: nothing stored, Rs pair gets memory.
        m.cpu.x[0] = 10;
        m.cpu.x[1] = 21;
        m.cpu.x[2] = 0;
        run(&mut m, w);
        assert_eq!(m.memory.read_u64(A).unwrap(), 10);
        assert_eq!((m.cpu.x[0], m.cpu.x[1]), (10, 20));
    }

    #[test]
    fn rcpc_forms() {
        let mut m = setup(0x8070_ff80_7ffe_fffe);
        m.cpu.x[2] = A;
        m.memory
            .write_bytes(A + 8, &[0x11, 0x22, 0x33, 0x44])
            .unwrap();
        run(&mut m, 0xd940_3041); // LDAPUR X1, [X2, #3]
        assert_eq!(m.cpu.x[1], 0x3322_1180_70ff_807f);
        run(&mut m, 0x19c0_1041 | 0); // LDAPURSB W1, [X2, #1]: byte 0xff
        assert_eq!(m.cpu.x[1], 0xffff_ffff);
        run(&mut m, 0x9980_4041); // LDAPURSW X1, [X2, #4]
        assert_eq!(m.cpu.x[1], 0xffff_ffff_8070_ff80);
        m.cpu.x[2] = A + 8;
        m.cpu.x[5] = 0x0102_0304_0506_0708;
        run(&mut m, 0xd900_0000 | 0x1f8 << 12 | 2 << 5 | 5); // STLUR X5, [X2, #-8]
        assert_eq!(mem(&m), 0x0102_0304_0506_0708);
    }

    #[test]
    fn prfm_never_writes_its_operand_or_faults() {
        let mut m = machine();
        m.cpu.x[0] = 0xdead_0000_0000_0000; // unmapped
        m.cpu.x[1] = 0x42;
        for w in [
            0xf980_0001u32, // PRFM #1, [X0]   (immediate form)
            0xf880_0001,    // PRFUM #1, [X0]
            0xf8a1_6801,    // PRFM #1, [X0, X1] (register form)
        ] {
            assert!(super::super::Machine::is_extra_integer_memory(w), "{w:08x}");
            run(&mut m, w);
            assert_eq!(m.cpu.x[1], 0x42);
            assert_eq!(m.cpu.x[0], 0xdead_0000_0000_0000);
        }
        run(&mut m, 0xd800_0040); // PRFM literal
                                  // Plain loads stay on the legacy path.
        assert!(!super::super::Machine::is_extra_integer_memory(0xf940_0020)); // LDR X0,[X1]
        assert!(!super::super::Machine::is_extra_integer_memory(0xf861_6800)); // LDR X0,[X0,X1]
        assert!(!super::super::Machine::is_extra_integer_memory(0xb980_0020)); // LDRSW
        assert!(super::super::Machine::is_extra_integer_memory(0xf821_0062)); // LDADD
    }
}
