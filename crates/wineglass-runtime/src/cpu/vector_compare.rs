//! AdvSIMD unsigned comparisons with per-element integer predicates.
use super::CpuState;

impl CpuState {
    #[inline]
    pub(super) fn vector_compare(&mut self, w: u32) -> Option<()> {
        let strict = match w & 0xbf20_fc00 {
            0x2e20_3400 => true,  // CMHI: unsigned higher.
            0x2e20_3c00 => false, // CMHS: unsigned higher or same.
            _ => return None,
        };
        let q = (w >> 30) & 1;
        let size = (w >> 22) & 3;
        if size == 3 && q == 0 {
            return None;
        }
        let bits = 8 << size;
        let width = 64 << q;
        let mask = (1u128 << bits) - 1;
        let n = self.get_q(((w >> 5) & 31) as usize);
        let m = self.get_q(((w >> 16) & 31) as usize);
        let mut result = 0u128;
        for shift in (0..width).step_by(bits) {
            let lhs = (n >> shift) & mask;
            let rhs = (m >> shift) & mask;
            if lhs > rhs || (!strict && lhs == rhs) {
                result |= mask << shift;
            }
        }
        self.set_q((w & 31) as usize, result);
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_guest_cmhs_uses_unsigned_doubles_and_handles_destination_alias() {
        let mut cpu = CpuState::default();
        let sign_bit = 1u128 << 63;
        cpu.set_q(1, sign_bit | ((sign_bit - 1) << 64));
        cpu.set_q(5, sign_bit | (sign_bit << 64));
        // CMHS V5.2D, V1.2D, V5.2D: unsigned equality true in the low lane,
        // and 0x7fff... < 0x8000... false in the high lane.
        assert_eq!(cpu.vector_compare(0x6ee5_3c25), Some(()));
        assert_eq!(cpu.get_q(5), u128::from(u64::MAX));
    }

    #[test]
    fn cmhi_is_strict_and_q_zero_clears_the_upper_half() {
        let mut cpu = CpuState::default();
        cpu.set_q(8, 0x8000_0000_ffff_ffff_8000_0000_0000_0002);
        cpu.set_q(9, 0x8000_0000_ffff_ffff_7fff_ffff_0000_0002);
        cpu.set_q(1, u128::MAX);
        // CMHI V1.2S, V8.2S, V9.2S: low equal; upper unsigned high.
        assert_eq!(cpu.vector_compare(0x2ea9_3501), Some(()));
        assert_eq!(cpu.get_q(1), 0x0000_0000_0000_0000_ffff_ffff_0000_0000);

        cpu.set_q(0, 0x8000_0000_0000_0000_0000_0000_0000_0001);
        cpu.set_q(5, 0x7fff_ffff_ffff_ffff_0000_0000_0000_0001);
        assert_eq!(cpu.vector_compare(0x6ee5_3407), Some(())); // CMHI V7.2D, V0.2D, V5.2D.
        assert_eq!(cpu.get_q(7), u128::from(u64::MAX) << 64);
    }

    #[test]
    fn byte_and_halfword_compares_emit_full_lane_masks() {
        let mut cpu = CpuState::default();
        cpu.set_q(
            1,
            u128::from_le_bytes([
                0, 1, 0x80, 0xff, 5, 6, 8, 8, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
            ]),
        );
        cpu.set_q(
            2,
            u128::from_le_bytes([1, 1, 0x7f, 0xff, 6, 5, 7, 9, 0, 0, 0, 0, 0, 0, 0, 0]),
        );
        assert_eq!(cpu.vector_compare(0x2e22_3c20), Some(())); // CMHS V0.8B, V1.8B, V2.8B.
        assert_eq!(
            cpu.get_q(0).to_le_bytes(),
            [0, 255, 255, 255, 0, 255, 255, 0, 0, 0, 0, 0, 0, 0, 0, 0]
        );

        cpu.set_q(1, 0x8000_0001_ffff_0000_0000_8000_0002_0003);
        cpu.set_q(2, 0x7fff_0001_fffe_0000_0001_8000_0003_0002);
        assert_eq!(cpu.vector_compare(0x6e62_3420), Some(())); // CMHI V0.8H, V1.8H, V2.8H.
        assert_eq!(cpu.get_q(0), 0xffff_0000_ffff_0000_0000_0000_0000_ffff);
    }

    #[test]
    fn unallocated_vector_1d_and_separate_scalar_or_signed_forms_do_not_match() {
        let mut cpu = CpuState::default();
        cpu.set_q(5, u128::MAX);
        assert_eq!(cpu.vector_compare(0x2ee5_3c25), None); // Unallocated CMHS Q=0, size=3.
        assert_eq!(cpu.vector_compare(0x2ee5_3425), None); // Unallocated CMHI Q=0, size=3.
        assert_eq!(cpu.vector_compare(0x7ee5_3c25), None); // CMHS D5, D1, D5 (separate scalar).
        assert_eq!(cpu.vector_compare(0x4ee5_3c25), None); // Signed CMGE V5.2D, V1.2D, V5.2D.
        assert_eq!(cpu.get_q(5), u128::MAX);
    }
}
