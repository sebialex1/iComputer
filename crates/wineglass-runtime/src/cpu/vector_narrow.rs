//! AdvSIMD integer extract- and right-shift-narrow operations.

use super::CpuState;

impl CpuState {
    pub(super) fn vector_narrow(&mut self, w: u32) -> Option<()> {
        let (dst_bits, shift, rounding) = if w & 0xbf3f_fc00 == 0x0e21_2800 {
            let size = (w >> 22) & 3;
            if size == 3 {
                return None;
            }
            (8 << size, 0, 0)
        } else {
            let round = match w & 0xbf80_fc00 {
                0x0f00_8400 => false, // SHRN/SHRN2.
                0x0f00_8c00 => true,  // RSHRN/RSHRN2.
                _ => return None,
            };
            let encoded = (w >> 16) & 0x7f; // immh:immb
                                            // immh == 0 is another decoder group; immh<3> == 1 would
                                            // require 128-bit source lanes and is unallocated for these ops.
            if !(8..64).contains(&encoded) {
                return None;
            }
            let dst_bits = 1u32 << encoded.ilog2();
            let shift = 2 * dst_bits - encoded;
            (
                dst_bits,
                shift,
                if round { 1u128 << (shift - 1) } else { 0 },
            )
        };
        let src_bits = dst_bits * 2;
        let dst_mask = (1u128 << dst_bits) - 1;
        let src_mask = (1u128 << src_bits) - 1;
        let rn = ((w >> 5) & 31) as usize;
        let rd = (w & 31) as usize;
        let src = self.get_q(rn);
        let mut narrowed = 0;
        for i in 0..(64 / dst_bits) {
            let wide = (src >> (i * src_bits)) & src_mask;
            let lane = ((wide + rounding) >> shift) & dst_mask;
            narrowed |= lane << (i * dst_bits);
        }
        // The *2 forms preserve the original low half, including with Rd == Rn.
        let result = if w & (1 << 30) != 0 {
            (narrowed << 64) | u128::from(self.get_q(rd) as u64)
        } else {
            narrowed
        };
        self.set_q(rd, result);
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vector_narrow_reports_observed_xtn_and_clears_the_destination_upper_half() {
        let mut cpu = CpuState::default();
        cpu.set_q(0, 0x7fff_ab42_ffff_0000_0001_ffff_8000_0001);
        cpu.set_q(3, u128::MAX);
        assert_eq!(cpu.vector_narrow(0x0e61_2803), Some(())); // XTN V3.4H, V0.4S
        assert_eq!(cpu.get_q(3), 0xab42_0000_ffff_0001);
    }

    #[test]
    fn vector_narrow_xtn2_preserves_low_half_with_source_destination_alias() {
        let mut cpu = CpuState::default();
        cpu.set_q(1, 0xffff_1200_8002_00ff_0080_ffff_7ffe_8401);
        assert_eq!(cpu.vector_narrow(0x4e21_2821), Some(())); // XTN2 V1.16B, V1.8H
        assert_eq!(cpu.get_q(1), 0xff00_02ff_80ff_fe01_0080_ffff_7ffe_8401);
    }

    #[test]
    fn vector_narrow_xtn_retains_low_words_of_both_doubleword_lanes() {
        let mut cpu = CpuState::default();
        cpu.set_q(2, 0x9876_5432_80ff_1122_ffff_ffff_0000_0033);
        assert_eq!(cpu.vector_narrow(0x0ea1_2843), Some(())); // XTN V3.2S, V2.2D
        assert_eq!(cpu.get_q(3), 0x80ff_1122_0000_0033);
    }

    #[test]
    fn exact_audio_shrn_pairs_pack_eight_words_without_clobbering_either_half() {
        use crate::{GuestMemory, Machine, StubRegistry};
        let words = [
            0x0f3e_8400, // SHRN V0.2S,V0.2D,#2
            0x4f3e_8420, // SHRN2 V0.4S,V1.2D,#2
            0x0f3e_8441, // SHRN V1.2S,V2.2D,#2
            0x4f3e_8461, // SHRN2 V1.4S,V3.2D,#2
        ];
        let pc = 0x1000;
        let mut mem = GuestMemory::new();
        mem.map_region(pc, 4 * words.len() as u64);
        for (i, &word) in words.iter().enumerate() {
            mem.write_u32(pc + i as u64 * 4, word).unwrap();
        }
        let mut m = Machine::new(CpuState::new(pc, 0), mem, StubRegistry::new(), vec![]);
        m.cpu.set_q(0, 0xffff_ffff_ffff_fffc_0000_0004_0000_0004);
        m.cpu.set_q(1, 0x0000_0001_0000_000a_0000_0003_ffff_fffc);
        m.cpu.set_q(2, 0x0000_0000_ffff_fffe_1234_5678_89ab_cdef);
        m.cpu.set_q(3, 0x8000_0000_0000_0000_0000_0002_0000_0002);
        m.step().unwrap();
        assert_eq!(m.cpu.get_q(0), 0xffff_ffff_0000_0001);
        for _ in 0..3 {
            m.step().unwrap();
        }
        assert_eq!(m.cpu.get_q(0), 0x4000_0002_ffff_ffff_ffff_ffff_0000_0001);
        assert_eq!(m.cpu.get_q(1), 0x0000_0000_8000_0000_3fff_ffff_226a_f37b);
    }

    #[test]
    fn shrn_decodes_the_largest_and_smallest_shifts_at_other_lane_sizes() {
        let mut cpu = CpuState::default();
        cpu.set_q(1, 0xffcb_8000_7fef_0011_66ff_80ff_aacc_1234);
        assert_eq!(cpu.vector_narrow(0x0f08_8420), Some(())); // SHRN V0.8B,V1.8H,#8
        assert_eq!(cpu.get_q(0), 0xff80_7f00_6680_aa12);
        cpu.set_q(2, 0x0000_0003_8000_0002_ffff_fffd_0001_ffff);
        assert_eq!(cpu.vector_narrow(0x0f1f_8442), Some(())); // SHRN V2.4H,V2.4S,#1
        assert_eq!(cpu.get_q(2), 0x0001_0001_fffe_ffff);
    }

    #[test]
    fn rshrn_rounds_before_truncating_and_rounded_2_preserves_an_aliased_lower_half() {
        let mut cpu = CpuState::default();
        cpu.set_q(0, 0xffff_ffff_ffff_ffff_0000_0ab0_8000_0000);
        assert_eq!(cpu.vector_narrow(0x0f20_8c00), Some(())); // RSHRN V0.2S,V0.2D,#32
        assert_eq!(cpu.get_q(0), 0x0000_0000_0000_0ab1);
        cpu.set_q(3, 0x03fe_03fd_ffff_03ff_0004_0003_0002_0001);
        assert_eq!(cpu.vector_narrow(0x4f0e_8c63), Some(())); // RSHRN2 V3.16B,V3.8H,#2
        assert_eq!(cpu.get_q(3), 0x00ff_0000_0101_0100_0004_0003_0002_0001);
    }

    #[test]
    fn shrn_leaves_saturating_and_non_narrow_immediates_to_other_decoders() {
        let mut cpu = CpuState::default();
        cpu.set_q(0, u128::MAX);
        for word in [
            0x0f00_8400, // immh=0: MOVI, not SHRN.
            0x0f40_8400, // immh top bit set: 128-bit source lanes would be required.
            0x2f3e_8400, // SQSHRUN, not SHRN.
            0x0f3e_9400, // SQSHRN, not SHRN.
        ] {
            assert_eq!(cpu.vector_narrow(word), None);
            assert_eq!(cpu.get_q(0), u128::MAX);
        }
    }

    #[test]
    fn vector_narrow_declines_reserved_size_and_saturating_neighbors() {
        let mut cpu = CpuState::default();
        cpu.set_q(3, u128::MAX);
        for w in [
            0x0ee1_2803, // Reserved size=11.
            0x2e61_2803, // Different U bit; not ordinary XTN.
            0x0e61_4803, // SQXTN.
        ] {
            assert_eq!(cpu.vector_narrow(w), None, "{w:#010x}");
            assert_eq!(cpu.get_q(3), u128::MAX);
        }
    }
}
