//! Packed square root and floating-point compares against zero.

use super::{CpuState, FpEnvironment, FPCR_DN, FPCR_FZ, FPCR_RMODE, IDC, IOC, IXC};
use std::cmp::Ordering;

#[derive(Clone, Copy)]
enum Operation {
    Greater,
    GreaterEqual,
    Equal,
    LessEqual,
    Less,
    Sqrt,
}

#[derive(Clone, Copy)]
struct Format {
    sign: u64,
    infinity: u64,
    fraction_bits: u32,
    bias: i32,
}

impl Format {
    const SINGLE: Self = Self {
        sign: 1 << 31,
        infinity: 0x7f80_0000,
        fraction_bits: 23,
        bias: 127,
    };
    const DOUBLE: Self = Self {
        sign: 1 << 63,
        infinity: 0x7ff0_0000_0000_0000,
        fraction_bits: 52,
        bias: 1023,
    };

    fn quiet(self) -> u64 {
        1 << (self.fraction_bits - 1)
    }

    fn default_nan(self) -> u64 {
        self.infinity | self.quiet()
    }

    // Input is positive and finite. Return a significand and the power
    // of two multiplying it; the implicit leading bit is absent for subnormals.
    fn components(self, bits: u64) -> (u128, i32) {
        let hidden = 1u64 << self.fraction_bits;
        let fraction = bits & (hidden - 1);
        let exponent = (bits >> self.fraction_bits) as i32;
        let significand = if exponent == 0 {
            fraction
        } else {
            fraction | hidden
        };
        (
            u128::from(significand),
            exponent.max(1) - self.bias - self.fraction_bits as i32,
        )
    }

    fn sqrt_nearest(self, bits: u64) -> u64 {
        if self.fraction_bits == 23 {
            u64::from(f32::from_bits(bits as u32).sqrt().to_bits())
        } else {
            f64::from_bits(bits).sqrt().to_bits()
        }
    }

    fn cmp_square_to_input(self, root: u64, input: u64) -> Ordering {
        let (a, ea) = self.components(root);
        let (b, eb) = self.components(input);
        // An IEEE significand is at most 53 bits; its exact square fits in
        // u128. Compare exact scaled integers without rounding a floating
        // multiply (which can miss IXC or choose the wrong adjacent value).
        let a = a * a;
        let na = 128 - a.leading_zeros();
        let nb = 128 - b.leading_zeros();
        (2 * ea + na as i32)
            .cmp(&(eb + nb as i32))
            .then_with(|| (a << nb.saturating_sub(na)).cmp(&(b << na.saturating_sub(nb))))
    }
}

impl FpEnvironment {
    fn flush_fp_subnormal(&mut self, bits: u64, format: Format) -> u64 {
        let magnitude = bits & !format.sign;
        if magnitude != 0 && magnitude < (1 << format.fraction_bits) && self.control & FPCR_FZ != 0
        {
            self.status |= IDC;
            bits & format.sign
        } else {
            bits
        }
    }

    fn vector_sqrt_lane(&mut self, bits: u64, format: Format) -> u64 {
        let bits = self.flush_fp_subnormal(bits, format);
        let magnitude = bits & !format.sign;
        if magnitude > format.infinity {
            if bits & format.quiet() == 0 {
                self.status |= IOC;
            }
            return if self.control & FPCR_DN != 0 {
                format.default_nan()
            } else {
                bits | format.quiet()
            };
        }
        if magnitude == 0 {
            return bits;
        }
        if bits & format.sign != 0 {
            self.status |= IOC;
            return format.default_nan();
        }
        if magnitude == format.infinity {
            return bits;
        }

        let nearest = format.sqrt_nearest(bits);
        let order = format.cmp_square_to_input(nearest, bits);
        if !order.is_eq() {
            self.status |= IXC;
        }
        match ((self.control & FPCR_RMODE) >> 22, order) {
            (1, Ordering::Less) => nearest + 1,
            (2 | 3, Ordering::Greater) => nearest - 1,
            _ => nearest,
        }
    }

    fn compare_fp_zero(&mut self, bits: u64, format: Format, op: Operation) -> bool {
        let bits = self.flush_fp_subnormal(bits, format);
        let magnitude = bits & !format.sign;
        if magnitude > format.infinity {
            // Equality is quiet; ordered inequalities signal on either NaN.
            if !matches!(op, Operation::Equal) || bits & format.quiet() == 0 {
                self.status |= IOC;
            }
            return false;
        }
        let zero = magnitude == 0;
        let negative = bits & format.sign != 0;
        match op {
            Operation::Greater => !negative && !zero,
            Operation::GreaterEqual => !negative || zero,
            Operation::Equal => zero,
            Operation::LessEqual => negative || zero,
            Operation::Less => negative && !zero,
            Operation::Sqrt => unreachable!(),
        }
    }
}

