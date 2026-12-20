//! Narrow routing for already-supported scalar FP encodings.

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum ScalarFpRoute {
    Scalar,
    Fused,
    Fallback,
}

#[inline]
pub(super) fn scalar_fp_route(word: u32) -> ScalarFpRoute {
    // Limit this bypass to already-supported S/D encodings. In particular,
    // the scalar forms of Advanced SIMD use 0x5e/0x7e and 0x5f/0x7f.
    match word & 0xff80_0000 {
        0x1f00_0000 => ScalarFpRoute::Fused,
        0x1e00_0000
            if (word & 0x0020_0c00 == 0x0020_0800 && (word >> 12) & 15 <= 8)
                || word & 0x003e_7c00 == 0x0020_4000 =>
        {
            // Allocated scalar two-source operations 0..=8, or the four
            // unary FMOV/FABS/FNEG/FSQRT operations.
            ScalarFpRoute::Scalar
        }
        _ => ScalarFpRoute::Fallback,
    }
}

#[cfg(test)]
mod tests {
    use super::{scalar_fp_route, ScalarFpRoute::*};

    #[test]
    fn supported_scalar_arithmetic_uses_exact_early_route() {
        for word in [
            0x1e21_0804, // FMUL S4,S0,S1
            0x1e63_0844, // FMUL D4,D2,D3
            0x1e21_4085, // FNEG S5,S4
            0x1e61_4085, // FNEG D5,D4
            0x1e21_2804, // FADD S4,S0,S1
            0x1e21_1804, // FDIV S4,S0,S1
            0x1e21_8804, // FNMUL S4,S0,S1
        ] {
            assert_eq!(
                scalar_fp_route(word),
                Scalar,
                "expected early route for {word:#010x}"
            );
        }
        for word in [0x1f01_1404, 0x1f63_1444, 0x1f23_9444] {
            assert_eq!(
                scalar_fp_route(word),
                Fused,
                "expected early route for {word:#010x}"
            );
        }
    }

    #[test]
    fn unsupported_and_advsimd_forms_never_enter_early_scalar_route() {
        for word in [
            0x4ea0_c844, // Advanced SIMD FCMGT #0.
            0x5ee0_c844, // Scalar form of Advanced SIMD, not scalar FP.
            0x5f01_1404, // Advanced SIMD prefix, fused-looking low bits.
            0x7f63_1444,
            0x1ea1_0804, // Reserved precision in two-source class.
            0x1ee1_0804, // FP16 (not part of this fast path).
            0x1e21_9804, // Reserved operation in two-source class.
            0x1fc1_1404, // FP16 fused (not modeled by this handler).
            0x9e62_0020, // Scalar integer-to-FP conversion not selected.
            0x1e27_4000, // Existing FPCR-sensitive FRINTX stays on old route.
            0xd65f_03c0, // RET.
        ] {
            assert_eq!(
                scalar_fp_route(word),
                Fallback,
                "unexpected early route for {word:#010x}"
            );
        }
    }
}

#[cfg(test)]
mod equivalence_tests {
    use super::{scalar_fp_route, ScalarFpRoute};
    use crate::{CpuState, GuestMemory, Machine, StubRegistry};

