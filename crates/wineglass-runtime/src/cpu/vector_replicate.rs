//! Advanced SIMD single-element structure loads that replicate across lanes.
use super::{ExecError, Machine};

impl Machine {
    /// Decode LD1R, including both architectural post-index forms.
    /// The caller owns instruction fetch, PC advancement, and fault annotation.
    pub(super) fn vector_replicate(&mut self, w: u32) -> Option<Result<(), ExecError>> {
        // Q, post, Rm, size, Rn and Rt are the only variable fields. Fixing
        // R = 0, opcode = 110, L = 1, S = 0 excludes other structure loads.
        if w & 0xbf60_f000 != 0x0d40_c000 {
            return None;
        }
        let post = w & (1 << 23) != 0;
        let rm = (w >> 16) & 31;
        if !post && rm != 0 {
            return None;
        }

        let rn = (w >> 5) & 31;
        let rt = (w & 31) as usize;
        let bytes = 1u64 << ((w >> 10) & 3);
        let base = self.cpu.read_sp(rn);
        // Read only the single source element. In particular, a valid 8B
        // arrangement must not require eight readable bytes.
        let splat = match match bytes {
            1 => self
                .memory
                .read_bytes(base, 1)
                .map(|b| u64::from(b[0]) * 0x0101_0101_0101_0101),
            2 => self
                .memory
                .read_bytes(base, 2)
                .map(|b| u64::from(u16::from_le_bytes([b[0], b[1]])) * 0x0001_0001_0001_0001),
            4 => self
                .memory
                .read_u32(base)
                .map(|v| u64::from(v) * 0x0000_0001_0000_0001),
            8 => self.memory.read_u64(base),
            _ => unreachable!("two-bit element size"),
        } {
            Ok(value) => value,
            Err(error) => return Some(Err(error.into())),
        };

        // V.8B/4H/2S/1D writes clear the upper half of the architectural Q
        // register; Q=1 duplicates the same lanes into the high half.
        self.cpu.fp[rt] = splat;
        self.cpu.fp_hi[rt] = if w & (1 << 30) != 0 { splat } else { 0 };
        if post {
            let increment = if rm == 31 { bytes } else { self.cpu.read(rm) };
            self.cpu.write_sp(rn, base.wrapping_add(increment));
        }
        Some(Ok(()))
    }
}

#[cfg(test)]
mod tests {
    use crate::{memory::MemoryError, CpuState, ExecError, GuestMemory, Machine, StubRegistry};

    const DATA: u64 = 0x1000;

    fn machine(data: &[u8]) -> Machine {
        let mut memory = GuestMemory::new();
        memory.map_region(DATA, data.len() as u64);
        memory.write_bytes(DATA, data).unwrap();
        Machine::new(
            CpuState::new(0x4000, DATA),
            memory,
            StubRegistry::with_builtins(),
            vec![],
        )
    }

    #[test]
    fn ld1r_observed_word_replicates_v1_2s_and_clears_the_upper_half() {
        let mut m = machine(&0x1234_5678u32.to_le_bytes());
        m.cpu.x[8] = DATA;
        m.cpu.fp_hi[1] = u64::MAX;
        assert_eq!(m.vector_replicate(0x0d40_c901), Some(Ok(())));
        assert_eq!(m.cpu.fp[1], 0x1234_5678_1234_5678);
        assert_eq!(m.cpu.fp_hi[1], 0);
        assert_eq!(m.cpu.x[8], DATA);
        assert_eq!(m.cpu.pc, 0x4000);
    }

    #[test]
    fn ld1r_all_sizes_in_both_arrangements_read_one_element() {
        let bytes = [0x89, 0xab, 0xcd, 0xef, 0x23, 0x45, 0x67, 0x81];
        let expected = [
            0x8989_8989_8989_8989,
            0xab89_ab89_ab89_ab89,
            0xefcd_ab89_efcd_ab89,
            0x8167_4523_efcd_ab89,
        ];
        for (size, repeated) in expected.into_iter().enumerate() {
            for q in 0..=1 {
                let mut m = machine(&bytes[..1 << size]);
                m.cpu.x[0] = DATA;
                m.cpu.fp_hi[0] = u64::MAX;
                let w = 0x0d40_c000 | (q << 30) | ((size as u32) << 10);
                assert_eq!(m.vector_replicate(w), Some(Ok(())));
                assert_eq!(m.cpu.fp[0], repeated);
                assert_eq!(m.cpu.fp_hi[0], if q == 1 { repeated } else { 0 });
            }
        }
    }

    #[test]
    fn ld1r_post_index_uses_old_base_and_updates_sp_or_general_register() {
        let mut m = machine(&[0x01, 0x23, 0x45, 0x67]);
        // LD1R {V9.8H}, [SP], #2
        assert_eq!(m.vector_replicate(0x4ddf_c7e9), Some(Ok(())));
        assert_eq!(m.cpu.fp[9], 0x2301_2301_2301_2301);
        assert_eq!(m.cpu.fp_hi[9], m.cpu.fp[9]);
        assert_eq!(m.cpu.sp, DATA + 2);

        m.cpu.x[0] = DATA;
        m.cpu.x[2] = (-4i64) as u64;
        // LD1R {V5.4S}, [X0], X2
        assert_eq!(m.vector_replicate(0x4dc2_c805), Some(Ok(())));
        assert_eq!(m.cpu.fp[5], 0x6745_2301_6745_2301);
        assert_eq!(m.cpu.fp_hi[5], m.cpu.fp[5]);
        assert_eq!(m.cpu.x[0], DATA - 4);
        assert_eq!(m.cpu.x[2], (-4i64) as u64);
    }

    #[test]
    fn ld1r_does_not_consume_adjacent_encodings_or_mutate_on_fault() {
        let mut m = machine(&[0xff]);
        m.cpu.x[0] = DATA;
        m.cpu.fp[0] = 0x42;
        m.cpu.fp_hi[0] = 0x55;
        for word in [
            0x0d41_c000, // reserved Rm bits in non-post-index form
            0x0d40_d000, // reserved S bit
            0x0d60_c000, // LD2R
            0x0d40_e000, // LD3R
            0x0d00_c000, // not a load
        ] {
            assert_eq!(m.vector_replicate(word), None);
        }
        // LD1R {V0.4H}, [X0], #2, but only one byte is mapped.
        assert_eq!(
            m.vector_replicate(0x0ddf_c400),
            Some(Err(ExecError::Memory(MemoryError::Unmapped {
                addr: DATA,
                len: 2
            })))
        );
        assert_eq!(
            (m.cpu.x[0], m.cpu.fp[0], m.cpu.fp_hi[0]),
            (DATA, 0x42, 0x55)
        );
    }
}
