//! AdvSIMD signed and unsigned elementwise integer minima and maxima.
use super::CpuState;

impl CpuState {
    #[inline]
    pub(super) fn vector_minmax(&mut self, w: u32) -> Option<()> {
        // U selects unsigned ordering. Bit 11 selects min instead of max.
        if w & 0x9f20_f400 != 0x0e20_6400 {
            return None;
        }
        let size = (w >> 22) & 3;
        if size == 3 {
            return None;
        }
        let bits = 8 << size;
        let width = 64 << ((w >> 30) & 1);
        let mask = (1u128 << bits) - 1;
        let minimum = w & (1 << 11) != 0;
        // Flipping the element sign bit maps signed to unsigned order; write
        // original bits, not the biased comparison key.
        let bias = if w & (1 << 29) == 0 {
            1u128 << (bits - 1)
        } else {
            0
        };
        let n = self.get_q(((w >> 5) & 31) as usize);
        let m = self.get_q(((w >> 16) & 31) as usize);
        let mut result = 0u128;
        for shift in (0..width).step_by(bits) {
            let lhs = (n >> shift) & mask;
            let rhs = (m >> shift) & mask;
            let order = (lhs ^ bias).cmp(&(rhs ^ bias));
            let lane = if (minimum && order.is_gt()) || (!minimum && order.is_lt()) {
                rhs
            } else {
                lhs
            };
            result |= lane << shift;
        }
        self.set_q((w & 31) as usize, result);
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_guest_min_then_max_clamps_two_signed_lanes_and_clears_the_upper_half() {
        let mut cpu = CpuState::default();
        cpu.set_q(0, 0xffff_ffff_ffff_ffff_0000_2710_ffff_fffc);
        cpu.set_q(1, 0x0000_0000_0000_0000_0000_270f_0000_270f);
        assert_eq!(cpu.vector_minmax(0x0ea1_6c00), Some(())); // SMIN V0.2S, V0.2S, V1.2S.
        assert_eq!(cpu.get_q(0), 0x0000_270f_ffff_fffc);
        cpu.set_q(1, 0);
        assert_eq!(cpu.vector_minmax(0x0ea1_6400), Some(())); // SMAX V0.2S, V0.2S, V1.2S.
        assert_eq!(cpu.get_q(0), 0x0000_270f_0000_0000);
    }

    #[test]
    fn signed_halfword_max_selects_elements_with_destination_equals_second_source() {
        let mut cpu = CpuState::default();
        cpu.set_q(1, 0x8000_ffff_7fff_0001_ffff_8000_7fff_0001);
        cpu.set_q(2, 0x8001_0001_7ffe_0001_0000_ffff_8000_0002);
        // SMAX V2.8H, V1.8H, V2.8H.
        assert_eq!(cpu.vector_minmax(0x4e62_6422), Some(()));
        assert_eq!(cpu.get_q(2), 0x8001_0001_7fff_0001_0000_ffff_7fff_0002);
    }

    #[test]
    fn unsigned_word_max_and_byte_min_do_not_treat_high_bits_as_negative() {
        let mut cpu = CpuState::default();
        cpu.set_q(0, 0x1111_1111_2222_2222_7fff_ffff_8000_0000);
        cpu.set_q(10, 0x0000_0000_0000_0000_8000_0000_7fff_ffff);
        // UMAX V0.2S, V0.2S, V10.2S.
        assert_eq!(cpu.vector_minmax(0x2eaa_6400), Some(()));
        assert_eq!(cpu.get_q(0), 0x8000_0000_8000_0000);
        cpu.set_q(1, u128::from_le_bytes([0x80; 16]));
        cpu.set_q(
            2,
            u128::from_le_bytes([
                0x7f, 0x81, 0xff, 0, 1, 2, 3, 4, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
            ]),
        );
        // UMIN V0.16B, V1.16B, V2.16B.
        assert_eq!(cpu.vector_minmax(0x6e22_6c20), Some(()));
        assert_eq!(
            cpu.get_q(0).to_le_bytes(),
            [0x7f, 0x80, 0x80, 0, 1, 2, 3, 4, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80]
        );
    }

    #[test]
    fn reserved_doubleword_max_min_and_other_groups_do_not_match() {
        let mut cpu = CpuState::default();
        cpu.set_q(0, u128::MAX);
        assert_eq!(cpu.vector_minmax(0x4ee1_6c00), None); // Unallocated signed doubleword.
        assert_eq!(cpu.vector_minmax(0x6ee1_6400), None); // Unallocated unsigned doubleword.
        assert_eq!(cpu.vector_minmax(0x2e70_a800), None); // UMAXV, a separate reduction.
        assert_eq!(cpu.vector_minmax(0x4eeb_3400), None); // CMGT, separate compare.
        assert_eq!(cpu.get_q(0), u128::MAX);
    }
}