impl CpuState {
    pub(in crate::cpu) fn fp_vector_unary(&mut self, w: u32) -> Option<()> {
        let scalar = w & 0xdf00_0000 == 0x5e00_0000;
        let key = (w & 0xbfbf_fc00) & if scalar { !(1 << 28) } else { u32::MAX };
        let op = match key {
            0x0ea0_c800 => Operation::Greater,         // FCMGT.
            0x2ea0_c800 => Operation::GreaterEqual,    // FCMGE.
            0x0ea0_d800 => Operation::Equal,           // FCMEQ.
            0x2ea0_d800 => Operation::LessEqual,       // FCMLE.
            0x0ea0_e800 => Operation::Less,            // FCMLT.
            0x2ea1_f800 if !scalar => Operation::Sqrt, // Vector FSQRT (scalar has a different encoding).
            _ => return None,
        };
        let double = w & (1 << 22) != 0;
        let q = w & (1 << 30) != 0;
        if double && !q {
            return None;
        }
        let (format, width) = if double {
            (Format::DOUBLE, 64)
        } else {
            (Format::SINGLE, 32)
        };
        let bits = if scalar {
            width
        } else if q {
            128
        } else {
            64
        };
        let lane_mask = (1u128 << width) - 1;
        let src = self.get_q(((w >> 5) & 31) as usize);
        let mut result = 0u128;
        for shift in (0..bits).step_by(width) {
            let input = ((src >> shift) & lane_mask) as u64;
            let lane = if matches!(op, Operation::Sqrt) {
                u128::from(self.fp_environment.vector_sqrt_lane(input, format))
            } else if self.fp_environment.compare_fp_zero(input, format, op) {
                lane_mask
            } else {
                0
            };
            result |= lane << shift;
        }
        self.set_q((w & 31) as usize, result);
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
        lanes
            .into_iter()
            .enumerate()
            .fold(0, |v, (i, x)| v | (u128::from(x) << (32 * i)))
    }

    fn doubles(lo: u64, hi: u64) -> u128 {
        u128::from(lo) | (u128::from(hi) << 64)
    }

    #[test]
    fn exact_audio_compare_sqrt_and_mask_select_only_positive_lanes() {
        let mut m = machine_with_code(&[
            0x4ea0_c844, // FCMGT V4.4S,V2.4S,#0.0
            0x6ea1_f842, // FSQRT V2.4S,V2.4S
            0x4e24_1c42, // AND V2.16B,V2.16B,V4.16B
        ]);
        m.cpu.set_q(
            2,
            singles([
                16f32.to_bits(),
                (-1f32).to_bits(),
                (-0f32).to_bits(),
                0x7fc0_0001,
            ]),
        );
        m.step().unwrap();
        assert_eq!(m.cpu.get_q(4), singles([u32::MAX, 0, 0, 0]));
        m.step().unwrap();
        assert_eq!(
            m.cpu.get_q(2),
            singles([4f32.to_bits(), 0x7fc0_0000, (-0f32).to_bits(), 0x7fc0_0001])
        );
        m.step().unwrap();
        assert_eq!(m.cpu.get_q(2), u128::from(4f32.to_bits()));
    }

    #[test]
    fn compare_zero_orders_signed_lanes_and_clears_the_unused_destination() {
        for (word, expected) in [
            (0x0ea0_c822, [0, 0]),               // FCMGT V2.2S,V1.2S,#0.0
            (0x2ea0_c822, [0, u32::MAX]),        // FCMGE
            (0x0ea0_d822, [0, u32::MAX]),        // FCMEQ
            (0x2ea0_d822, [u32::MAX, u32::MAX]), // FCMLE
            (0x0ea0_e822, [u32::MAX, 0]),        // FCMLT
        ] {
            let mut m = machine_with_code(&[word]);
            m.cpu.set_q(
                1,
                singles([(-1f32).to_bits(), (-0f32).to_bits(), u32::MAX, u32::MAX]),
            );
            m.cpu.set_q(2, u128::MAX);
            m.step().unwrap();
            assert_eq!(m.cpu.get_q(2), singles([expected[0], expected[1], 0, 0]));
        }

        let mut m = machine_with_code(&[
            0x5ee0_d820, // FCMEQ D0,D1,#0.0
            0x4ee0_e820, // FCMLT V0.2D,V1.2D,#0.0
        ]);
        m.cpu
            .set_q(1, doubles((-0.0f64).to_bits(), f64::NEG_INFINITY.to_bits()));
        m.step().unwrap();
        assert_eq!(m.cpu.get_q(0), u128::from(u64::MAX));
        m.step().unwrap();
        assert_eq!(m.cpu.get_q(0), doubles(0, u64::MAX));
    }

