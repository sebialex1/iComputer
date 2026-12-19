//! AArch64 Advanced SIMD TBL/TBX byte table lookups.
use super::CpuState;

impl CpuState {
    #[inline]
    pub(super) fn vector_table(&mut self, word: u32) -> Option<()> {
        // Q selects the index/result width. Each table register is 16 bytes
        // regardless of Q, and consecutive register numbers wrap after V31.
        if word & 0xbfe0_8c00 != 0x0e00_0000 {
            return None;
        }
        let lanes = if word & (1 << 30) != 0 { 16 } else { 8 };
        let len = (((word >> 13) & 3) + 1) as usize;
        let extend = word & (1 << 12) != 0;
        let rd = (word & 31) as usize;
        let rn = ((word >> 5) & 31) as usize;
        let rm = ((word >> 16) & 31) as usize;
        let indices = self.get_q(rm).to_le_bytes();
        let mut result = if extend {
            self.get_q(rd).to_le_bytes()
        } else {
            [0; 16]
        };

        // Read all selected bytes before writing Rd, which can alias the
        // index register or any of the table registers.
        for i in 0..lanes {
            let index = indices[i] as usize;
            if index < 16 * len {
                let table = self.get_q((rn + index / 16) & 31);
                result[i] = (table >> (8 * (index % 16))) as u8;
            }
        }
        result[lanes..].fill(0);
        self.set_q(rd, u128::from_le_bytes(result));
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sequence(start: u8) -> u128 {
        u128::from_le_bytes(std::array::from_fn(|i| start + i as u8))
    }

    fn tbl(q: bool, len: u32, rd: u32, rn: u32, rm: u32) -> u32 {
        0x0e00_0000 | (u32::from(q) << 30) | ((len - 1) << 13) | (rm << 16) | (rn << 5) | rd
    }

    #[test]
    fn tables_use_full_source_registers_and_zero_out_of_range() {
        let mut cpu = CpuState::default();
        for n in 0..4 {
            cpu.set_q(1 + n, sequence(16 * (n as u8 + 1)));
        }
        for len in 1..=4 {
            let last = (len * 16 - 1) as u8;
            cpu.set_q(
                6,
                u128::from_le_bytes([
                    0,
                    15,
                    last,
                    last + 1,
                    255,
                    7,
                    8,
                    9,
                    1,
                    2,
                    3,
                    4,
                    5,
                    6,
                    14,
                    last,
                ]),
            );
            cpu.set_q(7, u128::MAX);
            assert_eq!(cpu.vector_table(tbl(false, len, 7, 1, 6)), Some(()));
            assert_eq!(
                cpu.get_q(7).to_le_bytes(),
                [16, 31, 16 + last, 0, 0, 23, 24, 25, 0, 0, 0, 0, 0, 0, 0, 0]
            );
            assert_eq!(cpu.vector_table(tbl(true, len, 7, 1, 6)), Some(()));
            assert_eq!(
                cpu.get_q(7).to_le_bytes(),
                [
                    16,
                    31,
                    16 + last,
                    0,
                    0,
                    23,
                    24,
                    25,
                    17,
                    18,
                    19,
                    20,
                    21,
                    22,
                    30,
                    16 + last
                ]
            );
        }
    }

    #[test]
    fn four_register_table_wraps_and_destination_can_alias_indices() {
        let mut cpu = CpuState::default();
        for (reg, first) in [(31, 16), (0, 32), (1, 48), (2, 64)] {
            cpu.set_q(reg, sequence(first));
        }
        cpu.set_q(
            10,
            u128::from_le_bytes([
                0, 15, 16, 31, 32, 47, 48, 63, 64, 255, 33, 60, 62, 4, 45, 59,
            ]),
        );
        // TBL v10.16b, {v31.16b, v0.16b, v1.16b, v2.16b}, v10.16b
        assert_eq!(cpu.vector_table(0x4e0a_63ea), Some(()));
        assert_eq!(
            cpu.get_q(10).to_le_bytes(),
            [16, 31, 32, 47, 48, 63, 64, 79, 0, 0, 49, 76, 78, 20, 61, 75]
        );
    }

    #[test]
    fn tbx_retains_out_of_range_bytes_with_destination_in_table() {
        let mut cpu = CpuState::default();
        cpu.set_q(30, sequence(16));
        cpu.set_q(31, sequence(64));
        cpu.set_q(
            2,
            u128::from_le_bytes([31, 16, 0, 15, 32, 255, 1, 18, 0, 0, 0, 0, 0, 0, 0, 0]),
        );
        // TBX v31.8b, {v30.16b, v31.16b}, v2.8b
        assert_eq!(cpu.vector_table(0x0e02_33df), Some(()));
        assert_eq!(
            cpu.get_q(31).to_le_bytes(),
            [79, 64, 16, 31, 68, 69, 17, 66, 0, 0, 0, 0, 0, 0, 0, 0]
        );
    }

    #[test]
    fn fixed_bit_neighbors_are_not_claimed_or_written() {
        let mut cpu = CpuState::default();
        cpu.set_q(0, u128::MAX);
        // TBL v0.16b, {v1.16b}, v2.16b is 0x4e02_0020.
        for bit in [31, 29, 28, 27, 26, 25, 24, 23, 22, 21, 15, 11, 10] {
            let changed = 0x4e02_0020 ^ (1 << bit);
            assert_eq!(cpu.vector_table(changed), None, "{changed:#010x}");
            assert_eq!(cpu.get_q(0), u128::MAX);
        }
    }
}
