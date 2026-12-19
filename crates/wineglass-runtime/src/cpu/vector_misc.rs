//! Ordinary Advanced SIMD integer comparisons and unary vector operations.
use super::CpuState;

#[derive(Clone, Copy)]
enum ZeroPredicate {
    Greater,
    GreaterEqual,
    Equal,
    LessEqual,
    Less,
}

impl ZeroPredicate {
    fn decode(op: u32) -> Option<Self> {
        Some(match op {
            0x0e20_8800 => Self::Greater,      // CMGT, signed.
            0x2e20_8800 => Self::GreaterEqual, // CMGE, signed.
            0x0e20_9800 => Self::Equal,        // CMEQ.
            0x2e20_9800 => Self::LessEqual,    // CMLE, signed.
            0x0e20_a800 => Self::Less,         // CMLT, signed.
            _ => return None,
        })
    }

    fn accepts(self, value: u128, sign: u128) -> bool {
        let negative = value & sign != 0;
        match self {
            Self::Greater => !negative && value != 0,
            Self::GreaterEqual => !negative,
            Self::Equal => value == 0,
            Self::LessEqual => negative || value == 0,
            Self::Less => negative,
        }
    }
}

enum Operation {
    CompareRegister,
    CompareZero(ZeroPredicate),
    Negate,
}

