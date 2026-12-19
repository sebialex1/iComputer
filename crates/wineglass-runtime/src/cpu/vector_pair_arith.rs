//! AArch64 Advanced SIMD pairwise add and integer multiply-accumulate.
use super::CpuState;

#[inline]
fn float_pair_sum(pair: u128, bits: usize) -> u128 {
    if bits == 32 {
        u128::from((f32::from_bits(pair as u32) + f32::from_bits((pair >> 32) as u32)).to_bits())
    } else {
        u128::from((f64::from_bits(pair as u64) + f64::from_bits((pair >> 64) as u64)).to_bits())
    }
}

impl CpuState {
    #[inline]
    pub(super) fn vector_pair_arith(&mut self, word: u32) -> Option<()> {
        let scalar_fp = word & 0xffbf_fc00 == 0x7e30_d800;
        let scalar_int = word & 0xffff_fc00 == 0x5ef1_b800;
        // These are the single- and double-precision FADDP forms, not FP16.
        let vector_fp = word & 0xbfa0_fc00 == 0x2e20_d400;
        let vector_int = word & 0xbf20_fc00 == 0x0e20_bc00;
        // MLA and MLS differ only in U (bit 29).
        if !scalar_fp
            && !scalar_int
            && !vector_fp
            && !vector_int
            && word & 0x9f20_fc00 != 0x0e20_9400
        {
            return None;
        }
        let rd = (word & 31) as usize;
        let rn = ((word >> 5) & 31) as usize;
        let n = self.get_q(rn);
        if scalar_fp || scalar_int {
            let result = if scalar_fp {
                float_pair_sum(n, 32 << ((word >> 22) & 1))
            } else {
                u128::from((n as u64).wrapping_add((n >> 64) as u64))
            };
            // A scalar register write clears every bit above its result width.
            self.set_q(rd, result);
            return Some(());
        }
        let q = (word >> 30) & 1;
        let width = 64 << q;
        let size = ((word >> 22) & 3) as usize;
        let rm = ((word >> 16) & 31) as usize;
        let m = self.get_q(rm);
        let mut result = 0;

        if vector_fp || vector_int {
            let bits = if vector_fp { 32 << size } else { 8 << size };
            if bits == 64 && q == 0 {
                return None;
            }
            // Write pairs from Vn followed by pairs from Vm. Snapshotting both
            // sources above keeps aliasing harmless, and Q=0 never uses high bits.
            let pairs = width / (2 * bits);
            let mask = (1u128 << bits) - 1;
            for (group, src) in [n, m].into_iter().enumerate() {
                for lane in 0..pairs {
                    let pair = src >> (2 * lane * bits);
                    let raw = if vector_fp {
                        float_pair_sum(pair, bits)
                    } else {
                        ((pair & mask) + ((pair >> bits) & mask)) & mask
                    };
                    result |= raw << ((group * pairs + lane) * bits);
                }
            }
        } else {
            if size == 3 {
                return None;
            }
            let bits = 8 << size;
            let mask = (1u128 << bits) - 1;
            let subtract = word & (1 << 29) != 0;
            let d = self.get_q(rd);
            for lane in 0..width / bits {
                let shift = lane * bits;
                let product = ((n >> shift) & mask) * ((m >> shift) & mask);
                let old = (d >> shift) & mask;
                let raw = if subtract {
                    old.wrapping_sub(product)
                } else {
                    old.wrapping_add(product)
                };
                result |= (raw & mask) << shift;
            }
        }

        self.set_q(rd, result);
        Some(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    fn words(lanes: [u32; 4]) -> u128 {
        lanes
            .into_iter()
            .enumerate()
            .fold(0, |acc, (i, v)| acc | (u128::from(v) << (32 * i)))
    }

    fn halfwords(lanes: [u16; 8]) -> u128 {
        lanes
            .into_iter()
            .enumerate()
            .fold(0, |acc, (i, v)| acc | (u128::from(v) << (16 * i)))
    }

    fn floats(lanes: [f32; 4]) -> u128 {
        words(lanes.map(f32::to_bits))
    }

    fn doubles(lo: f64, hi: f64) -> u128 {
        u128::from(lo.to_bits()) | (u128::from(hi.to_bits()) << 64)
    }

    #[test]
    fn faddp_orders_pairs_from_each_source() {
        let mut cpu = CpuState::default();
        cpu.set_q(1, floats([1.25, 2.5, -4.0, 1.0]));
        cpu.set_q(2, floats([10.0, 5.0, 0.5, -0.25]));
        // FADDP V0.4S, V1.4S, V2.4S
        assert_eq!(cpu.vector_pair_arith(0x6e22_d420), Some(()));
        assert_eq!(cpu.get_q(0), floats([3.75, -3.0, 15.0, 0.25]));
    }

    #[test]
    fn faddp_narrow_clears_upper_bits_with_destination_alias() {
        let mut cpu = CpuState::default();
        cpu.set_q(3, floats([1.0, 2.0, -99.0, 99.0]));
        cpu.set_q(4, floats([-1.0, 0.5, 44.0, 17.0]));
        // FADDP V4.2S, V3.2S, V4.2S
        assert_eq!(cpu.vector_pair_arith(0x2e24_d464), Some(()));
        assert_eq!(cpu.get_q(4), floats([3.0, -0.5, 0.0, 0.0]));
    }

    #[test]
    fn faddp_double_preserves_64_bit_lanes() {
        let mut cpu = CpuState::default();
        cpu.set_q(1, doubles(f64::MAX, f64::MAX));
        cpu.set_q(2, doubles(-10.0, 2.5));
        // FADDP V1.2D, V1.2D, V2.2D
        assert_eq!(cpu.vector_pair_arith(0x6e62_d421), Some(()));
        assert_eq!(cpu.get_q(1), doubles(f64::INFINITY, -7.5));
    }

    #[test]
    fn mla_bytes_wrap_and_clear_upper_bits_with_destination_alias() {
        let mut cpu = CpuState::default();
        cpu.set_q(
            0,
            u128::from_le_bytes([255, 128, 250, 0, 1, 2, 3, 4, 17, 18, 19, 20, 21, 22, 23, 24]),
        );
        cpu.set_q(
            2,
            u128::from_le_bytes([1, 1, 3, 255, 255, 1, 0, 2, 1, 1, 1, 1, 1, 1, 1, 1]),
        );
        // MLA V0.8B, V0.8B, V2.8B
        assert_eq!(cpu.vector_pair_arith(0x0e22_9400), Some(()));
        assert_eq!(
            cpu.get_q(0).to_le_bytes(),
            [254, 0, 232, 0, 0, 4, 3, 12, 0, 0, 0, 0, 0, 0, 0, 0]
        );
    }

    #[test]
    fn mla_halfwords_wrap_across_both_vector_halves() {
        let mut cpu = CpuState::default();
        cpu.set_q(3, halfwords([65535, 0, 1, 2, 3, 4, 5, 6]));
        cpu.set_q(1, halfwords([65535, 10, 1, 2, 3, 4, 5, 0x8000]));
        cpu.set_q(2, halfwords([2, 3, 4, 5, 6, 7, 8, 2]));
        // MLA V3.8H, V1.8H, V2.8H
        assert_eq!(cpu.vector_pair_arith(0x4e62_9423), Some(()));
        assert_eq!(cpu.get_q(3), halfwords([65533, 30, 5, 12, 21, 32, 45, 6]));
    }

    #[test]
    fn mls_wraps_subtraction_at_word_width() {
        let mut cpu = CpuState::default();
        cpu.set_q(4, words([1, u32::MAX, 15, 16]));
        cpu.set_q(1, words([3, 2, 20, 20]));
        // MLS V4.2S, V1.2S, V4.2S
        assert_eq!(cpu.vector_pair_arith(0x2ea4_9424), Some(()));
        assert_eq!(cpu.get_q(4), words([u32::MAX - 1, 1, 0, 0]));
    }

    #[test]
    fn pair_arithmetic_rejects_reserved_and_neighbor_encodings() {
        let mut cpu = CpuState::default();
        cpu.set_q(0, u128::MAX);
        cpu.set_q(1, u128::MAX);
        cpu.set_q(3, u128::MAX);
        for word in [
            0x2e62_d421, // Reserved FADDP .1D.
            0x4ee2_9423, // Reserved integer MLA .2D.
            0x6e22_f420, // FMAXP V0.4S, V1.4S, V2.4S.
            0x4e62_9c23, // MUL V3.8H, V1.8H, V2.8H.
            0x0ee2_bc22, // Reserved vector ADDP .1D.
            0x5eb1_b8a5, // Reserved scalar integer ADDP size.
            0x7eb0_d842, // Reserved scalar FADDP opcode neighbor.
            0x7e30_f842, // Scalar FMAXP S2, V2.2S.
            0x0e22_8400, // Non-pairwise ADD V0.8B, V0.8B, V2.8B.
        ] {
            assert_eq!(cpu.vector_pair_arith(word), None, "{word:#010x}");
        }
        assert_eq!(cpu.get_q(0), u128::MAX);
        assert_eq!(cpu.get_q(1), u128::MAX);
        assert_eq!(cpu.get_q(3), u128::MAX);
    }

    #[test]
    fn faddp_scalar_single_reads_low_pair_and_zeros_the_rest_when_aliased() {
        let mut cpu = CpuState::default();
        cpu.set_q(2, floats([2.25, 0.75, 96.0, -256.0]));
        // FADDP S2, V2.2S
        assert_eq!(cpu.vector_pair_arith(0x7e30_d842), Some(()));
        assert_eq!(cpu.get_q(2), u128::from(3.0f32.to_bits()));
    }

    #[test]
    fn faddp_scalar_double_reads_both_halves_and_zeros_the_high_half() {
        let mut cpu = CpuState::default();
        cpu.set_q(1, doubles(4.25, -0.5));
        cpu.set_q(31, u128::MAX);
        // FADDP D31, V1.2D
        assert_eq!(cpu.vector_pair_arith(0x7e70_d83f), Some(()));
        assert_eq!(cpu.get_q(31), u128::from(3.75f64.to_bits()));
    }

    #[test]
    fn addp_scalar_integer_wraps_and_zeros_the_high_half_when_aliased() {
        let mut cpu = CpuState::default();
        cpu.set_q(5, (0x20_u128 << 64) | u128::from(u64::MAX - 7));
        // ADDP D5, V5.2D
        assert_eq!(cpu.vector_pair_arith(0x5ef1_b8a5), Some(()));
        assert_eq!(cpu.get_q(5), 0x18);
    }

    #[test]
    fn addp_narrow_byte_pairs_keep_source_order_and_clear_upper_bits() {
        let mut cpu = CpuState::default();
        cpu.set_q(
            0,
            u128::from_le_bytes([255, 1, 7, 10, 250, 10, 120, 128, 1, 2, 3, 4, 5, 6, 7, 8]),
        );
        cpu.set_q(
            2,
            u128::from_le_bytes([40, 60, 255, 255, 5, 7, 0, 9, 10, 11, 12, 13, 14, 15, 16, 17]),
        );
        // ADDP V0.8B, V0.8B, V2.8B
        assert_eq!(cpu.vector_pair_arith(0x0e22_bc00), Some(()));
        assert_eq!(
            cpu.get_q(0).to_le_bytes(),
            [0, 17, 4, 248, 100, 254, 12, 9, 0, 0, 0, 0, 0, 0, 0, 0]
        );
    }

    #[test]
    fn addp_wide_halfword_and_word_pairs_wrap_at_the_correct_width() {
        let mut cpu = CpuState::default();
        cpu.set_q(1, halfwords([65535, 1, 2, 3, 4, 5, 6, 7]));
        cpu.set_q(2, halfwords([20, 40, 65534, 20, 0, 1, 0x8000, 0x8001]));
        // ADDP V1.8H, V1.8H, V2.8H
        assert_eq!(cpu.vector_pair_arith(0x4e62_bc21), Some(()));
        assert_eq!(cpu.get_q(1), halfwords([0, 5, 9, 13, 60, 18, 1, 1]));

        cpu.set_q(2, words([u32::MAX, 2, 5, 7]));
        // ADDP V0.4S, V2.4S, V2.4S
        assert_eq!(cpu.vector_pair_arith(0x4ea2_bc40), Some(()));
        assert_eq!(cpu.get_q(0), words([1, 12, 1, 12]));
    }

    #[test]
    fn addp_wide_doubleword_pairs_keep_both_results_when_m_aliases_destination() {
        let mut cpu = CpuState::default();
        cpu.set_q(1, (2u128 << 64) | u128::from(u64::MAX));
        cpu.set_q(2, (1u128 << 127) | (1u128 << 63));
        // ADDP V2.2D, V1.2D, V2.2D
        assert_eq!(cpu.vector_pair_arith(0x4ee2_bc22), Some(()));
        assert_eq!(cpu.get_q(2), 1);
    }
}
