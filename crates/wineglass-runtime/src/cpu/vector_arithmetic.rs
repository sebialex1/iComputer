use super::CpuState;

impl CpuState {
    pub(super) fn extra_vector_op(&mut self, w: u32) -> bool {
        let op = w & 0xffe0_fc00;
        let unary = w & 0xffff_fc00;
        let x = self.get_q(((w >> 5) & 31) as usize);
        let y = self.get_q(((w >> 16) & 31) as usize);
        let mut result = 0u128;
        if w & 0xfff8_fc00 == 0x2f00_d400 {
            // MVNI .2S, MSL #16
            let imm = ((w >> 16) & 7) << 5 | ((w >> 5) & 31);
            let v = u128::from(!((imm << 16) | 0xffff));
            result = v | (v << 32);
        } else if unary == 0x4ee1_b800 {
            // FCVTZS .2D
            for shift in [0, 64] {
                let n = f64::from_bits((x >> shift) as u64) as i64;
                result |= (n as u64 as u128) << shift;
            }
        } else {
            for i in 0..4 {
                let a = (x >> (32 * i)) as u32;
                let b = (y >> (32 * i)) as u32;
                let v = match op {
                    0x2e60_c000 => {
                        ((x >> (16 * i)) as u16 as u32) * ((y >> (16 * i)) as u16 as u32)
                    } // UMULL
                    0x0e60_4000 => {
                        // ADDHN
                        result |= u128::from(a.wrapping_add(b) >> 16) << (16 * i);
                        continue;
                    }
                    0x4ea0_8c00 => {
                        if a & b != 0 {
                            u32::MAX
                        } else {
                            0
                        }
                    } // CMTST
                    0x2ea0_d400 if i < 2 => (f32::from_bits(a) - f32::from_bits(b)).abs().to_bits(), // FABD
                    _ if unary == 0x4ea0_b800 => (a as i32).wrapping_abs() as u32, // ABS
                    _ if unary == 0x2e21_9800 && i < 2 => {
                        self.fp_environment.round_to_integral(a.into(), false, true) as u32
                    } // FRINTX
                    _ if i == 2 => break,
                    _ => return false,
                };
                result |= u128::from(v) << (32 * i);
            }
        }
        self.set_q((w & 31) as usize, result);
        true
    }
}
