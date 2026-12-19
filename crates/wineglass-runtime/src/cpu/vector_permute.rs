//! AArch64 Advanced SIMD byte extraction and lane permutation.
use super::CpuState;

impl CpuState {
    #[inline]
    pub(super) fn vector_permute(&mut self, word: u32) -> Option<()> {
        let q = word & (1 << 30) != 0;
        let width = if q { 128 } else { 64 };
        let rd = (word & 31) as usize;
        let rn = ((word >> 5) & 31) as usize;
        let rm = ((word >> 16) & 31) as usize;

        // EXT extracts a vector-sized window starting at a byte offset into
        // Vn followed by Vm. The .8B form reserves imm4[3].
        if word & 0xbfe0_8400 == 0x2e00_0000 {
            let shift = ((word >> 11) & 15) * 8;
            if shift >= width {
                return None;
            }
            let mask = if q { u128::MAX } else { u128::from(u64::MAX) };
            let first = self.get_q(rn) & mask;
            let second = self.get_q(rm);
            let result = if shift == 0 {
                first
            } else {
                (first >> shift) | (second << (width - shift))
            };
            self.set_q(rd, result & mask);
            return Some(());
        }

        // ZIP, UZP and TRN share encodings with a lane-size field and a
        // first/second selector. Opcodes 000/100 and the .1D form are reserved.
        if word & 0xbf20_8c00 != 0x0e00_0800 {
            return None;
        }
        let size = (word >> 22) & 3;
        let op = (word >> 12) & 7;
        if (!q && size == 3) || op & 3 == 0 {
            return None;
        }
        let part = op >> 2;
        let bits = 8 << size;
        let lanes = width / bits;
        let half = lanes / 2;
        let mask = (1u128 << bits) - 1;
        let first = self.get_q(rn);
        let second = self.get_q(rm);
        let mut result = 0u128;
        for i in 0..lanes {
            let alternating = if i & 1 == 0 { first } else { second };
            let (src, lane) = match op & 3 {
                // UZP: take alternate lanes from Vn, then from Vm.
                1 => (if i < half { first } else { second }, 2 * (i % half) + part),
                // TRN: alternate sources at even or odd lane indices.
                2 => (alternating, 2 * (i / 2) + part),
                // ZIP: alternate sources through the lower or upper half.
                _ => (alternating, i / 2 + part * half),
            };
            result |= ((src >> (bits * lane)) & mask) << (bits * i);
        }
        self.set_q(rd, result);
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bytes(start: u8) -> u128 {
        u128::from_le_bytes(std::array::from_fn(|i| start + i as u8))
    }

    fn from_halfwords(lanes: [u16; 4]) -> u128 {
        lanes
            .into_iter()
            .enumerate()
            .fold(0, |v, (i, lane)| v | (u128::from(lane) << (16 * i)))
    }

    fn permute(q: bool, size: u32, op: u32, rd: u32, rn: u32, rm: u32) -> u32 {
        0x0e00_0800 | (u32::from(q) << 30) | (size << 22) | (rm << 16) | (op << 12) | (rn << 5) | rd
    }

    #[test]
    fn ext_uses_selected_vector_width_and_reads_inputs_before_writing() {
        let mut cpu = CpuState::default();
        cpu.set_q(0, bytes(0));
        // EXT v0.16b, v0.16b, v0.16b, #8
        assert_eq!(cpu.vector_permute(0x6e00_4000), Some(()));
        assert_eq!(
            cpu.get_q(0).to_le_bytes(),
            [8, 9, 10, 11, 12, 13, 14, 15, 0, 1, 2, 3, 4, 5, 6, 7]
        );

        cpu.set_q(1, bytes(0));
        cpu.set_q(2, bytes(16));
        // EXT v1.8b, v1.8b, v2.8b, #7; do not read v1's upper 64 bits.
        assert_eq!(cpu.vector_permute(0x2e02_3821), Some(()));
        assert_eq!(
            cpu.get_q(1).to_le_bytes(),
            [7, 16, 17, 18, 19, 20, 21, 22, 0, 0, 0, 0, 0, 0, 0, 0]
        );

        // EXT v0.16b, v1.16b, v2.16b, #0; offset zero must not shift by 128.
        assert_eq!(cpu.vector_permute(0x6e02_0020), Some(()));
        assert_eq!(cpu.get_q(0), cpu.get_q(1));
    }

    #[test]
    fn each_permutation_selects_the_correct_lanes() {
        let mut cpu = CpuState::default();
        cpu.set_q(1, bytes(0));
        cpu.set_q(2, bytes(16));
        for (op, expected) in [
            (1, [0, 2, 4, 6, 16, 18, 20, 22]), // UZP1
            (2, [0, 16, 2, 18, 4, 20, 6, 22]), // TRN1
            (3, [0, 16, 1, 17, 2, 18, 3, 19]), // ZIP1
            (5, [1, 3, 5, 7, 17, 19, 21, 23]), // UZP2
            (6, [1, 17, 3, 19, 5, 21, 7, 23]), // TRN2
            (7, [4, 20, 5, 21, 6, 22, 7, 23]), // ZIP2
        ] {
            cpu.set_q(0, u128::MAX);
            assert_eq!(cpu.vector_permute(permute(false, 0, op, 0, 1, 2)), Some(()));
            assert_eq!(cpu.get_q(0), u128::from(u64::from_le_bytes(expected)));
        }
    }

    #[test]
    fn wider_lanes_and_aliased_registers_preserve_bits() {
        let mut cpu = CpuState::default();
        cpu.set_q(1, bytes(0));
        // ZIP1 v1.4s, v1.4s, v1.4s
        assert_eq!(cpu.vector_permute(0x4e81_3821), Some(()));
        assert_eq!(
            cpu.get_q(1).to_le_bytes(),
            [0, 1, 2, 3, 0, 1, 2, 3, 4, 5, 6, 7, 4, 5, 6, 7]
        );

        cpu.set_q(0, from_halfwords([0x8080, 0x8181, 0x8282, 0x8383]));
        cpu.set_q(5, from_halfwords([0x1010, 0x1111, 0x1212, 0x1313]));
        cpu.set_q(6, u128::MAX);
        // UZP1 v6.4h, v5.4h, v0.4h
        assert_eq!(cpu.vector_permute(0x0e40_18a6), Some(()));
        assert_eq!(
            cpu.get_q(6),
            from_halfwords([0x1010, 0x1212, 0x8080, 0x8282])
        );

        cpu.set_q(0, 0xabcd_ef12_3456_7890_0123_4567_89ab_cdef);
        cpu.set_q(31, 0xdead_beef_55aa_3300_ffff_eeee_dddd_cccc);
        // ZIP2 v31.2d, v0.2d, v31.2d; v31 is a real SIMD register.
        assert_eq!(cpu.vector_permute(permute(true, 3, 7, 31, 0, 31)), Some(()));
        assert_eq!(cpu.get_q(31), 0xdead_beef_55aa_3300_abcd_ef12_3456_7890);
    }

    #[test]
    fn reserved_encodings_are_rejected_without_writing_destination() {
        let mut cpu = CpuState::default();
        cpu.set_q(0, u128::MAX);
        for word in [
            0x2e00_4000,                              // EXT .8b, #8 is unallocated.
            0x6e00_8000,                              // EXT fixed bit 15 must be zero.
            0x6e00_0400,                              // EXT fixed bit 10 must be zero.
            permute(false, 3, 3, 0, 1, 2),            // .1d is unallocated.
            permute(true, 2, 0, 0, 1, 2),             // Reserved opcode.
            permute(true, 2, 4, 0, 1, 2),             // Reserved opcode.
            permute(true, 2, 1, 0, 1, 2) ^ (1 << 21), // Different instruction class.
            permute(true, 2, 1, 0, 1, 2) ^ (1 << 11), // Different instruction class.
        ] {
            assert_eq!(cpu.vector_permute(word), None, "{word:#010x}");
            assert_eq!(cpu.get_q(0), u128::MAX);
        }
    }
}
