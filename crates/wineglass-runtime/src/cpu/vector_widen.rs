//! AdvSIMD signed and unsigned widening shifts and arithmetic.

use super::{sign_extend, CpuState};

impl CpuState {
    /// SSHLL/SSHLL2 and USHLL/USHLL2, including their zero-shift aliases.
    pub(super) fn vector_widen(&mut self, w: u32) -> Option<()> {
        if w & 0x9f80_fc00 != 0x0f00_a400 {
            return self.vector_widen_arithmetic(w);
        }
        let imm = (w >> 16) & 0x7f;
        let src_bits = match imm >> 3 {
            1 => 8,
            2..=3 => 16,
            4..=7 => 32,
            // Zero belongs to the modified-immediate class; immh[3]=1 is reserved.
            _ => return None,
        };
        let dst_bits = 2 * src_bits;
        let shift = imm - src_bits;
        let unsigned = w & (1 << 29) != 0;
        let rn = ((w >> 5) & 31) as usize;
        let rd = (w & 31) as usize;
        // Q selects the half of the source; the result always occupies 128 bits.
        // Snapshot the source before writing a potentially aliased destination.
        let src = self.get_q(rn);
        let half = if w & (1 << 30) != 0 {
            (src >> 64) as u64
        } else {
            src as u64
        };
        let src_mask = (1u64 << src_bits) - 1;
        let dst_mask = (1u128 << dst_bits) - 1;
        let mut result = 0u128;
        for i in 0..(64 / src_bits) {
            let raw = (half >> (i * src_bits)) & src_mask;
            let extended = if unsigned {
                u128::from(raw)
            } else {
                sign_extend(raw as i64, src_bits) as u128
            };
            result |= ((extended << shift) & dst_mask) << (i * dst_bits);
        }
        self.set_q(rd, result);
        Some(())
    }

