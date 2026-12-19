//! AArch64 one-source integer bit and byte operations.

use super::CpuState;

impl CpuState {
    /// RBIT, REV16, REV/REV32, CLZ, and CLS. Register 31 means ZR, not SP.
    pub(super) fn int_bitops(&mut self, w: u32) -> Option<()> {
        if w & 0x7fff_e000 != 0x5ac0_0000 {
            return None;
        }
        let wide = w & (1 << 31) != 0;
        let opcode = (w >> 10) & 7;
        let rn = (w >> 5) & 31;
        let rd = w & 31;
        let x = self.read(rn);
        let y = x as u32;

        let result = match (wide, opcode) {
            (false, 0) => u64::from(y.reverse_bits()),
            (true, 0) => x.reverse_bits(),
            (_, 1) => {
                // Swap neighboring bytes, preserving their 16-bit lanes.
                const LOW_BYTES: u64 = 0x00ff_00ff_00ff_00ff;
                ((x & LOW_BYTES) << 8) | ((x >> 8) & LOW_BYTES)
            }
            // Opcode 2 is REV Wd,Wn or REV32 Xd,Xn.
            (false, 2) => u64::from(y.swap_bytes()),
            (true, 2) => {
                (u64::from(((x >> 32) as u32).swap_bytes()) << 32) | u64::from(y.swap_bytes())
            }
            // Opcode 3 is the full-width byte reversal and only has an X form.
            (true, 3) => x.swap_bytes(),
            (false, 4) => u64::from(y.leading_zeros()),
            (true, 4) => u64::from(x.leading_zeros()),
            // CLS excludes the sign bit itself. Invert negative operands so
            // the sign-bit run is counted the same way for either sign.
            (false, 5) => u64::from((y ^ ((y as i32 >> 31) as u32)).leading_zeros() - 1),
            (true, 5) => u64::from((x ^ ((x as i64 >> 63) as u64)).leading_zeros() - 1),
            _ => return None,
        };
        self.write(
            rd,
            if wide {
                result
            } else {
                u64::from(result as u32)
            },
        );
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn int_bitops_rev_executes_the_two_reported_widths() {
        let mut cpu = CpuState::new(0, 0);
        cpu.x[2] = 0xfedc_ba98_7654_3210;
        cpu.x[8] = u64::MAX;
        cpu.x[16] = 0x0011_2233_4455_6677;
        assert_eq!(cpu.int_bitops(0x5ac0_0848), Some(())); // REV W8, W2
        assert_eq!(cpu.x[8], 0x1032_5476);
        assert_eq!(cpu.int_bitops(0xdac0_0e16), Some(())); // REV X22, X16
        assert_eq!(cpu.x[22], 0x7766_5544_3322_1100);
    }

    #[test]
    fn int_bitops_reverses_bits_and_bytes_in_the_correct_containers() {
        let mut cpu = CpuState::new(0, 0);
        cpu.x[1] = 0x8000_0000_8000_0002;
        assert_eq!(cpu.int_bitops(0x5ac0_0020), Some(())); // RBIT W0, W1
        assert_eq!(cpu.x[0], 0x4000_0001);
        assert_eq!(cpu.int_bitops(0xdac0_0021), Some(())); // RBIT X1, X1
        assert_eq!(cpu.x[1], 0x4000_0001_0000_0001);

        cpu.x[1] = 0x0123_4567_89ab_cdef;
        for (opcode, expected) in [
            (0x5ac0_0420, 0xab89_efcd),           // REV16 W0, W1
            (0xdac0_0420, 0x2301_6745_ab89_efcd), // REV16 X0, X1
            (0xdac0_0820, 0x6745_2301_efcd_ab89), // REV32 X0, X1
        ] {
            assert_eq!(cpu.int_bitops(opcode), Some(()));
            assert_eq!(cpu.x[0], expected);
        }
    }

    #[test]
    fn int_bitops_counts_leading_zero_and_redundant_sign_bits() {
        let mut cpu = CpuState::new(0, 0);
        cpu.x[1] = 0x0000_0000_000f_0000;
        assert_eq!(cpu.int_bitops(0x5ac0_1020), Some(())); // CLZ W0, W1
        assert_eq!(cpu.x[0], 12);
        assert_eq!(cpu.int_bitops(0xdac0_1020), Some(())); // CLZ X0, X1
        assert_eq!(cpu.x[0], 44);

        cpu.x[1] = 0xff00_0000_00ff_ffff;
        assert_eq!(cpu.int_bitops(0x5ac0_1420), Some(())); // CLS W0, W1, positive
        assert_eq!(cpu.x[0], 7);
        assert_eq!(cpu.int_bitops(0xdac0_1420), Some(())); // CLS X0, X1, negative
        assert_eq!(cpu.x[0], 7);
        cpu.x[1] = u64::MAX;
        assert_eq!(cpu.int_bitops(0x5ac0_1420), Some(()));
        assert_eq!(cpu.x[0], 31);
        assert_eq!(cpu.int_bitops(0xdac0_1420), Some(()));
        assert_eq!(cpu.x[0], 63);
        cpu.x[1] = 0x8000_0000;
        assert_eq!(cpu.int_bitops(0x5ac0_1420), Some(()));
        assert_eq!(cpu.x[0], 0);
    }

    #[test]
    fn int_bitops_uses_zero_register_not_sp_and_does_not_change_flags() {
        let mut cpu = CpuState::new(0, 0x7fff_ff88);
        cpu.x[1] = u64::MAX;
        (cpu.n, cpu.z, cpu.c, cpu.v) = (true, false, true, false);
        assert_eq!(cpu.int_bitops(0xdac0_13e0), Some(())); // CLZ X0, XZR
        assert_eq!(cpu.x[0], 64);
        assert_eq!(cpu.int_bitops(0x5ac0_083f), Some(())); // REV WZR, W1
        assert_eq!(cpu.sp, 0x7fff_ff88);
        assert_eq!((cpu.n, cpu.z, cpu.c, cpu.v), (true, false, true, false));
    }

    #[test]
    fn int_bitops_declines_reserved_and_unrelated_encodings() {
        let mut cpu = CpuState::new(0, 0);
        cpu.x[0] = 0x0123_4567_89ab_cdef;
        for w in [
            0x5ac0_0c20, // 64-bit REV opcode with sf=0.
            0xdac0_1820, // A different opcode, not in this family subset.
            0x5ac1_0020, // Nonzero opcode2 field.
            0x5ac0_2020, // Nonzero high opcode bits.
            0x1ac0_0820, // A different instruction class.
        ] {
            assert_eq!(cpu.int_bitops(w), None, "{w:#010x}");
            assert_eq!(cpu.x[0], 0x0123_4567_89ab_cdef);
        }
    }
}
