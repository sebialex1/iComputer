//! AdvSIMD vector conversions between f32 and f64.

use super::CpuState;

impl CpuState {
    /// FCVTL/FCVTL2 and FCVTN/FCVTN2, single ↔ double. Half-precision and
    /// FCVTXN's rounding-to-odd are distinct encodings, intentionally declined.
    pub(super) fn vector_fp_convert(&mut self, w: u32) -> Option<()> {
        let upper = w & (1 << 30) != 0;
        let rn = ((w >> 5) & 31) as usize;
        let rd = (w & 31) as usize;
        let key = w & 0xbfff_fc00;
        let result = match key {
            0x0e61_7800 => {
                let src = self.get_q(rn);
                let lanes = if upper {
                    (src >> 64) as u64
                } else {
                    src as u64
                };
                u128::from(widen(lanes as u32)) | (u128::from(widen((lanes >> 32) as u32)) << 64)
            }
            0x0e61_6800 => {
                let src = self.get_q(rn);
                let low = narrow(src as u64);
                let high = narrow((src >> 64) as u64);
                let packed = u128::from(low) | (u128::from(high) << 32);
                if upper {
                    u128::from(self.get_q(rd) as u64) | (packed << 64)
                } else {
                    packed
                }
            }
            _ => return None,
        };
        // Read both source lanes and any preserved destination half before
        // writing, including when source and destination are the same register.
        self.set_q(rd, result);
        Some(())
    }
}

fn widen(bits: u32) -> u64 {
    let v = f32::from_bits(bits);
    if v.is_nan() {
        // With default-NaN mode disabled, preserve sign and the payload,
        // shifting it into the wider fraction and quieting signaling NaNs.
        let sign = u64::from(bits & 0x8000_0000) << 32;
        let payload = u64::from(bits & 0x007f_ffff) << 29;
        sign | 0x7ff8_0000_0000_0000 | payload
    } else {
        f64::from(v).to_bits()
    }
}

fn narrow(bits: u64) -> u32 {
    let v = f64::from_bits(bits);
    if v.is_nan() {
        let sign = (bits >> 32) as u32 & 0x8000_0000;
        let payload = ((bits & 0x000f_ffff_ffff_ffff) >> 29) as u32;
        sign | 0x7fc0_0000 | payload
    } else {
        // The interpreter models the usual round-to-nearest-even mode here;
        // it does not track FPCR controls or FPSR exception flags.
        (v as f32).to_bits()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair(low: u64, high: u64) -> u128 {
        u128::from(low) | (u128::from(high) << 64)
    }

    fn singles(low: u32, high: u32) -> u64 {
        u64::from(low) | (u64::from(high) << 32)
    }

    #[test]
    fn vector_fp_convert_observed_fcvtl_widens_both_low_lanes_in_place() {
        let mut cpu = CpuState::new(0, 0);
        cpu.set_q(
            2,
            pair(singles((-1.5f32).to_bits(), 65.25f32.to_bits()), u64::MAX),
        );
        assert_eq!(cpu.vector_fp_convert(0x0e61_7842), Some(())); // FCVTL V2.2D, V2.2S
        assert_eq!(cpu.get_q(2), pair((-1.5f64).to_bits(), 65.25f64.to_bits()));
    }

    #[test]
    fn vector_fp_convert_fcvtl2_uses_the_upper_half_preserving_sign_and_nan_payload() {
        let mut cpu = CpuState::new(0, 0);
        cpu.set_q(1, pair(u64::MAX, singles((-0.0f32).to_bits(), 0xff81_2345)));
        assert_eq!(cpu.vector_fp_convert(0x4e61_7821), Some(())); // FCVTL2 V1.2D, V1.4S
        assert_eq!(
            cpu.get_q(1),
            pair((-0.0f64).to_bits(), 0xfff8_2468_a000_0000)
        );
    }

    #[test]
    fn vector_fp_convert_fcvtn_rounds_ties_to_even_and_clears_the_upper_half() {
        let mut cpu = CpuState::new(0, 0);
        let halfway = 1.0f64 + 2.0f64.powi(-24);
        cpu.set_q(1, pair(halfway.to_bits(), (-0.0f64).to_bits()));
        cpu.set_q(0, u128::MAX);
        assert_eq!(cpu.vector_fp_convert(0x0e61_6820), Some(())); // FCVTN V0.2S, V1.2D
        assert_eq!(
            cpu.get_q(0),
            pair(singles(1.0f32.to_bits(), (-0.0f32).to_bits()), 0)
        );
    }

    #[test]
    fn vector_fp_convert_fcvtn2_preserves_low_half_even_when_the_register_aliases() {
        let mut cpu = CpuState::new(0, 0);
        let low = 1.5f64.to_bits();
        cpu.set_q(2, pair(low, 0xfff1_2345_0000_0000));
        assert_eq!(cpu.vector_fp_convert(0x4e61_6842), Some(())); // FCVTN2 V2.4S, V2.2D
        assert_eq!(
            cpu.get_q(2),
            pair(low, singles(1.5f32.to_bits(), 0xffc9_1a28))
        );
    }

    #[test]
    fn vector_fp_convert_declines_half_and_round_to_odd_encodings() {
        let mut cpu = CpuState::new(0, 0);
        cpu.set_q(2, u128::MAX);
        for w in [
            0x0e21_7842, // FCVTL from half-precision.
            0x4e21_6842, // FCVTN2 to half-precision.
            0x2e61_6842, // FCVTXN, round-to-odd, not FCVTN.
            0x0e61_7442, // Adjacent encoding.
        ] {
            assert_eq!(cpu.vector_fp_convert(w), None, "{w:#010x}");
            assert_eq!(cpu.get_q(2), u128::MAX);
        }
    }
}