    /// Signed/unsigned ADD/SUB long and wide, including upper-half forms.
    fn vector_widen_arithmetic(&mut self, w: u32) -> Option<()> {
        let (wide_lhs, subtract) = match w & 0x9f20_fc00 {
            0x0e20_0000 => (false, false), // SADDL/UADDL.
            0x0e20_1000 => (true, false),  // SADDW/UADDW.
            0x0e20_2000 => (false, true),  // SSUBL/USUBL.
            0x0e20_3000 => (true, true),   // SSUBW/USUBW.
            _ => return None,
        };
        let size = (w >> 22) & 3;
        if size == 3 {
            return None;
        }
        let src_bits = 8 << size;
        let dst_bits = 2 * src_bits;
        let src_mask = (1u128 << src_bits) - 1;
        let dst_mask = (1u128 << dst_bits) - 1;
        let half = if w & (1 << 30) != 0 { 64 } else { 0 };
        let unsigned = w & (1 << 29) != 0;
        // Capture both sources even when Rd aliases Rn or Rm. Q selects
        // only narrow halves; a wide left operand is always all 128 bits.
        let n = self.get_q(((w >> 5) & 31) as usize);
        let m = self.get_q(((w >> 16) & 31) as usize);
        let extend = |vector: u128, lane: u32| {
            let raw = (vector >> (half + lane * src_bits)) & src_mask;
            if unsigned {
                raw
            } else {
                sign_extend(raw as i64, src_bits) as u128
            }
        };
        let mut result = 0u128;
        for lane in 0..(64 / src_bits) {
            let destination_shift = lane * dst_bits;
            let lhs = if wide_lhs {
                (n >> destination_shift) & dst_mask
            } else {
                extend(n, lane)
            };
            let rhs = extend(m, lane);
            let value = if subtract {
                lhs.wrapping_sub(rhs)
            } else {
                lhs.wrapping_add(rhs)
            };
            result |= (value & dst_mask) << destination_shift;
        }
        self.set_q((w & 31) as usize, result);
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pack16(lanes: [u16; 8]) -> u128 {
        lanes
            .into_iter()
            .enumerate()
            .fold(0, |acc, (i, v)| acc | (u128::from(v) << (16 * i)))
    }

    fn pack32(lanes: [u32; 4]) -> u128 {
        lanes
            .into_iter()
            .enumerate()
            .fold(0, |acc, (i, v)| acc | (u128::from(v) << (32 * i)))
    }

    #[test]
    fn vector_widen_scan_word_sign_extends_both_words() {
        let mut cpu = CpuState::new(0, 0);
        cpu.set_q(25, 0x1111_2222_3333_4444_7fff_ffff_8000_0000);
        cpu.set_q(22, u128::MAX);
        // SSHLL V22.2D, V25.2S, #0 (SXTL alias).
        assert_eq!(cpu.vector_widen(0x0f20_a736), Some(()));
        assert_eq!(cpu.get_q(22), 0x0000_0000_7fff_ffff_ffff_ffff_8000_0000);
    }

    #[test]
    fn vector_widen_lower_half_byte_shifts_and_unsigned_halfword_extension() {
        let mut cpu = CpuState::new(0, 0);
        cpu.set_q(
            1,
            (u128::from(u64::MAX) << 64)
                | u128::from(u64::from_le_bytes([0x80, 0xff, 0x7f, 1, 0, 0x81, 0xa0, 2])),
        );
        // SSHLL V0.8H, V1.8B, #7.
        assert_eq!(cpu.vector_widen(0x0f0f_a420), Some(()));
        assert_eq!(
            cpu.get_q(0),
            pack16([0xc000, 0xff80, 0x3f80, 0x80, 0, 0xc080, 0xd000, 0x100])
        );

        cpu.set_q(1, 0xffff_ffff_ffff_ffff_7fff_1234_ffff_8000);
        // USHLL V0.4S, V1.4H, #0 (UXTL alias).
        assert_eq!(cpu.vector_widen(0x2f10_a420), Some(()));
        assert_eq!(cpu.get_q(0), pack32([0x8000, 0xffff, 0x1234, 0x7fff]));
    }

    #[test]
    fn vector_widen_upper_half_aliases_do_not_clobber_the_operand() {
        let mut cpu = CpuState::new(0, 0);
        cpu.set_q(0, 0xffff_7fff_8001_8000_1111_2222_3333_4444);
        // SSHLL2 V0.4S, V0.8H, #15.
        assert_eq!(cpu.vector_widen(0x4f1f_a400), Some(()));
        assert_eq!(
            cpu.get_q(0),
            pack32([0xc000_0000, 0xc000_8000, 0x3fff_8000, 0xffff_8000])
        );

        cpu.set_q(
            0,
            (u128::from(u64::from_le_bytes([0x80, 0xff, 0x7f, 1, 0, 0x81, 0xa0, 2])) << 64)
                | u128::from(u64::MAX),
        );
        // USHLL2 V0.8H, V0.16B, #1.
        assert_eq!(cpu.vector_widen(0x6f09_a400), Some(()));
        assert_eq!(cpu.get_q(0), pack16([256, 510, 254, 2, 0, 258, 320, 4]));
    }

    #[test]
    fn exact_audio_saddw_sign_extends_w_and_preserves_a_wide_source_independently() {
        use crate::{GuestMemory, Machine, StubRegistry};
        let pc = 0x1000;
        let mut mem = GuestMemory::new();
        mem.map_region(pc, 8);
        mem.write_u32(pc, 0x0ea0_1040).unwrap(); // SADDW V0.2D,V2.2D,V0.2S
        mem.write_u32(pc + 4, 0x0ea1_1061).unwrap(); // SADDW V1.2D,V3.2D,V1.2S
        let mut m = Machine::new(CpuState::new(pc, 0), mem, StubRegistry::new(), vec![]);
        m.cpu.set_q(0, 0xdead_beef_feed_face_7fff_ffff_8000_0000);
        m.cpu.set_q(1, 0xdead_beef_feed_face_0000_0000_ffff_ffff);
        m.cpu.set_q(2, 0xffff_ffff_ffff_ffff_0000_0000_0000_0000);
        m.cpu.set_q(3, 0x0000_0000_0000_0004_0000_0000_0000_0005);
        m.step().unwrap();
        m.step().unwrap();
        assert_eq!(m.cpu.get_q(0), 0x0000_0000_7fff_fffe_ffff_ffff_8000_0000);
        assert_eq!(m.cpu.get_q(1), 0x0000_0000_0000_0004_0000_0000_0000_0004);
        assert_eq!(m.cpu.get_q(2), 0xffff_ffff_ffff_ffff_0000_0000_0000_0000);
    }

    #[test]
    fn addw2_selects_only_the_narrow_high_half_and_snapshots_both_aliased_inputs() {
        let mut cpu = CpuState::default();
        cpu.set_q(
            2,
            pack16([1, 0x7fff, 0xffff, 0, 0x01ff, 0x807f, 0x0080, 0x0302]),
        );
        assert_eq!(cpu.vector_widen(0x4e22_1042), Some(())); // SADDW2 V2.8H,V2.8H,V2.16B
        assert_eq!(
            cpu.get_q(2),
            pack16([0, 0x8000, 0x007e, 0xff80, 0x017f, 0x807f, 0x0082, 0x0305])
        );
    }

    #[test]
    fn subtract_wide_wraps_lane_results_and_extends_the_correct_signedness() {
        let mut cpu = CpuState::default();
        cpu.set_q(1, pack32([1, 0x8001, 0, 9]));
        cpu.set_q(
            2,
            pack16([0x1234, 0x3456, 0x6789, 0x9abc, 0xffff, 0x8000, 1, 0x10]),
        );
        assert_eq!(cpu.vector_widen(0x6e62_3021), Some(())); // USUBW2 V1.4S,V1.4S,V2.8H
        assert_eq!(
            cpu.get_q(1),
            pack32([0xffff_0002, 1, 0xffff_ffff, 0xffff_fff9])
        );
        cpu.set_q(0, pack32([0x8000_0000, u32::MAX, 0, 0]));
        cpu.set_q(2, 0xffff_ffff_ffff_ffff_0000_0000_0000_0001);
        assert_eq!(cpu.vector_widen(0x0ea0_3040), Some(())); // SSUBW V0.2D,V2.2D,V0.2S
        assert_eq!(cpu.get_q(0), 0x8000_0001);
    }

    #[test]
    fn addl_and_subl_extend_both_narrow_inputs_and_respect_half_selection() {
        let mut cpu = CpuState::default();
        cpu.set_q(1, pack16([1, 2, 3, 4, 0x8000, 0x7fff, 0xffff, 0]));
        cpu.set_q(2, pack16([5, 6, 7, 8, 1, 0x8000, 0xffff, 0x7fff]));
        assert_eq!(cpu.vector_widen(0x4e62_0022), Some(())); // SADDL2 V2.4S,V1.8H,V2.8H
        assert_eq!(
            cpu.get_q(2),
            pack32([0xffff_8001, 0xffff_ffff, 0xffff_fffe, 0x7fff])
        );
        cpu.set_q(1, pack32([0x8000_0000, 0, 0xdead_beef, 0xabcd_ef01]));
        cpu.set_q(2, pack32([1, u32::MAX, 0x1234_5678, 0x8765_4321]));
        assert_eq!(cpu.vector_widen(0x2ea2_2023), Some(())); // USUBL V3.2D,V1.2S,V2.2S
        assert_eq!(cpu.get_q(3), 0xffff_ffff_0000_0001_0000_0000_7fff_ffff);
    }

    #[test]
    fn widen_arithmetic_does_not_claim_unallocated_lanes_or_multiply_accumulate() {
        let mut cpu = CpuState::default();
        cpu.set_q(0, u128::MAX);
        for word in [
            0x0ee0_1040, // Would widen D lanes to 128 bits.
            0x0ea0_8000, // SMLAL, not widening add/sub.
            0x0ea0_8400, // Integer vector ADD, not widening.
        ] {
            assert_eq!(cpu.vector_widen(word), None);
            assert_eq!(cpu.get_q(0), u128::MAX);
        }
    }

    #[test]
    fn vector_widen_rejects_reserved_sizes_and_adjacent_instruction_classes() {
        let mut cpu = CpuState::new(0, 0);
        cpu.set_q(0, u128::MAX);
        for w in [
            0x0f00_a400, // immh zero uses the modified immediate instruction class.
            0x0f40_a400, // immh bit 3 would select unallocated 64-to-128-bit lanes.
            0x0f08_5400, // SHL, not SSHLL.
            0x5f08_a400, // Not an AdvSIMD vector encoding.
        ] {
            assert_eq!(cpu.vector_widen(w), None, "{w:#010x}");
            assert_eq!(cpu.get_q(0), u128::MAX);
        }
    }
}