    #[test]
    fn compare_zero_is_unordered_for_nan_but_only_ordered_inequalities_signal_quiet_nan() {
        let mut m = machine_with_code(&[
            0x0ea0_d822, // FCMEQ V2.2S,V1.2S,#0.0
            0xd53b_4422, // MRS X2,FPSR
            0x0ea0_c822, // FCMGT V2.2S,V1.2S,#0.0
            0xd53b_4423, // MRS X3,FPSR
            0xd51b_443f, // MSR FPSR,XZR
            0x5ea0_d820, // FCMEQ S0,S1,#0.0
            0xd53b_4424, // MRS X4,FPSR
        ]);
        m.cpu.set_q(1, singles([0x7fc0_0001, 0, 0, 0]));
        m.step().unwrap();
        assert_eq!(m.cpu.get_q(2), singles([0, u32::MAX, 0, 0]));
        m.step().unwrap();
        assert_eq!(m.cpu.x[2], 0);
        m.step().unwrap();
        assert_eq!(m.cpu.get_q(2), 0);
        m.step().unwrap();
        assert_eq!(m.cpu.x[3], 1); // IOC for an ordered comparison with any NaN.
        m.cpu.set_q(1, u128::from(0x7f80_0001u32));
        for _ in 0..3 {
            m.step().unwrap();
        }
        assert_eq!(m.cpu.get_q(0), 0);
        assert_eq!(m.cpu.x[4], 1); // IOC for the signaling NaN even in equality.
    }

    #[test]
    fn vector_sqrt_honors_directed_rounding_and_marks_only_inexact_results() {
        for (mode, expected32, expected64) in [
            (0, 0x3fb5_04f3u32, 0x3ff6_a09e_667f_3bcdu64),
            (1, 0x3fb5_04f4, 0x3ff6_a09e_667f_3bcd),
            (2, 0x3fb5_04f3, 0x3ff6_a09e_667f_3bcc),
            (3, 0x3fb5_04f3, 0x3ff6_a09e_667f_3bcc),
        ] {
            let mut m = machine_with_code(&[
                0xd51b_4409, // MSR FPCR,X9
                0x2ea1_f820, // FSQRT V0.2S,V1.2S
                0x6ee1_f862, // FSQRT V2.2D,V3.2D
                0xd53b_4424, // MRS X4,FPSR
            ]);
            m.cpu.x[9] = mode << 22;
            m.cpu.set_q(
                1,
                singles([2.0f32.to_bits(), 4.0f32.to_bits(), u32::MAX, u32::MAX]),
            );
            m.cpu.set_q(3, doubles(2.0f64.to_bits(), 4.0f64.to_bits()));
            for _ in 0..4 {
                m.step().unwrap();
            }
            assert_eq!(
                m.cpu.get_q(0),
                singles([expected32, 2.0f32.to_bits(), 0, 0])
            );
            assert_eq!(m.cpu.get_q(2), doubles(expected64, 2.0f64.to_bits()));
            assert_eq!(m.cpu.x[4], 1 << 4);
        }
    }

    #[test]
    fn vector_sqrt_and_compare_flush_subnormals_before_evaluating_when_requested() {
        let mut m = machine_with_code(&[
            0xd51b_4409, // MSR FPCR,X9
            0x6ee1_f820, // FSQRT V0.2D,V1.2D
            0x4ee0_e822, // FCMLT V2.2D,V1.2D,#0.0
            0xd53b_4424, // MRS X4,FPSR
        ]);
        m.cpu.x[9] = 1 << 24; // FZ
        m.cpu
            .set_q(1, doubles(0x8000_0000_0000_0001, f64::INFINITY.to_bits()));
        for _ in 0..4 {
            m.step().unwrap();
        }
        assert_eq!(
            m.cpu.get_q(0),
            doubles((-0.0f64).to_bits(), f64::INFINITY.to_bits())
        );
        assert_eq!(m.cpu.get_q(2), 0);
        assert_eq!(m.cpu.x[4], 1 << 7);
    }

    #[test]
    fn float_compare_and_sqrt_do_not_claim_reserved_1d_or_fp16() {
        for word in [
            0x0ee0_c820, // Reserved FCMGT .1D
            0x2ee1_f820, // Reserved FSQRT .1D
            0x6ef9_f820, // FSQRT .8H (FP16 unsupported)
        ] {
            let mut m = machine_with_code(&[word]);
            m.cpu.set_q(0, u128::MAX);
            assert!(
                matches!(m.step(), Err(ExecError::UnsupportedInstruction { word: w, .. }) if w == word),
                "{word:#010x}"
            );
            assert_eq!(m.cpu.get_q(0), u128::MAX);
        }
    }
}
