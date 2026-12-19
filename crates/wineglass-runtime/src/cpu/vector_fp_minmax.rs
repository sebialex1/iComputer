//! Elementwise AdvSIMD floating-point minima and maxima (f32 and f64).

use super::CpuState;

impl CpuState {
    #[inline]
    pub(super) fn vector_fp_minmax(&mut self, w: u32) -> Option<()> {
        // Keep U fixed: U=1 is the distinct pairwise instruction family.
        let number = match w & 0xbf20_fc00 {
            0x0e20_c400 => true,  // FMAXNM/FMINNM.
            0x0e20_f400 => false, // FMAX/FMIN.
            _ => return None,
        };
        let wide = w & (1 << 30) != 0;
        let double = w & (1 << 22) != 0;
        if double && !wide {
            return None;
        }
        let minimum = w & (1 << 23) != 0;
        let n = self.get_q(((w >> 5) & 31) as usize);
        let m = self.get_q(((w >> 16) & 31) as usize);
        let mut result = 0u128;
        if double {
            result = u128::from(fp_minmax_bits(n as u64, m as u64, true, minimum, number))
                | (u128::from(fp_minmax_bits(
                    (n >> 64) as u64,
                    (m >> 64) as u64,
                    true,
                    minimum,
                    number,
                )) << 64);
        } else {
            for lane in 0..if wide { 4 } else { 2 } {
                let shift = 32 * lane;
                let a = (n >> shift) as u32;
                let b = (m >> shift) as u32;
                result |= u128::from(fp_minmax_bits(
                    u64::from(a),
                    u64::from(b),
                    false,
                    minimum,
                    number,
                )) << shift;
            }
        }
        self.set_q((w & 31) as usize, result);
        Some(())
    }
}

/// Select the IEEE bits using the interpreter's default Arm FP environment
/// (no flush-to-zero, alternate handling, or default-NaN mode).
#[inline]
pub(super) fn fp_minmax_bits(a: u64, b: u64, double: bool, minimum: bool, number: bool) -> u64 {
    let (infinity, quiet, sign, width) = if double {
        (0x7ff0_0000_0000_0000, 1 << 51, 1 << 63, u64::MAX)
    } else {
        (0x7f80_0000, 1 << 22, 1 << 31, u64::from(u32::MAX))
    };
    let (a, b) = (a & width, b & width);
    let is_nan = |bits| bits & !sign > infinity;
    let (nan_a, nan_b) = (is_nan(a), is_nan(b));
    if nan_a && a & quiet == 0 {
        return a | quiet;
    }
    if nan_b && b & quiet == 0 {
        return b | quiet;
    }
    if nan_a {
        return if number && !nan_b { b } else { a };
    }
    if nan_b {
        return if number { a } else { b };
    }
    // Sign-magnitude binary floats are monotone within each half once the
    // negative bits are inverted. This key also orders -0 immediately below
    // +0, unlike a host floating-point comparison.
    let key = |bits| {
        if bits & sign == 0 {
            bits | sign
        } else {
            bits ^ width
        }
    };
    let ord = key(a).cmp(&key(b));
    if (minimum && ord.is_gt()) || (!minimum && ord.is_lt()) {
        b
    } else {
        a
    }
}

#[cfg(test)]
mod tests {
    use crate::{CpuState, ExecError, GuestMemory, Machine, StubRegistry};

    fn machine_with_code(words: &[u32]) -> Machine {
        let pc = 0x1000;
        let mut memory = GuestMemory::new();
        memory.map_region(pc, words.len() as u64 * 4);
        for (i, &word) in words.iter().enumerate() {
            memory.write_u32(pc + i as u64 * 4, word).unwrap();
        }
        Machine::new(
            CpuState::new(pc, 0x2000),
            memory,
            StubRegistry::new(),
            vec![],
        )
    }

