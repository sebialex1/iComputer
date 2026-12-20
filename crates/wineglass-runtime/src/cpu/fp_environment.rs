//! Guest FP control/status for scalar FRINTX/FRINTI, comparisons against zero,
//! and packed square root. Other FP operations still use their existing
//! default behavior. Traps, FP16, and Armv9 alternate handling aren't modeled.

mod vector;

use super::CpuState;

const FPCR_RMODE: u32 = 3 << 22;
const FPCR_FZ: u32 = 1 << 24;
const FPCR_DN: u32 = 1 << 25;
const FPCR_IMPLEMENTED: u32 = FPCR_RMODE | FPCR_FZ | FPCR_DN;
const FPSR_WRITABLE: u32 = 0xf800_009f;
const IOC: u32 = 1 << 0;
const IXC: u32 = 1 << 4;
const IDC: u32 = 1 << 7;

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct FpEnvironment {
    control: u32,
    status: u32,
}

impl FpEnvironment {
    pub(super) fn round_to_integral(&mut self, bits: u64, double: bool, exact: bool) -> u64 {
        let (sign, infinity, quiet, min_normal) = if double {
            (1 << 63, 0x7ff0_0000_0000_0000, 1 << 51, 1 << 52)
        } else {
            (1 << 31, 0x7f80_0000, 1 << 22, 1 << 23)
        };
        let magnitude = bits & !sign;
        if magnitude > infinity {
            if bits & quiet == 0 {
                self.status |= IOC;
            }
            return if self.control & FPCR_DN != 0 {
                infinity | quiet
            } else {
                bits | quiet
            };
        }
        if magnitude == 0 || magnitude == infinity {
            return bits;
        }
        if magnitude < min_normal && self.control & FPCR_FZ != 0 {
            self.status |= IDC;
            return bits & sign;
        }

        // Every f32 converts exactly to f64; rounding to an integral value
        // does not require more significant bits than the source had.
        let raw = if double {
            f64::from_bits(bits)
        } else {
            f64::from(f32::from_bits(bits as u32))
        };
        let result = match (self.control & FPCR_RMODE) >> 22 {
            0 => raw.round_ties_even(),
            1 => raw.ceil(),
            2 => raw.floor(),
            _ => raw.trunc(),
        };
        if exact && raw != result {
            self.status |= IXC;
        }
        if double {
            result.to_bits()
        } else {
            u64::from((result as f32).to_bits())
        }
    }
}

impl CpuState {
    pub(super) fn fp_system_register(&mut self, w: u32) -> Option<()> {
        let rt = w & 31;
        match w & 0xffff_ffe0 {
            0xd51b_4400 => self.fp_environment.control = self.read(rt) as u32 & FPCR_IMPLEMENTED,
            0xd51b_4420 => self.fp_environment.status = self.read(rt) as u32 & FPSR_WRITABLE,
            0xd53b_4400 => self.write(rt, u64::from(self.fp_environment.control)),
            0xd53b_4420 => self.write(rt, u64::from(self.fp_environment.status)),
            _ => return None,
        }
        Some(())
    }