    #[test]
    fn early_scalar_fp_matches_the_existing_full_decoder() {
        let pc = 0x1000;
        let mut fast = Machine::new(
            CpuState::new(pc + 4, 0),
            GuestMemory::new(),
            StubRegistry::new(),
            vec![],
        );
        let mut legacy = Machine::new(
            CpuState::new(pc + 4, 0),
            GuestMemory::new(),
            StubRegistry::new(),
            vec![],
        );
        fast.fast_instruction_slice = true;
        let mut words = Vec::new();
        for cond in 0..16 {
            words.extend([0x54ffffe0 | cond, 0x54000040 | cond]);
            for width in [0, 1 << 22] {
                words.extend([
                    0x1e212000 | width,
                    0x1e202008 | width,
                    0x1e21040a | width | (cond << 12),
                    0x1e210c02 | width | (cond << 12),
                ]);
            }
        }
        for width in [0, 1 << 31] {
            for op in [
                0x2a0103e0, 0x2a1f03e0, 0x2a0003ff, 0x110007ff, 0x714007ff, 0x51000420, 0x31000401,
            ] {
                words.push(op | width);
            }
        }
        let loop_words = words.len();
        for double in [false, true] {
            let ftype = u32::from(double) << 22;
            for (dst, lhs, rhs, acc) in [(7, 0, 1, 2), (0, 0, 1, 2), (1, 0, 1, 2), (2, 0, 1, 2)] {
                for op in 0..=8 {
                    words.push(0x1e20_0800 | ftype | (rhs << 16) | (op << 12) | (lhs << 5) | dst);
                }
                for op in 0..=3 {
                    words.push(0x1e20_4000 | ftype | (op << 15) | (lhs << 5) | dst);
                }
                for high in [0, 1 << 21] {
                    for low in [0, 1 << 15] {
                        words.push(
                            0x1f00_0000
                                | ftype
                                | high
                                | low
                                | (rhs << 16)
                                | (acc << 10)
                                | (lhs << 5)
                                | dst,
                        );
                    }
                }
            }
        }
        let edge_cases = [
            [0x8000_0000_8000_0000, 0, 0x3ff0_0000_3f80_0000], // Signed zero.
            [
                0x7ff8_1234_7fc0_1234,
                0x3ff0_0000_3f80_0000,
                0x4000_0000_4000_0000,
            ], // qNaN payload.
            [0xfff0_0012_ff80_0012, 0x7ff0_0000_7f80_0000, 0], // sNaN/infinity.
            [
                0x3ff0_0000_3f80_0000,
                0x0000_0001_0000_0001,
                0x8000_0000_8000_0000,
            ], // Subnormal.
            [
                0x400a_0000_4050_0000,
                0xbfe0_0000_bf00_0000,
                0x3f90_0000_3c80_0000,
            ],
        ];
        for (i, word) in words.into_iter().enumerate() {
            if i >= loop_words {
                assert_ne!(
                    scalar_fp_route(word),
                    ScalarFpRoute::Fallback,
                    "{word:#010x}"
                );
            }
            for values in edge_cases {
                let mut cpu = CpuState::new(pc + 4, 0x4000);
                cpu.fp[..3].copy_from_slice(&values);
                cpu.x[..3].copy_from_slice(&values);
                cpu.fp_hi.fill(0x1122_3344_5566_7788);
                cpu.x[26] = (1 << 24) | (2 << 22);
                cpu.x[27] = 0x90;
                assert_eq!(cpu.fp_system_register(0xd51b_4400 | 26), Some(()));
                assert_eq!(cpu.fp_system_register(0xd51b_4420 | 27), Some(()));
                (cpu.n, cpu.z, cpu.c, cpu.v) = (true, false, false, true);
                fast.cpu = cpu.clone();
                legacy.cpu = cpu;
                let early = fast.execute(word, pc, pc + 4);
                let reference = legacy.execute_legacy(word, pc, pc + 4);
                assert_eq!(early, reference, "status for {word:#010x}");
                assert!(early.is_ok(), "allocated fast-path word {word:#010x}");
                assert_eq!(fast.cpu.fp, legacy.cpu.fp, "FP bits for {word:#010x}");
                assert_eq!(
                    fast.cpu.fp_hi, legacy.cpu.fp_hi,
                    "FP high bits for {word:#010x}"
                );
                assert_eq!(fast.cpu.pc, legacy.cpu.pc);
                assert_eq!(fast.cpu.sp, legacy.cpu.sp);
                assert_eq!(
                    (fast.cpu.n, fast.cpu.z, fast.cpu.c, fast.cpu.v),
                    (legacy.cpu.n, legacy.cpu.z, legacy.cpu.c, legacy.cpu.v)
                );
                for machine in [&mut fast, &mut legacy] {
                    assert_eq!(machine.cpu.fp_system_register(0xd53b_4400 | 24), Some(()));
                    assert_eq!(machine.cpu.fp_system_register(0xd53b_4420 | 25), Some(()));
                }
                assert_eq!(fast.cpu.x, legacy.cpu.x, "GPR/FPCR/FPSR for {word:#010x}");
            }
        }
    }
}
