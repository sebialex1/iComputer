//! AdvSIMD wrapping variable shifts. Rounded and saturating encodings are
//! intentionally separate instructions and are not recognized here.
use super::CpuState;

impl CpuState {
    #[inline]
    pub(super) fn vector_shift(&mut self, w: u32) -> Option<()> {
        if w & 0x9f20_fc00 != 0x0e20_4400 {
            return None;
        }
        let q = (w >> 30) & 1;
        let size = (w >> 22) & 3;
        if size == 3 && q == 0 {
            return None;
        }
        let arithmetic = w & (1 << 29) == 0;
        let bits = 8 << size;
        let width = 64 << q;
        let mask = (1u128 << bits) - 1;
        let sign_bit = 1u128 << (bits - 1);
        let source = self.get_q(((w >> 5) & 31) as usize);
        let shifts = self.get_q(((w >> 16) & 31) as usize);
        let mut result = 0u128;
        for offset in (0..width).step_by(bits) {
            let lane = (source >> offset) & mask;
            let amount = (shifts >> offset) as u8 as i8;
            let magnitude = usize::from(amount.unsigned_abs());
            let sign_fill = arithmetic && lane & sign_bit != 0;
            let shifted = if amount >= 0 {
                if magnitude >= bits {
                    0
                } else {
                    lane << magnitude
                }
            } else if magnitude >= bits {
                if sign_fill {
                    mask
                } else {
                    0
                }
            } else if sign_fill {
                // Add leading element-sign bits without shifting by host-word width.
                (lane >> magnitude) | (mask ^ (mask >> magnitude))
            } else {
                lane >> magnitude
            };
            result |= (shifted & mask) << offset;
        }
        self.set_q((w & 31) as usize, result);
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_guest_ushl_reads_signed_low_shift_bytes_and_clears_q0_upper_bits() {
        let mut cpu = CpuState::default();
        cpu.set_q(21, 0xffff_ffff_ffff_ffff_ffff_ffff_8000_0000);
        cpu.set_q(3, 0x0000_0000_0000_0000_1111_1120_7f00_00ff);
        // USHL V21.2S, V21.2S, V3.2S: logical right by 1; left by 32.
        assert_eq!(cpu.vector_shift(0x2ea3_46b5), Some(()));
        assert_eq!(cpu.get_q(21), 0x4000_0000);
    }

    fn half(lanes: [u16; 8]) -> u128 {
        lanes
            .into_iter()
            .enumerate()
            .fold(0, |acc, (i, n)| acc | (u128::from(n) << (16 * i)))
    }

    #[test]
    fn sshl_sign_extends_only_on_right_shift_and_snapshots_the_aliased_shift_vector() {
        let mut cpu = CpuState::default();
        cpu.set_q(
            0,
            half([
                0x8000, 0x8000, 0x7fff, 0xffff, 0x8001, 0x1234, 0x7fff, 0xffff,
            ]),
        );
        cpu.set_q(
            1,
            half([
                0xaaff, 0xaaef, 0xbaff, 0xbb10, 0xbb01, 0xbb00, 0xbb80, 0xbb80,
            ]),
        );
        // SSHL V1.8H, V0.8H, V1.8H.
        assert_eq!(cpu.vector_shift(0x4e61_4401), Some(()));
        assert_eq!(
            cpu.get_q(1),
            half([0xc000, 0xffff, 0x3fff, 0, 2, 0x1234, 0, 0xffff])
        );
    }

    #[test]
    fn byte_and_doubleword_lane_widths_do_not_wrap_oversized_shift_counts() {
        let mut cpu = CpuState::default();
        cpu.set_q(0, u128::MAX);
        cpu.set_q(
            3,
            u128::from_le_bytes([7, 8, 0xff, 0xf8, 0, 0x80, 127, 1, 0, 0, 0, 0, 0, 0, 0, 0]),
        );
        // USHL V1.8B, V0.8B, V3.8B.
        assert_eq!(cpu.vector_shift(0x2e23_4401), Some(()));
        assert_eq!(
            cpu.get_q(1).to_le_bytes(),
            [0x80, 0, 0x7f, 0, 0xff, 0, 0, 0xfe, 0, 0, 0, 0, 0, 0, 0, 0]
        );

        cpu.set_q(21, u128::MAX);
        cpu.set_q(20, 0x0000_0000_0000_0040_0000_0000_0000_00c0);
        // SSHL V21.2D, V21.2D, V20.2D: arithmetic right by 64; left by 64.
        assert_eq!(cpu.vector_shift(0x4ef4_46b5), Some(()));
        assert_eq!(cpu.get_q(21), u128::from(u64::MAX));
    }

    #[test]
    fn reserved_q0_1d_and_other_shift_groups_are_not_decoded() {
        let mut cpu = CpuState::default();
        cpu.set_q(21, u128::MAX);
        assert_eq!(cpu.vector_shift(0x2ee3_46b5), None); // Unallocated .1D vector.
        assert_eq!(cpu.vector_shift(0x6ee3_4eb5), None); // UQSHL, saturating.
        assert_eq!(cpu.vector_shift(0x6f70_0442), None); // USHR immediate.
        assert_eq!(cpu.get_q(21), u128::MAX);
    }
}
