//! AArch64 Advanced SIMD unscaled integer-to-floating-point conversions.
use super::CpuState;

impl CpuState {
    #[inline]
    pub(super) fn vector_int_convert(&mut self, word: u32) -> Option<()> {
        if word & 0x9fbf_fc00 != 0x0e21_d800 {
            return None;
        }
        let q = word & (1 << 30) != 0;
        let unsigned = word & (1 << 29) != 0;
        let double = word & (1 << 22) != 0;
        if double && !q {
            return None;
        }
        let rd = (word & 31) as usize;
        let rn = ((word >> 5) & 31) as usize;
        let source = self.get_q(rn);

        // The current interpreter uses the default FP environment. Integer
        // casts round directly to the target IEEE size, ties to even.
        let result = if double {
            let convert = |value: u64| {
                let f = if unsigned {
                    value as f64
                } else {
                    value as i64 as f64
                };
                u128::from(f.to_bits())
            };
            convert(source as u64) | (convert((source >> 64) as u64) << 64)
        } else {
            let mut result = 0u128;
            for lane in 0..if q { 4 } else { 2 } {
                let shift = 32 * lane;
                let value = (source >> shift) as u32;
                let f = if unsigned {
                    value as f32
                } else {
                    value as i32 as f32
                };
                result |= u128::from(f.to_bits()) << shift;
            }
            result
        };
        self.set_q(rd, result);
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lanes32(words: [u32; 4]) -> u128 {
        words
            .into_iter()
            .enumerate()
            .fold(0, |v, (i, bits)| v | (u128::from(bits) << (32 * i)))
    }

    fn lanes64(lo: u64, hi: u64) -> u128 {
        u128::from(lo) | (u128::from(hi) << 64)
    }

    #[test]
    fn exact_guest_ucvtf_2d_preserves_aliased_input_and_rounds() {
        let mut cpu = CpuState::default();
        cpu.set_q(2, lanes64(u64::MAX, 9_007_199_254_740_993));
        assert_eq!(cpu.vector_int_convert(0x6e61_d842), Some(()));
        // u64::MAX rounds to +2^64. 2^53+1 is halfway and rounds to even 2^53.
        assert_eq!(
            cpu.get_q(2),
            lanes64(0x43f0_0000_0000_0000, 0x4340_0000_0000_0000)
        );
    }

    #[test]
    fn signed_and_unsigned_2s_clear_the_upper_half() {
        let mut cpu = CpuState::default();
        let source = lanes32([u32::MAX, i32::MIN as u32, 1, 2]);
        cpu.set_q(1, source);
        cpu.set_q(3, u128::MAX);
        assert_eq!(cpu.vector_int_convert(0x0e21_d823), Some(())); // SCVTF v3.2s, v1.2s
        assert_eq!(cpu.get_q(3), lanes32([0xbf80_0000, 0xcf00_0000, 0, 0]));
        cpu.set_q(3, u128::MAX);
        assert_eq!(cpu.vector_int_convert(0x2e21_d823), Some(())); // UCVTF v3.2s, v1.2s
        assert_eq!(cpu.get_q(3), lanes32([0x4f80_0000, 0x4f00_0000, 0, 0]));
        assert_eq!(cpu.get_q(1), source);
    }

    #[test]
    fn signed_and_unsigned_4s_convert_all_four_lanes() {
        let mut cpu = CpuState::default();
        cpu.set_q(1, lanes32([0, 16_777_217, u32::MAX, i32::MIN as u32]));
        assert_eq!(cpu.vector_int_convert(0x4e21_d824), Some(())); // SCVTF v4.4s, v1.4s
        assert_eq!(
            cpu.get_q(4),
            lanes32([0, 0x4b80_0000, 0xbf80_0000, 0xcf00_0000])
        );
        assert_eq!(cpu.vector_int_convert(0x6e21_d824), Some(())); // UCVTF v4.4s, v1.4s
        assert_eq!(
            cpu.get_q(4),
            lanes32([0, 0x4b80_0000, 0x4f80_0000, 0x4f00_0000])
        );
    }

    #[test]
    fn signed_2d_converts_negative_64_bit_lanes_without_truncating() {
        let mut cpu = CpuState::default();
        cpu.set_q(1, lanes64(i64::MIN as u64, u64::MAX));
        assert_eq!(cpu.vector_int_convert(0x4e61_d827), Some(())); // SCVTF v7.2d, v1.2d
        assert_eq!(
            cpu.get_q(7),
            lanes64(0xc3e0_0000_0000_0000, 0xbff0_0000_0000_0000)
        );
    }

    #[test]
    fn reserved_or_different_forms_do_not_write() {
        let mut cpu = CpuState::default();
        cpu.set_q(0, u128::MAX);
        for word in [
            0x2e61_d800, // Q=0, size=1: unallocated .1d
            0x4ee1_d800, // bit 23 is fixed zero; not SCVTF
            0x4e79_d800, // half-precision opcode family, not implemented
            0x4ea1_b800, // FCVTZS is a different opcode
            0x5e21_d800, // scalar Advanced SIMD encoding
            0x4e21_dc00, // different low opcode bits
        ] {
            assert_eq!(cpu.vector_int_convert(word), None, "{word:#010x}");
            assert_eq!(cpu.get_q(0), u128::MAX);
        }
    }
}