    pub(super) fn scalar_frint_dynamic(&mut self, w: u32) -> Option<()> {
        let exact = match w & 0xffbf_fc00 {
            0x1e27_4000 => true,  // FRINTX S/D.
            0x1e27_c000 => false, // FRINTI S/D.
            _ => return None,
        };
        let rn = ((w >> 5) & 31) as usize;
        let double = w & (1 << 22) != 0;
        let bits = if double {
            self.fp[rn]
        } else {
            u64::from(self.fp[rn] as u32)
        };
        let result = self.fp_environment.round_to_integral(bits, double, exact);
        self.set_q((w & 31) as usize, u128::from(result));
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use crate::{CpuState, ExecError, GuestMemory, Machine, StubRegistry};

    fn machine_with_code(words: &[u32]) -> Machine {
        let pc = 0x1000;
        let mut memory = GuestMemory::new();
        memory.map_region(pc, words.len() as u64 * 4);
        for (i, &word) in words.iter().enumerate() {
            memory.write_u32(pc + (i as u64) * 4, word).unwrap();
        }
        Machine::new(CpuState::new(pc, 0), memory, StubRegistry::new(), vec![])
    }

    fn singles(lanes: [u32; 4]) -> u128 {
        u128::from_le_bytes(
            [
                lanes[0].to_le_bytes(),
                lanes[1].to_le_bytes(),
                lanes[2].to_le_bytes(),
                lanes[3].to_le_bytes(),
            ]
            .concat()
            .try_into()
            .unwrap(),
        )
    }

    #[test]
    fn exact_audio_frintx_rounds_ties_even_and_accumulates_inexact() {
        let mut m = machine_with_code(&[
            0x1e27_4000, // FRINTX S0,S0
            0xd53b_4422, // MRS X2,FPSR
            0x1e27_4000, // FRINTX S0,S0
            0xd53b_4423, // MRS X3,FPSR
        ]);
        m.cpu
            .set_q(0, (u128::MAX << 32) | u128::from(2.5f32.to_bits()));
        m.step().unwrap();
        assert_eq!(m.cpu.get_q(0), u128::from(2.0f32.to_bits()));
        m.step().unwrap();
        assert_eq!(m.cpu.x[2], 0x10);
        m.step().unwrap();
        m.step().unwrap();
        assert_eq!(
            m.cpu.x[3], 0x10,
            "an exact result does not clear a prior IXC"
        );
    }

    #[test]
    fn installed_fpcr_rounding_applies_to_frintx_and_frinti_at_both_widths() {
        for (mode, positive, negative) in [
            (0, 2.0f32, -2.0f64),
            (1, 3.0, -2.0),
            (2, 2.0, -3.0),
            (3, 2.0, -2.0),
        ] {
            let word = 0x1e67_c021; // FRINTI D1,D1
            let mut m = machine_with_code(&[
                0xd51b_4409, // MSR FPCR,X9
                0x1e27_4000, // FRINTX S0,S0
                0xd51b_443f, // MSR FPSR,XZR
                word,
                0xd53b_4402, // MRS X2,FPCR
                0xd53b_4423, // MRS X3,FPSR
            ]);
            m.cpu.x[9] = mode << 22;
            m.cpu.set_q(0, u128::from(2.5f32.to_bits()));
            m.cpu
                .set_q(1, (u128::MAX << 64) | u128::from((-2.5f64).to_bits()));
            for _ in 0..6 {
                m.step().unwrap();
            }
            assert_eq!(m.cpu.get_q(0), u128::from(positive.to_bits()));
            assert_eq!(m.cpu.get_q(1), u128::from(negative.to_bits()));
            assert_eq!(m.cpu.x[2], mode << 22);
            assert_eq!(m.cpu.x[3], 0, "FRINTI does not set IXC");
        }
    }

    #[test]
    fn narrower_fp_environment_tracks_invalid_input_and_flush_only_when_enabled() {
        let mut m = machine_with_code(&[
            0x1e27_c000, // FRINTI S0,S0
            0xd53b_4422, // MRS X2,FPSR
            0xd51b_4409, // MSR FPCR,X9
            0x1e27_4000, // FRINTX S0,S0
            0x1e27_4021, // FRINTX S1,S1
            0xd53b_4423, // MRS X3,FPSR
            0x1ee7_4000, // FRINTX H0,H0, unsupported FP16
        ]);
        m.cpu.set_q(0, 0xff80_0043); // signaling NaN with sign/payload
        m.step().unwrap();
        assert_eq!(m.cpu.get_q(0), 0xffc0_0043);
        m.step().unwrap();
        assert_eq!(m.cpu.x[2], 1); // IOC even in FRINTI.
        m.cpu.x[9] = (1 << 25) | (1 << 24) | (2 << 22); // DN, FZ, toward -infinity.
        m.cpu.set_q(1, 0x8000_0001); // negative smallest subnormal
        for _ in 0..4 {
            m.step().unwrap();
        }
        assert_eq!(m.cpu.get_q(0), 0x7fc0_0000); // Default NaN.
        assert_eq!(m.cpu.get_q(1), 0x8000_0000); // Input flushed to -0, then exact.
        assert_eq!(m.cpu.x[3], 0x81); // Sticky IOC and IDC, no IXC.
        assert!(matches!(
            m.step(),
            Err(ExecError::UnsupportedInstruction {
                word: 0x1ee7_4000,
                ..
            })
        ));
    }

    #[test]
    fn actual_vector_orr_immediate_merges_instead_of_overwriting_and_bic_clears_bits() {
        let mut m = machine_with_code(&[
            0x4f00_1440, // ORR V0.4S,#2
            0x2f00_b481, // BIC V1.4H,#4,LSL #8
        ]);
        m.cpu.set_q(0, singles([0xa0, 1, 2, 0xb7]));
        m.cpu.set_q(1, 0xffff_ffff_ffff_ffff_0102_ffff_04ff_f604);
        m.step().unwrap();
        assert_eq!(m.cpu.get_q(0), singles([0xa2, 3, 2, 0xb7]));
        m.step().unwrap();
        assert_eq!(m.cpu.get_q(1), 0x0102_fbff_00ff_f204);
    }

    #[test]
    fn exact_audio_vector_mvn_and_cmeq_zero_follow_bitwise_and_lane_rules() {
        let mut m = machine_with_code(&[
            0x6e20_5a35, // MVN V21.16B,V17.16B
            0x4ea0_9ad6, // CMEQ V22.4S,V22.4S,#0
        ]);
        m.cpu.set_q(17, 0x1122_3344_5566_7788_99aa_bbcc_ddee_ff00);
        m.cpu.set_q(22, singles([17, 0, u32::MAX, 0]));
        m.step().unwrap();
        assert_eq!(m.cpu.get_q(21), 0xeedd_ccbb_aa99_8877_6655_4433_2211_00ff);
        m.step().unwrap();
        assert_eq!(m.cpu.get_q(22), singles([0, u32::MAX, 0, u32::MAX]));
    }
}
