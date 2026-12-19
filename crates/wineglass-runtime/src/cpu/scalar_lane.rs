//! Scalar Advanced SIMD operations taking one indexed vector element.
use super::CpuState;

impl CpuState {
    /// Copy exactly one vector lane to a scalar SIMD&FP destination.
    pub(super) fn scalar_lane(&mut self, w: u32) -> Option<()> {
        // Unlike the vector DUP encoding (0x0e/0x4e), this is scalar 0x5e.
        // imm5[20:16], Rn[9:5], and Rd[4:0] are the only variable fields.
        if w & 0xffe0_fc00 != 0x5e00_0400 {
            return None;
        }
        let imm5 = (w >> 16) & 31;
        let size = imm5.trailing_zeros();
        if size > 3 {
            // imm5 == x0000 is unallocated, not an element of width 128.
            return None;
        }
        let width = 8 << size;
        let index = imm5 >> (size + 1);
        let source = self.get_q(((w >> 5) & 31) as usize);
        let scalar = (source >> (index * width)) & ((1u128 << width) - 1);
        // Read before writing in case Rn == Rd. Scalar writes also clear
        // all remaining bits in the destination architectural Q register.
        self.set_q((w & 31) as usize, scalar);
        Some(())
    }
}

impl CpuState {
    /// Scalar floating multiply (optionally fused add/subtract) by one SIMD lane.
    #[inline]
    pub(super) fn scalar_mul_by_element(&mut self, w: u32) -> Option<()> {
        // Scalar Advanced SIMD: 0101_1111, not scalar FP three-source 0001_1111.
        // Match sz (S/D) and the operation, leaving H, L, Rm, Rn and Rd free.
        let op = w & 0xffc0_f400;
        let double = match op {
            0x5f80_1000 | 0x5f80_5000 | 0x5f80_9000 => false,
            0x5fc0_1000 | 0x5fc0_5000 | 0x5fc0_9000 if w & (1 << 21) == 0 => true,
            _ => return None,
        };
        let rd = (w & 31) as usize;
        let rn = ((w >> 5) & 31) as usize;
        let rm = ((w >> 16) & 31) as usize;
        let h = (w >> 11) & 1;
        let l = (w >> 21) & 1;
        let source = self.get_q(rm);
        let arithmetic = op & 0xf000;

        let result = if double {
            let a = f64::from_bits(self.fp[rn]);
            let b = f64::from_bits((source >> (64 * h)) as u64);
            let d = f64::from_bits(self.fp[rd]);
            let result = match arithmetic {
                0x1000 => a.mul_add(b, d),
                0x5000 => (-a).mul_add(b, d),
                _ => a * b,
            };
            u128::from(result.to_bits())
        } else {
            let a = f32::from_bits(self.fp[rn] as u32);
            let b = f32::from_bits((source >> (32 * ((h << 1) | l))) as u32);
            let d = f32::from_bits(self.fp[rd] as u32);
            let result = match arithmetic {
                0x1000 => a.mul_add(b, d),
                0x5000 => (-a).mul_add(b, d),
                _ => a * b,
            };
            u128::from(result.to_bits())
        };
        // Scalar writes clear the rest of the architectural SIMD register.
        self.set_q(rd, result);
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scalar_indexed_fmul_selects_all_single_precision_lanes_in_a_high_register() {
        let lanes = [1f32, -2.0, 3.0, -4.0];
        let input = lanes
            .into_iter()
            .enumerate()
            .fold(0u128, |v, (i, n)| v | (u128::from(n.to_bits()) << (32 * i)));
        let mut cpu = CpuState::default();
        for index in 0..4 {
            cpu.set_q(31, input);
            cpu.set_q(3, (u128::MAX << 32) | u128::from(2f32.to_bits()));
            // FMUL S31, S3, V31.S[index]; Rd and Rm alias.
            let word = 0x5f9f_907f | ((index & 1) << 21) | ((index & 2) << 10);
            assert_eq!(cpu.scalar_mul_by_element(word), Some(()));
            assert_eq!(
                cpu.get_q(31),
                u128::from((2.0 * lanes[index as usize]).to_bits())
            );
        }
    }

    #[test]
    fn scalar_indexed_double_fmla_preserves_the_aliased_operand_and_fuses() {
        let mut cpu = CpuState::default();
        let a = 1.0 + f64::EPSILON;
        let b = a;
        let accumulator = -(1.0 + 2.0 * f64::EPSILON);
        cpu.set_q(3, u128::from(a.to_bits()));
        cpu.set_q(
            31,
            u128::from(accumulator.to_bits()) | (u128::from(b.to_bits()) << 64),
        );
        // FMLA D31, D3, V31.D[1].
        assert_eq!(cpu.scalar_mul_by_element(0x5fdf_187f), Some(()));
        assert_eq!(
            cpu.get_q(31),
            u128::from(a.mul_add(b, accumulator).to_bits())
        );
        assert_ne!(cpu.get_q(31), 0);
    }

    #[test]
    fn scalar_mov_observed_alias_reads_lane_before_overwriting_same_register() {
        let mut cpu = CpuState::default();
        cpu.set_q(1, 0xffff_ffff_ffff_ffff_89ab_cdef_1234_5678);
        assert_eq!(cpu.scalar_lane(0x5e0c_0421), Some(()));
        assert_eq!(cpu.get_q(1), 0x89ab_cdef);
    }

    #[test]
    fn scalar_dup_copies_all_valid_lanes_and_zero_extends_every_width() {
        let source: [u8; 16] = std::array::from_fn(|i| 0x80 + i as u8);
        let mut cpu = CpuState::default();
        cpu.set_q(31, u128::from_le_bytes(source));
        for size in 0..4 {
            let bytes = 1usize << size;
            for index in 0..16 / bytes {
                let imm5 = (index << (size + 1)) | (1 << size);
                let word = 0x5e00_0400 | ((imm5 as u32) << 16) | (31 << 5) | 27;
                cpu.set_q(27, u128::MAX);
                assert_eq!(cpu.scalar_lane(word), Some(()), "{word:#010x}");
                let mut expected = [0; 16];
                expected[..bytes].copy_from_slice(&source[index * bytes..(index + 1) * bytes]);
                assert_eq!(cpu.get_q(27), u128::from_le_bytes(expected));
                assert_eq!(cpu.get_q(31), u128::from_le_bytes(source));
            }
        }
    }

    #[test]
    fn scalar_dup_rejects_reserved_and_other_copy_encodings_without_writing() {
        let mut cpu = CpuState::default();
        cpu.set_q(1, u128::MAX);
        for word in [
            0x5e00_0421, // imm5 00000
            0x5e10_0421, // imm5 10000
            0x4e0c_0421, // vector DUP
            0x5e0c_0c21, // different low opcode
        ] {
            assert_eq!(cpu.scalar_lane(word), None);
            assert_eq!(cpu.get_q(1), u128::MAX);
        }
    }
}
