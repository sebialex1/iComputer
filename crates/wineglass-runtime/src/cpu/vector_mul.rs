//! AArch64 vector integer multiplication and double-precision arithmetic.
use super::CpuState;

impl CpuState {
    #[inline]
    pub(super) fn vector_mul(&mut self, word: u32) -> Option<()> {
        let rd = (word & 31) as usize;
        let rn = ((word >> 5) & 31) as usize;
        let rm = ((word >> 16) & 31) as usize;

        // Three-register .2D forms: Q=1, with independently paired lanes.
        let op = word & 0xffe0_fc00;
        if matches!(op, 0x6e60_dc00 | 0x6e60_fc00 | 0x4e60_cc00 | 0x4ee0_cc00) {
            let n = self.get_q(rn);
            let d = self.get_q(rd);
            let m = self.get_q(rm);
            let mut result = 0;
            for shift in [0, 64] {
                let x = f64::from_bits((n >> shift) as u64);
                let y = f64::from_bits((m >> shift) as u64);
                let old = f64::from_bits((d >> shift) as u64);
                let value = match op {
                    0x6e60_dc00 => multiply_double(x, y, false), // FMUL
                    0x6e60_fc00 => divide_double(x, y),          // FDIV
                    0x4e60_cc00 => x.mul_add(y, old),            // FMLA
                    _ => (-x).mul_add(y, old),                   // FMLS
                };
                result |= u128::from(value.to_bits()) << shift;
            }
            self.set_q(rd, result);
            return Some(());
        }

        // Indexed .2D forms require Q=1 and sz:L=10. H selects the
        // coefficient lane; M is part of the full five-bit register index.
        let op = word & 0xffe0_f400;
        if matches!(op, 0x4fc0_1000 | 0x4fc0_5000 | 0x4fc0_9000 | 0x6fc0_9000) {
            let n = self.get_q(rn);
            let d = self.get_q(rd);
            let m = self.get_q(rm);
            let lane = (word >> 11) & 1;
            let coefficient = f64::from_bits((m >> (64 * lane)) as u64);
            let mut result = 0;
            for shift in [0, 64] {
                let x = f64::from_bits((n >> shift) as u64);
                let old = f64::from_bits((d >> shift) as u64);
                let value = match op {
                    0x4fc0_1000 => x.mul_add(coefficient, old),    // FMLA
                    0x4fc0_5000 => (-x).mul_add(coefficient, old), // FMLS
                    _ => multiply_double(x, coefficient, op == 0x6fc0_9000),
                };
                result |= u128::from(value.to_bits()) << shift;
            }
            self.set_q(rd, result);
            return Some(());
        }

        // Integer vector MUL retains only the low element-width product bits.
        if word & 0xbf20_fc00 != 0x0e20_9c00 {
            return None;
        }
        let size = (word >> 22) & 3;
        if size == 3 {
            return None;
        }
        let width = 64 << ((word >> 30) & 1);
        let bits = 8 << size;
        let mask = (1u128 << bits) - 1;
        let n = self.get_q(rn);
        let m = self.get_q(rm);
        let mut result = 0;
        for lane in 0..width / bits {
            let shift = lane * bits;
            let product = ((n >> shift) & mask) * ((m >> shift) & mask);
            result |= (product & mask) << shift;
        }
        self.set_q(rd, result);
        Some(())
    }
}

// Default FP mode: signaling NaNs take precedence over quiet NaNs, then
// operand order. Preserve the selected sign and payload when quieting it.
fn binary_nan(a: f64, b: f64) -> Option<f64> {
    const QUIET: u64 = 1 << 51;
    if !a.is_nan() && !b.is_nan() {
        return None;
    }
    let a_signaling = a.is_nan() && a.to_bits() & QUIET == 0;
    let b_signaling = b.is_nan() && b.to_bits() & QUIET == 0;
    let nan = if a_signaling || (a.is_nan() && !b_signaling) {
        a
    } else {
        b
    };
    Some(f64::from_bits(nan.to_bits() | QUIET))
}