    fn singles(lanes: [u32; 4]) -> u128 {
        u128::from(lanes[0])
            | (u128::from(lanes[1]) << 32)
            | (u128::from(lanes[2]) << 64)
            | (u128::from(lanes[3]) << 96)
    }

    fn doubles(lo: u64, hi: u64) -> u128 {
        u128::from(lo) | (u128::from(hi) << 64)
    }

    #[test]
    fn exact_fmaxnm_clamps_in_place_and_clears_the_upper_half_before_packing() {
        let mut m = machine_with_code(&[
            0x2f00_e401, // MOVI D1, #0.
            0x0e21_c400, // FMAXNM V0.2S, V0.2S, V1.2S.
            0x0ea1_b800, // FCVTZS V0.2S, V0.2S.
            0x2ea5_4400, // USHL V0.2S, V0.2S, V5.2S.
        ]);
        m.cpu.set_q(
            0,
            singles([(-3.25f32).to_bits(), 82.75f32.to_bits(), u32::MAX, u32::MAX]),
        );
        m.cpu.set_q(5, singles([0, 8, 0, 0]));
        m.step().unwrap();
        m.step().unwrap();
        assert_eq!(m.cpu.get_q(0), singles([0, 82.75f32.to_bits(), 0, 0]));
        m.step().unwrap();
        m.step().unwrap();
        assert_eq!(m.cpu.get_q(0), singles([0, 0x5200, 0, 0]));
    }

    #[test]
    fn numeric_and_nan_propagating_variants_disagree_on_single_quiet_nan() {
        const QNAN_A: u32 = 0x7fc0_0001;
        const QNAN_B: u32 = 0x7fc0_0002;
        const SNAN: u32 = 0xff80_0043;
        const QUIETED: u32 = 0xffc0_0043;
        let a = singles([QNAN_A, 7f32.to_bits(), QNAN_A, QNAN_B]);
        let b = singles([4f32.to_bits(), QNAN_B, QNAN_B, SNAN]);
        for (word, expected) in [
            (
                0x4ea2_c420,
                singles([4f32.to_bits(), 7f32.to_bits(), QNAN_A, QUIETED]),
            ), // FMINNM.
            (0x4e22_f420, singles([QNAN_A, QNAN_B, QNAN_A, QUIETED])), // FMAX.
        ] {
            let mut m = machine_with_code(&[word]);
            m.cpu.set_q(1, a);
            m.cpu.set_q(2, b);
            m.step().unwrap();
            assert_eq!(m.cpu.get_q(0), expected);
        }
    }

    #[test]
    fn double_forms_choose_signed_zero_and_read_an_aliased_second_source() {
        let mut m = machine_with_code(&[
            0x4e62_c422, // FMAXNM V2.2D, V1.2D, V2.2D.
            0x4ee2_f422, // FMIN V2.2D, V1.2D, V2.2D.
        ]);
        let nz = (-0.0f64).to_bits();
        m.cpu.set_q(1, doubles(nz, f64::NEG_INFINITY.to_bits()));
        m.cpu.set_q(2, doubles(0, (-2f64).to_bits()));
        m.step().unwrap();
        assert_eq!(m.cpu.get_q(2), doubles(0, (-2f64).to_bits()));
        m.step().unwrap();
        assert_eq!(m.cpu.get_q(2), doubles(nz, f64::NEG_INFINITY.to_bits()));
    }

    #[test]
    fn reserved_or_different_vector_minmax_forms_do_not_write() {
        for word in [
            0x0e62_c420, // reserved .1D
            0x2e22_c420, // FMAXNMP (pairwise, not elementwise)
            0x4e42_0420, // FMAXNM .8H, requires half precision
        ] {
            let mut m = machine_with_code(&[word]);
            m.cpu.set_q(0, u128::MAX);
            assert!(
                matches!(m.step(), Err(ExecError::UnsupportedInstruction { word: w, .. }) if w == word),
                "word {word:#010x}"
            );
            assert_eq!(m.cpu.get_q(0), u128::MAX);
        }
    }
}