impl CpuState {
    #[inline]
    pub(super) fn vector_misc(&mut self, word: u32) -> Option<()> {
        let q = word & (1 << 30) != 0;
        let rn = ((word >> 5) & 31) as usize;
        let rd = (word & 31) as usize;
        let width = if q { 128 } else { 64 };
        let unary = word & 0xbf3f_fc00;

        // NOT/MVN and RBIT each have a fixed size field, not a lane-size
        // selector. RBIT reverses bits within individual bytes only.
        match word & 0xbfff_fc00 {
            0x2e20_5800 => {
                let src = self.get_q(rn);
                let result = if q { !src } else { u128::from(!(src as u64)) };
                self.set_q(rd, result);
                return Some(());
            }
            0x2e60_5800 => {
                let src = self.get_q(rn).to_le_bytes();
                let mut out = [0; 16];
                for i in 0..width / 8 {
                    out[i] = src[i].reverse_bits();
                }
                self.set_q(rd, u128::from_le_bytes(out));
                return Some(());
            }
            _ => {}
        }

        let size = (word >> 22) & 3;
        let bits = 8 << size;
        let group_bits = match unary {
            0x0e20_1800 => 16, // REV16: byte elements.
            0x2e20_0800 => 32, // REV32: byte or halfword elements.
            0x0e20_0800 => 64, // REV64: byte, halfword, or word elements.
            _ => 0,
        };
        if group_bits != 0 {
            if bits >= group_bits {
                return None;
            }
            let src = self.get_q(rn);
            let per_group = group_bits / bits;
            let mask = (1u128 << bits) - 1;
            let mut out = 0u128;
            for lane in 0..width / bits {
                // Invert the low index bits to reverse each independent group.
                let from = (lane ^ (per_group - 1)) * bits;
                out |= ((src >> from) & mask) << (lane * bits);
            }
            self.set_q(rd, out);
            return Some(());
        }

        // The scalar forms are Dd/Dn only (separate encoding from an
        // unallocated vector .1D). Normalize their key for the same predicates.
        let (op, lanes) = if word & 0xdfff_0000 == 0x5ee0_0000 {
            (
                Operation::CompareZero(ZeroPredicate::decode(unary & !(1 << 28))?),
                1,
            )
        } else {
            if !q && size == 3 {
                return None;
            }
            let op = if word & 0xbf20_fc00 == 0x2e20_8c00 {
                Operation::CompareRegister
            } else if unary == 0x2e20_b800 {
                Operation::Negate
            } else {
                Operation::CompareZero(ZeroPredicate::decode(unary)?)
            };
            (op, width / bits)
        };

        let mask = (1u128 << bits) - 1;
        let sign = 1u128 << (bits - 1);
        let src = self.get_q(rn);
        let rhs = if matches!(op, Operation::CompareRegister) {
            self.get_q(((word >> 16) & 31) as usize)
        } else {
            0
        };
        let mut result = 0;
        // The sources are captured before writing, so Vd may alias a source.
        for lane in 0..lanes {
            let shift = bits * lane;
            let value = (src >> shift) & mask;
            let out = match op {
                Operation::Negate => 0u128.wrapping_sub(value) & mask,
                Operation::CompareRegister if value == (rhs >> shift) & mask => mask,
                Operation::CompareZero(pred) if pred.accepts(value, sign) => mask,
                _ => 0,
            };
            result |= out << shift;
        }
        self.set_q(rd, result);
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lanes(bits: u32, values: &[u64]) -> u128 {
        values.iter().enumerate().fold(0, |v, (i, &lane)| {
            v | (u128::from(lane) << (bits as usize * i))
        })
    }

    #[test]
    fn register_cmeq_sets_whole_equal_lanes_with_destination_alias() {
        let mut cpu = CpuState::default();
        cpu.set_q(1, lanes(32, &[0xc0000000, 1, 0xdeadbeef, 0xffffffff]));
        cpu.set_q(2, lanes(32, &[0xc0000000, 2, 0xdeadbeef, 0]));
        // CMEQ v1.4s, v1.4s, v2.4s
        assert_eq!(cpu.vector_misc(0x6ea2_8c21), Some(()));
        assert_eq!(cpu.get_q(1), lanes(32, &[0xffffffff, 0, 0xffffffff, 0]));
        assert_eq!(cpu.get_q(2), lanes(32, &[0xc0000000, 2, 0xdeadbeef, 0]));
    }

    #[test]
    fn cmeq_zero_respects_lane_sizes_and_zeros_unused_upper_half() {
        let mut cpu = CpuState::default();
        cpu.set_q(0, u128::MAX);
        cpu.set_q(
            1,
            lanes(16, &[0, 0x8000, 1, 0]) | (u128::from(u64::MAX) << 64),
        );
        // CMEQ v0.4h, v1.4h, #0
        assert_eq!(cpu.vector_misc(0x0e60_9820), Some(()));
        assert_eq!(cpu.get_q(0), lanes(16, &[0xffff, 0, 0, 0xffff]));

        cpu.set_q(1, lanes(64, &[1, 0]));
        // CMEQ v1.2d, v1.2d, #0
        assert_eq!(cpu.vector_misc(0x4ee0_9821), Some(()));
        assert_eq!(cpu.get_q(1), lanes(64, &[0, u64::MAX]));
    }

    #[test]
    fn not_and_mvn_have_one_encoding_and_honor_q() {
        let mut cpu = CpuState::default();
        let value = 0xff00_aaa5_555a_33cc_0123_4567_89ab_cdefu128;
        cpu.set_q(3, value);
        // NOT (also spelled MVN) v3.8b, v3.8b
        assert_eq!(cpu.vector_misc(0x2e20_5863), Some(()));
        assert_eq!(cpu.get_q(3), u128::from(!(value as u64)));
        cpu.set_q(3, value);
        // NOT v3.16b, v3.16b
        assert_eq!(cpu.vector_misc(0x6e20_5863), Some(()));
        assert_eq!(cpu.get_q(3), !value);
    }

    #[test]
    fn neg_wraps_each_lane_independently_at_all_widths() {
        let mut cpu = CpuState::default();
        for size in 0..=3 {
            let bits = 8 << size;
            let mask = u64::MAX >> (64 - bits);
            let min = 1u64 << (bits - 1);
            for q in [false, true] {
                if size == 3 && !q {
                    continue;
                }
                let n = (if q { 128 } else { 64 }) / bits;
                let input: Vec<_> = (0..n).map(|i| [1, min, 0, mask][i as usize % 4]).collect();
                let expected: Vec<_> = (0..n).map(|i| [mask, min, 0, 1][i as usize % 4]).collect();
                cpu.set_q(4, lanes(bits, &input));
                cpu.set_q(6, u128::MAX);
                let word = 0x2e20_b800 | (u32::from(q) << 30) | (size << 22) | (4 << 5) | 6;
                assert_eq!(cpu.vector_misc(word), Some(()));
                assert_eq!(cpu.get_q(6), lanes(bits, &expected));
                assert_eq!(cpu.get_q(4), lanes(bits, &input));
            }
        }
        // NEG v4.2d, v4.2d, aliasing v4 and preserving the most negative lane.
        cpu.set_q(4, lanes(64, &[i64::MIN as u64, 1]));
        assert_eq!(cpu.vector_misc(0x6ee0_b884), Some(()));
        assert_eq!(cpu.get_q(4), lanes(64, &[i64::MIN as u64, u64::MAX]));
    }

    fn machine_with_code(words: &[u32]) -> super::super::Machine {
        use crate::{GuestMemory, Machine, StubRegistry};
        let pc = 0x1000;
        let mut memory = GuestMemory::new();
        memory.map_region(pc, words.len() as u64 * 4);
        for (i, &word) in words.iter().enumerate() {
            memory.write_u32(pc + (i as u64) * 4, word).unwrap();
        }
        Machine::new(CpuState::new(pc, 0), memory, StubRegistry::new(), vec![])
    }

    #[test]
    fn exact_audio_cmgt_counts_positive_lanes_without_counting_zero_or_negative_words() {
        let mut m = machine_with_code(&[
            0x4ea0_8842, // CMGT V2.4S,V2.4S,#0
            0x4ea0_8863, // CMGT V3.4S,V3.4S,#0
            0x6ea2_8400, // SUB V0.4S,V0.4S,V2.4S
            0x6ea3_8421, // SUB V1.4S,V1.4S,V3.4S
            0x4ea0_8420, // ADD V0.4S,V1.4S,V0.4S
            0x4eb1_b800, // ADDV S0,V0.4S
        ]);
        m.cpu.set_q(2, lanes(32, &[0x8000_0000, 0xffff_fffe, 0, 1]));
        m.cpu.set_q(3, lanes(32, &[2, 0xffff_ffff, 0, 0x7fff_ffff]));
        for _ in 0..6 {
            m.step().unwrap();
        }
        assert_eq!(m.cpu.get_q(0), 3);
    }

    #[test]
    fn signed_compare_zero_predicates_distinguish_zero_at_narrow_and_scalar_widths() {
        let mut cpu = CpuState::default();
        cpu.set_q(
            1,
            lanes(16, &[0x8000, 0xffff, 0, 1]) | (u128::from(u64::MAX) << 64),
        );
        let yes = 0xffff;
        for (word, expected) in [
            (0x0e60_8820, [0, 0, 0, yes]),     // CMGT V0.4H,V1.4H,#0
            (0x2e60_8820, [0, 0, yes, yes]),   // CMGE
            (0x0e60_9820, [0, 0, yes, 0]),     // CMEQ
            (0x2e60_9820, [yes, yes, yes, 0]), // CMLE
            (0x0e60_a820, [yes, yes, 0, 0]),   // CMLT
        ] {
            cpu.set_q(0, u128::MAX);
            assert_eq!(cpu.vector_misc(word), Some(()), "{word:#010x}");
            assert_eq!(cpu.get_q(0), lanes(16, &expected));
        }
        cpu.set_q(2, lanes(64, &[i64::MIN as u64, u64::MAX]));
        assert_eq!(cpu.vector_misc(0x7ee0_9842), Some(())); // CMLE D2,D2,#0
        assert_eq!(cpu.get_q(2), u128::from(u64::MAX));
        cpu.set_q(2, lanes(64, &[0, 1]));
        assert_eq!(cpu.vector_misc(0x4ee0_a842), Some(())); // CMLT V2.2D,V2.2D,#0
        assert_eq!(cpu.get_q(2), 0);
    }

    #[test]
    fn exact_audio_rev32_then_rbit_reverses_each_word_in_place() {
        let mut m = machine_with_code(&[
            0x6e20_0821, // REV32 V1.16B,V1.16B
            0x6e60_5821, // RBIT V1.16B,V1.16B
        ]);
        m.cpu.set_q(
            1,
            u128::from_le_bytes([
                0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef, 0, 0, 0, 0x80, 0xff, 0, 0, 0,
            ]),
        );
        m.step().unwrap();
        assert_eq!(
            m.cpu.get_q(1).to_le_bytes(),
            [0x67, 0x45, 0x23, 0x01, 0xef, 0xcd, 0xab, 0x89, 0x80, 0, 0, 0, 0, 0, 0, 0xff,]
        );
        m.step().unwrap();
        assert_eq!(
            m.cpu.get_q(1).to_le_bytes(),
            [0xe6, 0xa2, 0xc4, 0x80, 0xf7, 0xb3, 0xd5, 0x91, 1, 0, 0, 0, 0, 0, 0, 0xff,]
        );
    }

    #[test]
    fn reverse_groups_permute_elements_not_bytes_of_each_element() {
        let mut cpu = CpuState::default();
        cpu.set_q(4, lanes(32, &[1, 2, 3, 4]));
        assert_eq!(cpu.vector_misc(0x4ea0_0884), Some(())); // REV64 V4.4S,V4.4S
        assert_eq!(cpu.get_q(4), lanes(32, &[2, 1, 4, 3]));
        cpu.set_q(5, 0xffff_ffff_ffff_ffff_0807_0605_0403_0201);
        assert_eq!(cpu.vector_misc(0x0e20_18a5), Some(())); // REV16 V5.8B,V5.8B
        assert_eq!(cpu.get_q(5), 0x0708_0506_0304_0102);
        cpu.set_q(6, 0xffff_ffff_ffff_ffff_cdef_89ab_4567_0123);
        assert_eq!(cpu.vector_misc(0x2e60_08c6), Some(())); // REV32 V6.4H,V6.4H
        assert_eq!(cpu.get_q(6), 0x89ab_cdef_0123_4567);
        cpu.set_q(6, 0xffff_ffff_ffff_ffff_8967_4523_0100_0080);
        assert_eq!(cpu.vector_misc(0x2e60_58c6), Some(())); // RBIT V6.8B,V6.8B
        assert_eq!(cpu.get_q(6), 0x91e6_a2c4_8000_0001);
    }

    #[test]
    fn new_compare_and_reverse_decoders_reject_reserved_sizes() {
        let mut cpu = CpuState::default();
        cpu.set_q(0, u128::MAX);
        for word in [
            0x0ee0_8800, // CMGT .1D
            0x5ea0_8800, // Scalar CMGT S0,S0,#0 is unallocated.
            0x2e20_a800, // Unallocated U=1 CMLT encoding.
            0x4e60_1800, // REV16 halfwords.
            0x6ea0_0800, // REV32 words.
            0x4ee0_0800, // REV64 doublewords.
            0x6ea0_5800, // RBIT's size field must be 01.
        ] {
            assert_eq!(cpu.vector_misc(word), None, "{word:#010x}");
            assert_eq!(cpu.get_q(0), u128::MAX);
        }
    }

    #[test]
    fn reserved_and_neighbor_opcodes_leave_destination_untouched() {
        let mut cpu = CpuState::default();
        cpu.set_q(0, u128::MAX);
        for word in [
            0x2ee0_8c00, // register CMEQ .1d
            0x0ee0_9800, // zero CMEQ .1d
            0x2ee0_b800, // NEG .1d
            0x2ea0_5800, // NOT size field is not variable
            0x4e20_8c00, // CMTST, not CMEQ
            0x2e20_7800, // SQNEG, not NEG
            0x0e20_5800, // CNT, not NOT
        ] {
            assert_eq!(cpu.vector_misc(word), None, "{word:#010x}");
            assert_eq!(cpu.get_q(0), u128::MAX);
        }
    }
}