fn multiply_double(a: f64, b: f64, extended: bool) -> f64 {
    if let Some(nan) = binary_nan(a, b) {
        return nan;
    }
    if (a == 0.0 && b.is_infinite()) || (b == 0.0 && a.is_infinite()) {
        if extended {
            let sign = (a.to_bits() ^ b.to_bits()) & (1 << 63);
            return f64::from_bits(2.0f64.to_bits() | sign);
        }
        return f64::from_bits(0x7ff8_0000_0000_0000);
    }
    a * b
}

fn divide_double(a: f64, b: f64) -> f64 {
    if let Some(nan) = binary_nan(a, b) {
        return nan;
    }
    if (a == 0.0 && b == 0.0) || (a.is_infinite() && b.is_infinite()) {
        return f64::from_bits(0x7ff8_0000_0000_0000);
    }
    a / b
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

    fn doubles(lo: f64, hi: f64) -> u128 {
        u128::from(lo.to_bits()) | (u128::from(hi.to_bits()) << 64)
    }

    #[test]
    fn mul_byte_lanes_wrap_and_clear_the_upper_half_with_aliasing() {
        let mut cpu = CpuState::default();
        cpu.set_q(
            0,
            u128::from_le_bytes([255, 128, 250, 0, 1, 2, 3, 4, 17, 18, 19, 20, 21, 22, 23, 24]),
        );
        cpu.set_q(
            2,
            u128::from_le_bytes([2, 3, 3, 255, 255, 129, 0, 2, 1, 1, 1, 1, 1, 1, 1, 1]),
        );
        // MUL V0.8B, V0.8B, V2.8B
        assert_eq!(cpu.vector_mul(0x0e22_9c00), Some(()));
        assert_eq!(
            cpu.get_q(0).to_le_bytes(),
            [254, 128, 238, 0, 255, 2, 0, 8, 0, 0, 0, 0, 0, 0, 0, 0]
        );
    }

    #[test]
    fn mul_halfword_lanes_wrap_in_both_halves() {
        let mut cpu = CpuState::default();
        cpu.set_q(1, halfwords([65535, 10, 1, 2, 3, 4, 5, 0x8000]));
        cpu.set_q(2, halfwords([2, 3, 4, 5, 6, 7, 8, 2]));
        // MUL V3.8H, V1.8H, V2.8H
        assert_eq!(cpu.vector_mul(0x4e62_9c23), Some(()));
        assert_eq!(cpu.get_q(3), halfwords([65534, 30, 4, 10, 18, 28, 40, 0]));
    }

    #[test]
    fn mul_word_lanes_discard_high_product_bits_with_aliasing() {
        let mut cpu = CpuState::default();
        cpu.set_q(1, words([u32::MAX, 0x8000_0000, 13, 16]));
        cpu.set_q(2, words([u32::MAX, 2, 3, 4]));
        // MUL V2.4S, V1.4S, V2.4S
        assert_eq!(cpu.vector_mul(0x4ea2_9c22), Some(()));
        assert_eq!(cpu.get_q(2), words([1, 0, 39, 64]));
    }

    #[test]
    fn fmla_double_first_index_is_fused_and_preserves_both_destination_lanes() {
        let mut cpu = CpuState::default();
        let eps = 2.0f64.powi(-27);
        cpu.set_q(0, doubles(1.0 + eps, -2.0));
        cpu.set_q(1, doubles(-1.0, 1.0));
        cpu.set_q(2, doubles(1.0 - eps, 99.0));
        // FMLA V1.2D, V0.2D, V2.D[0]
        assert_eq!(cpu.vector_mul(0x4fc2_1001), Some(()));
        assert_eq!(cpu.get_q(1), doubles(-eps * eps, -1.0 + 2.0 * eps));
    }

    #[test]
    fn fmla_double_second_index_uses_high_register_with_destination_alias() {
        let mut cpu = CpuState::default();
        cpu.set_q(2, doubles(80.0, 70.0));
        cpu.set_q(3, doubles(2.0, -4.0));
        cpu.set_q(18, doubles(7.0, -3.0));
        // FMLA V18.2D, V3.2D, V18.D[1]
        assert_eq!(cpu.vector_mul(0x4fd2_1872), Some(()));
        assert_eq!(cpu.get_q(18), doubles(1.0, 9.0));
    }

    #[test]
    fn indexed_double_fmul_actual_word_uses_the_aliased_lower_coefficient() {
        let mut cpu = CpuState::default();
        cpu.set_q(1, doubles(-2.0, 100.0));
        cpu.set_q(3, doubles(1.5, -0.0));
        // FMUL V1.2D, V3.2D, V1.D[0].
        assert_eq!(cpu.vector_mul(0x4fc1_9061), Some(()));
        assert_eq!(cpu.get_q(1), doubles(-3.0, 0.0));
    }

    #[test]
    fn indexed_double_fmul_uses_upper_lane_of_high_register_number() {
        let mut cpu = CpuState::default();
        cpu.set_q(1, doubles(2.0, -4.0));
        cpu.set_q(18, doubles(100.0, -3.0));
        // FMUL V1.2D, V1.2D, V18.D[1].
        assert_eq!(cpu.vector_mul(0x4fd2_9821), Some(()));
        assert_eq!(cpu.get_q(1), doubles(-6.0, 12.0));
    }

    #[test]
    fn indexed_double_fmls_subtracts_with_one_rounding() {
        let mut cpu = CpuState::default();
        let eps = 2.0f64.powi(-27);
        cpu.set_q(0, doubles(1.0 + eps, -2.0));
        cpu.set_q(1, doubles(1.0, 2.0));
        cpu.set_q(2, doubles(99.0, 1.0 - eps));
        // FMLS V1.2D, V0.2D, V2.D[1].
        assert_eq!(cpu.vector_mul(0x4fc2_5801), Some(()));
        assert_eq!(cpu.get_q(1), doubles(eps * eps, 4.0 - 2.0 * eps));
    }

    #[test]
    fn indexed_double_fmulx_distinguishes_zero_times_infinity_from_fmul() {
        let mut cpu = CpuState::default();
        cpu.set_q(2, doubles(99.0, -0.0));
        cpu.set_q(3, doubles(f64::NEG_INFINITY, f64::INFINITY));
        // FMULX V1.2D, V3.2D, V2.D[1] produces signed 2.0 for inf * zero.
        assert_eq!(cpu.vector_mul(0x6fc2_9861), Some(()));
        assert_eq!(cpu.get_q(1), doubles(2.0, -2.0));
        // FMUL V1.2D, V3.2D, V2.D[1] instead produces default quiet NaNs.
        assert_eq!(cpu.vector_mul(0x4fc2_9861), Some(()));
        assert_eq!(cpu.get_q(1), 0x7ff8_0000_0000_0000_7ff8_0000_0000_0000);
    }

    #[test]
    fn indexed_double_fmul_quiets_nan_preserving_sign_and_payload() {
        let mut cpu = CpuState::default();
        cpu.set_q(2, doubles(f64::from_bits(0xfff0_0000_0000_1234), 0.0));
        cpu.set_q(3, doubles(f64::from_bits(0x7ff8_0000_0000_5678), 1.0));
        assert_eq!(cpu.vector_mul(0x4fc2_9061), Some(()));
        assert_eq!(cpu.get_q(1), 0xfff8_0000_0000_1234_fff8_0000_0000_1234);
    }

    #[test]
    fn register_double_fmul_actual_word_preserves_signed_zero_with_an_alias() {
        let mut cpu = CpuState::default();
        cpu.set_q(1, doubles(2.0, -0.0));
        cpu.set_q(4, doubles(-3.0, 5.0));
        // FMUL V1.2D, V1.2D, V4.2D.
        assert_eq!(cpu.vector_mul(0x6e64_dc21), Some(()));
        assert_eq!(cpu.get_q(1), doubles(-6.0, -0.0));
    }

    #[test]
    fn register_double_fdiv_uses_paired_lanes_and_preserves_signed_zero() {
        let mut cpu = CpuState::default();
        cpu.set_q(1, doubles(6.0, -0.0));
        cpu.set_q(4, doubles(-0.0, 2.0));
        // FDIV V1.2D, V1.2D, V4.2D.
        assert_eq!(cpu.vector_mul(0x6e64_fc21), Some(()));
        assert_eq!(cpu.get_q(1), doubles(f64::NEG_INFINITY, -0.0));

        cpu.set_q(1, doubles(0.0, f64::INFINITY));
        cpu.set_q(4, doubles(-0.0, f64::NEG_INFINITY));
        assert_eq!(cpu.vector_mul(0x6e64_fc21), Some(()));
        assert_eq!(cpu.get_q(1), 0x7ff8_0000_0000_0000_7ff8_0000_0000_0000);
    }

    #[test]
    fn register_double_fmla_and_fmls_are_fused_and_use_the_destination_addend() {
        let mut cpu = CpuState::default();
        let eps = 2.0f64.powi(-27);
        cpu.set_q(0, doubles(1.0 + eps, -2.0));
        cpu.set_q(4, doubles(1.0 - eps, -3.0));
        cpu.set_q(1, doubles(-1.0, 1.0));
        // FMLA V1.2D, V0.2D, V4.2D.
        assert_eq!(cpu.vector_mul(0x4e64_cc01), Some(()));
        assert_eq!(cpu.get_q(1), doubles(-eps * eps, 7.0));

        cpu.set_q(1, doubles(1.0, -1.0));
        // FMLS V1.2D, V0.2D, V4.2D.
        assert_eq!(cpu.vector_mul(0x4ee4_cc01), Some(()));
        assert_eq!(cpu.get_q(1), doubles(eps * eps, -7.0));
    }

    #[test]
    fn register_double_mul_family_declines_q_zero_and_leaves_single_precision_for_its_decoder() {
        let mut cpu = CpuState::default();
        cpu.set_q(1, u128::MAX);
        for w in [
            0x2e64_dc21, // Q=0 double FMUL is reserved.
            0x2e64_fc21, // Q=0 double FDIV is reserved.
            0x0e64_cc21, // Q=0 double FMLA is reserved.
            0x0ee4_cc21, // Q=0 double FMLS is reserved.
            0x6e24_dc21, // Ordinary single-precision FMUL.
        ] {
            assert_eq!(cpu.vector_mul(w), None, "{w:#010x}");
            assert_eq!(cpu.get_q(1), u128::MAX);
        }
    }

    #[test]
    fn vector_mul_leaves_reserved_and_neighbor_encodings_untouched() {
        let mut cpu = CpuState::default();
        cpu.set_q(1, u128::MAX);
        cpu.set_q(2, u128::MAX);
        cpu.set_q(3, u128::MAX);
        for word in [
            0x4ee2_9c22, // Reserved integer MUL .2D.
            0x4e62_9423, // MLA V3.8H, V1.8H, V2.8H.
            0x0fc2_1001, // Reserved indexed double-precision FMLA with Q=0.
            0x4fe2_1001, // Reserved indexed double-precision FMLA with L=1.
            0x4f82_1001, // Single-precision FMLA, handled by existing decoder.
            0x0fc2_9001, // Reserved indexed double-precision FMUL with Q=0.
            0x6fe2_9001, // Reserved indexed double-precision FMULX with L=1.
        ] {
            assert_eq!(cpu.vector_mul(word), None, "{word:#010x}");
        }
        assert_eq!(cpu.get_q(1), u128::MAX);
        assert_eq!(cpu.get_q(2), u128::MAX);
        assert_eq!(cpu.get_q(3), u128::MAX);
    }
}
