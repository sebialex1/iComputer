//! Fixed-mode AdvSIMD rounding to integral f32 or f64 lanes.

use super::CpuState;

#[derive(Clone, Copy)]
enum Rounding {
    NearestEven,
    Floor,
    Ceil,
    Truncate,
    NearestAway,
}

impl CpuState {
    #[inline]
    pub(super) fn vector_round(&mut self, w: u32) -> Option<()> {
        // Ignore Q, the f32/f64 size bit, and the two register fields only.
        // Leave FP16 and FPCR-selected FRINTI/FRINTX to a future implementation.
        let mode = match w & 0xbfbf_fc00 {
            0x0e21_8800 => Rounding::NearestEven, // FRINTN
            0x0e21_9800 => Rounding::Floor,       // FRINTM
            0x0ea1_8800 => Rounding::Ceil,        // FRINTP
            0x0ea1_9800 => Rounding::Truncate,    // FRINTZ
            0x2e21_8800 => Rounding::NearestAway, // FRINTA
            _ => return None,
        };
        let wide = w & (1 << 30) != 0;
        let double = w & (1 << 22) != 0;
        if double && !wide {
            return None; // No .1D encoding.
        }
        let source = self.get_q(((w >> 5) & 31) as usize);
        let mut result = 0u128;
        if double {
            result = u128::from(mode.round_f64(source as u64))
                | (u128::from(mode.round_f64((source >> 64) as u64)) << 64);
        } else {
            for lane in 0..if wide { 4 } else { 2 } {
                let shift = 32 * lane;
                result |= u128::from(mode.round_f32((source >> shift) as u32)) << shift;
            }
        }
        self.set_q((w & 31) as usize, result);
        Some(())
    }
}

impl Rounding {
    // Match the interpreter's default FP environment: preserve the NaN sign
    // and payload, quiet signaling NaNs, and do not model FPSR exception flags.
    fn round_f32(self, bits: u32) -> u32 {
        if bits & 0x7fff_ffff > 0x7f80_0000 {
            return bits | 0x0040_0000;
        }
        let value = f32::from_bits(bits);
        match self {
            Self::NearestEven => value.round_ties_even(),
            Self::Floor => value.floor(),
            Self::Ceil => value.ceil(),
            Self::Truncate => value.trunc(),
            Self::NearestAway => value.round(),
        }
        .to_bits()
    }

    fn round_f64(self, bits: u64) -> u64 {
        if bits & 0x7fff_ffff_ffff_ffff > 0x7ff0_0000_0000_0000 {
            return bits | 0x0008_0000_0000_0000;
        }
        let value = f64::from_bits(bits);
        match self {
            Self::NearestEven => value.round_ties_even(),
            Self::Floor => value.floor(),
            Self::Ceil => value.ceil(),
            Self::Truncate => value.trunc(),
            Self::NearestAway => value.round(),
        }
        .to_bits()
    }
}

#[cfg(test)]
mod tests {
    use crate::{CpuState, ExecError, GuestMemory, Machine, StubRegistry};

    fn machine_with_word(word: u32) -> Machine {
        let pc = 0x1000;
        let mut memory = GuestMemory::new();
        memory.map_region(pc, 4);
        memory.write_u32(pc, word).unwrap();
        Machine::new(
            CpuState::new(pc, 0x2000),
            memory,
            StubRegistry::new(),
            vec![],
        )
    }

    fn singles(lanes: [f32; 4]) -> u128 {
        u128::from(lanes[0].to_bits())
            | (u128::from(lanes[1].to_bits()) << 32)
            | (u128::from(lanes[2].to_bits()) << 64)
            | (u128::from(lanes[3].to_bits()) << 96)
    }

    #[test]
    fn exact_frintm_floors_all_four_lanes() {
        let mut m = machine_with_word(0x4e21_9802); // FRINTM V2.4S, V0.4S.
        m.cpu.set_q(0, singles([-1.25, 1.75, -0.0, 7.0]));
        m.cpu.set_q(2, u128::MAX);
        m.step().unwrap();
        assert_eq!(m.cpu.get_q(2), singles([-2.0, 1.0, -0.0, 7.0]));
        assert_eq!(m.cpu.get_q(0), singles([-1.25, 1.75, -0.0, 7.0]));
    }

    #[test]
    fn fixed_rounding_modes_distinguish_ties_and_clear_upper_lanes() {
        for (word, expected) in [
            (0x0e21_8820, [-2.0, 2.0]), // FRINTN V0.2S, V1.2S.
            (0x0ea1_8820, [-2.0, 3.0]), // FRINTP V0.2S, V1.2S.
            (0x0e21_9820, [-3.0, 2.0]), // FRINTM V0.2S, V1.2S.
            (0x0ea1_9820, [-2.0, 2.0]), // FRINTZ V0.2S, V1.2S.
            (0x2e21_8820, [-3.0, 3.0]), // FRINTA V0.2S, V1.2S.
        ] {
            let mut m = machine_with_word(word);
            m.cpu.set_q(1, singles([-2.5, 2.5, 12.5, -12.5]));
            m.cpu.set_q(0, u128::MAX);
            m.step().unwrap();
            assert_eq!(
                m.cpu.get_q(0),
                singles([expected[0], expected[1], 0.0, 0.0])
            );
        }
    }

    #[test]
    fn aliasing_double_lanes_preserve_infinity_and_quiet_nan_payload() {
        let mut m = machine_with_word(0x4e61_9800); // FRINTM V0.2D, V0.2D.
        m.cpu.set_q(0, 0xfff0_0000_0000_0123_7ff0_0000_0000_0000);
        m.step().unwrap();
        assert_eq!(m.cpu.get_q(0), 0xfff8_0000_0000_0123_7ff0_0000_0000_0000);

        let mut m = machine_with_word(0x4e61_9840); // FRINTM V0.2D, V2.2D.
        m.cpu.set_q(
            2,
            u128::from((-1.25f64).to_bits()) | (u128::from(2.75f64.to_bits()) << 64),
        );
        m.step().unwrap();
        assert_eq!(
            m.cpu.get_q(0),
            u128::from((-2.0f64).to_bits()) | (u128::from(2.0f64.to_bits()) << 64)
        );
    }

    #[test]
    fn unsupported_precision_or_rounding_environment_is_not_misdecoded() {
        for word in [
            0x0e61_9800, // unallocated FRINTM .1D
            0x4e79_9800, // FRINTM .8H, needs half-precision support
            0x6e21_9800, // FRINTX .4S, needs FPCR/FPSR
            0x6ea1_9800, // FRINTI .4S, needs FPCR
        ] {
            let mut m = machine_with_word(word);
            m.cpu.set_q(0, u128::MAX);
            assert!(
                matches!(m.step(), Err(ExecError::UnsupportedInstruction { word: w, .. }) if w == word)
            );
            assert_eq!(m.cpu.get_q(0), u128::MAX);
        }
    }
}
