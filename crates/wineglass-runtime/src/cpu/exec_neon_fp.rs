//! AdvSIMD / scalar floating-point encodings the legacy decoder lacks:
//! FP three-same, FP two-register misc (estimates, conversions, FRINT),
//! fixed-point conversions, FMAXV/FMINV, pairwise scalar, FP by-element,
//! half-precision FCVT/FCVTN/FCVTL and FJCVTZS.
//!
//! NaN handling follows FPCR.DN=0: the first signalling NaN (quietened) or
//! otherwise the first quiet NaN is returned; invalid operations give the
//! default NaN. Exception flags are not accumulated.
use super::CpuState;
use std::ops::{Add, Div, Mul, Neg, Sub};

pub(super) trait Fl:
    Copy
    + PartialOrd
    + Add<Output = Self>
    + Sub<Output = Self>
    + Mul<Output = Self>
    + Div<Output = Self>
    + Neg<Output = Self>
{
    const QBIT: u64;
    const DNAN: u64;
    const EXP_MASK: u64;
    const SIGN: u64;
    fn from_b(b: u64) -> Self;
    fn to_b(self) -> u64;
    fn fma(self, a: Self, b: Self) -> Self;
    fn sqrt_(self) -> Self;
    fn lit(x: f64) -> Self;
    fn is_nan_(self) -> bool {
        self != self
    }
}
macro_rules! impl_fl {
    ($t:ty, $b:ty, $q:expr, $d:expr, $e:expr, $s:expr) => {
        impl Fl for $t {
            const QBIT: u64 = $q;
            const DNAN: u64 = $d;
            const EXP_MASK: u64 = $e;
            const SIGN: u64 = $s;
            fn from_b(b: u64) -> Self {
                <$t>::from_bits(b as $b)
            }
            fn to_b(self) -> u64 {
                self.to_bits() as u64
            }
            fn fma(self, a: Self, b: Self) -> Self {
                self.mul_add(a, b)
            }
            fn sqrt_(self) -> Self {
                self.sqrt()
            }
            fn lit(x: f64) -> Self {
                x as $t
            }
        }
    };
}
impl_fl!(f32, u32, 1 << 22, 0x7fc0_0000, 0x7f80_0000, 1 << 31);
impl_fl!(
    f64,
    u64,
    1 << 51,
    0x7ff8_0000_0000_0000,
    0x7ff0_0000_0000_0000,
    1 << 63
);

fn is_nan_b<F: Fl>(b: u64) -> bool {
    F::from_b(b).is_nan_()
}
fn is_snan_b<F: Fl>(b: u64) -> bool {
    is_nan_b::<F>(b) && b & F::QBIT == 0
}
/// First signalling NaN (quietened) else first quiet NaN among `ops`.
fn propagate<F: Fl>(ops: &[u64]) -> Option<u64> {
    for &o in ops {
        if is_snan_b::<F>(o) {
            return Some(o | F::QBIT);
        }
    }
    ops.iter().copied().find(|&o| is_nan_b::<F>(o))
}
/// Finish an arithmetic result: NaN operands propagate, invalid ops give default NaN.
fn fin<F: Fl>(r: F, ops: &[u64]) -> u64 {
    if r.is_nan_() {
        propagate::<F>(ops).unwrap_or(F::DNAN)
    } else {
        r.to_b()
    }
}
fn is_zero<F: Fl>(b: u64) -> bool {
    b & !F::SIGN == 0
}
fn is_inf<F: Fl>(b: u64) -> bool {
    b & !F::SIGN == F::EXP_MASK
}

fn fmax_min<F: Fl>(a: u64, b: u64, max: bool, num: bool) -> u64 {
    let (x, y) = (F::from_b(a), F::from_b(b));
    if num {
        // maxNum/minNum: a quiet NaN loses against a number.
        let (an, bn) = (x.is_nan_(), y.is_nan_());
        if (an && !is_snan_b::<F>(a) && !bn) || (bn && !is_snan_b::<F>(b) && !an) {
            return if an { b } else { a };
        }
    }
    if let Some(n) = propagate::<F>(&[a, b]) {
        return n;
    }
    if x > y {
        if max {
            a
        } else {
            b
        }
    } else if x < y {
        if max {
            b
        } else {
            a
        }
    } else if is_zero::<F>(a) && is_zero::<F>(b) {
        // +0 vs -0: max prefers +0, min prefers -0.
        if max {
            a & b
        } else {
            a | b
        }
    } else {
        a
    }
}

fn fcmp<F: Fl>(a: u64, b: u64, kind: u32, abs: bool) -> u64 {
    let (mut x, mut y) = (F::from_b(a), F::from_b(b));
    if abs {
        if x < F::lit(0.0) || (x == F::lit(0.0) && a & F::SIGN != 0) {
            x = -x;
        }
        if y < F::lit(0.0) || (y == F::lit(0.0) && b & F::SIGN != 0) {
            y = -y;
        }
    }
    let t = match kind {
        0 => x == y,
        1 => x >= y,
        _ => x > y,
    };
    if t {
        u64::MAX
    } else {
        0
    }
}

/// Binary/ternary FP op selected by the three-same opcode.
fn fp3<F: Fl>(op: u32, u: bool, a_bit: bool, n: u64, m: u64, d: u64) -> Option<u64> {
    let (x, y, z) = (F::from_b(n), F::from_b(m), F::from_b(d));
    let _ = z;
    Some(match (u, op) {
        (false, 0x18) | (true, 0x18) => fmax_min::<F>(n, m, !a_bit, true),
        (false, 0x19) => {
            // FMLA / FMLS: d +/- n*m, fused.
            let nn = if a_bit { -x } else { x };
            if let Some(p) = propagate::<F>(&[d, n, m]) {
                p
            } else {
                fin::<F>(nn.fma(y, F::from_b(d)), &[d, n, m])
            }
        }
        (false, 0x1a) => fin::<F>(if a_bit { x - y } else { x + y }, &[n, m]),
        (false, 0x1b) => {
            if (is_zero::<F>(n) && is_inf::<F>(m)) || (is_inf::<F>(n) && is_zero::<F>(m)) {
                if let Some(p) = propagate::<F>(&[n, m]) {
                    p
                } else {
                    // FMULX(0, inf) = +/-2.0
                    let two = F::lit(2.0).to_b();
                    two | ((n ^ m) & F::SIGN)
                }
            } else {
                fin::<F>(x * y, &[n, m])
            }
        }
        (false, 0x1c) => fcmp::<F>(n, m, 0, false),
        (false, 0x1e) | (true, 0x1e) => fmax_min::<F>(n, m, !a_bit, false),
        (false, 0x1f) => {
            if let Some(p) = propagate::<F>(&[n ^ F::SIGN, m]) {
                return Some(p);
            }
            if a_bit {
                // FRSQRTS: (3 - n*m)/2
                if (is_zero::<F>(n) && is_inf::<F>(m)) || (is_inf::<F>(n) && is_zero::<F>(m)) {
                    F::lit(1.5).to_b()
                } else {
                    ((-x).fma(y, F::lit(3.0)) * F::lit(0.5)).to_b()
                }
            } else if (is_zero::<F>(n) && is_inf::<F>(m)) || (is_inf::<F>(n) && is_zero::<F>(m)) {
                F::lit(2.0).to_b()
            } else {
                (-x).fma(y, F::lit(2.0)).to_b()
            }
        }
        (true, 0x1a) if a_bit => {
            let r = x - y;
            fin::<F>(r, &[n, m]) & !F::SIGN
        }
        (true, 0x1b) => fin::<F>(x * y, &[n, m]),
        (true, 0x1c) => fcmp::<F>(n, m, if a_bit { 2 } else { 1 }, false),
        (true, 0x1d) => fcmp::<F>(n, m, if a_bit { 2 } else { 1 }, true),
        (true, 0x1f) => fin::<F>(x / y, &[n, m]),
        _ => return None,
    })
}

// ---- reciprocal / reciprocal-sqrt estimates (Arm ARM RecipEstimate) ---------
fn recip_estimate(a: u32) -> u32 {
    let a = a * 2 + 1;
    let b = (1u32 << 19) / a;
    (b + 1) / 2
}
fn rsqrt_estimate(a: u32) -> u32 {
    let a = if a < 256 {
        a * 2 + 1
    } else {
        ((a >> 1) << 1 | 0) + 1 << 1
    };
    let mut b = 512u64;
    while (a as u64) * (b + 1) * (b + 1) < (1u64 << 28) {
        b += 1;
    }
    ((b + 1) / 2) as u32
}

fn frecpe<F: Fl>(bits: u64, e: u32, f: u32) -> u64 {
    // e = exponent bits, f = fraction bits
    let sign = bits & F::SIGN;
    if let Some(p) = propagate::<F>(&[bits]) {
        return p;
    }
    if is_inf::<F>(bits) {
        return sign;
    }
    if is_zero::<F>(bits) {
        return sign | F::EXP_MASK;
    }
    let mut exp = ((bits >> f) & ((1 << e) - 1)) as i64;
    let mut frac = bits & ((1u64 << f) - 1);
    if exp == 0 {
        // Values below 2^-(2^(e-1)) overflow to infinity (round-to-nearest).
        if frac >> (f - 2) == 0 {
            return sign | F::EXP_MASK;
        }
        if frac >> (f - 1) & 1 == 0 {
            exp = -1;
            frac = (frac << 2) & ((1u64 << f) - 1);
        } else {
            frac = (frac << 1) & ((1u64 << f) - 1);
        }
    }
    let scaled = (1u32 << 8) | (frac >> (f - 8)) as u32;
    let mut rexp = (1i64 << e) - 3 - exp;
    let est = recip_estimate(scaled) as u64;
    let mut rfrac = (est & 0xff) << (f - 8);
    if rexp == 0 {
        rfrac = (1u64 << (f - 1)) | (rfrac >> 1);
    } else if rexp == -1 {
        rfrac = (1u64 << (f - 2)) | (rfrac >> 2);
        rexp = 0;
    }
    sign | ((rexp as u64) << f) | rfrac
}

fn frsqrte<F: Fl>(bits: u64, e: u32, f: u32) -> u64 {
    let sign = bits & F::SIGN;
    if let Some(p) = propagate::<F>(&[bits]) {
        return p;
    }
    if is_zero::<F>(bits) {
        return sign | F::EXP_MASK;
    }
    if sign != 0 {
        return F::DNAN;
    }
    if is_inf::<F>(bits) {
        return 0;
    }
    let mut exp = ((bits >> f) & ((1 << e) - 1)) as i64;
    let mut frac = bits & ((1u64 << f) - 1);
    if exp == 0 {
        while frac >> (f - 1) == 0 {
            frac = (frac << 1) & ((1u64 << f) - 1);
            exp -= 1;
        }
        frac = (frac << 1) & ((1u64 << f) - 1);
    }
    let scaled = if exp & 1 == 0 {
        (1u32 << 8) | (frac >> (f - 8)) as u32
    } else {
        (1u32 << 7) | (frac >> (f - 7)) as u32
    };
    let rexp = (3 * ((1i64 << (e - 1)) - 1) - 1 - exp).div_euclid(2);
    let est = rsqrt_estimate(scaled) as u64;
    ((rexp as u64) << f) | ((est & 0xff) << (f - 8))
}

// ---- half precision ---------------------------------------------------------
pub(super) fn f16_to_f32_bits(h: u16) -> u32 {
    let sign = (h as u32 & 0x8000) << 16;
    let exp = (h >> 10) & 0x1f;
    let frac = (h & 0x3ff) as u32;
    match exp {
        0 if frac == 0 => sign,
        0 => {
            let shift = frac.leading_zeros() - 21; // normalise 10-bit fraction
            let f = (frac << shift) & 0x3ff;
            sign | ((113 - shift) << 23) | (f << 13)
        }
        0x1f if frac == 0 => sign | 0x7f80_0000,
        0x1f => sign | 0x7fc0_0000 | (frac << 13),
        _ => sign | ((exp as u32 + 112) << 23) | (frac << 13),
    }
}

/// Convert an IEEE value (given as sign, unbiased pieces) to binary16, RNE.
fn to_f16(bits: u64, double: bool) -> u16 {
    let (sign, exp, frac, ebits, fbits, bias) = if double {
        (
            (bits >> 63) as u16,
            ((bits >> 52) & 0x7ff) as i32,
            bits & ((1 << 52) - 1),
            11,
            52,
            1023,
        )
    } else {
        (
            (bits >> 31) as u16,
            ((bits >> 23) & 0xff) as i32,
            bits & ((1 << 23) - 1),
            8,
            23,
            127,
        )
    };
    let sign = sign << 15;
    if exp == (1 << ebits) - 1 {
        if frac == 0 {
            return sign | 0x7c00;
        }
        return sign | 0x7e00 | ((frac >> (fbits - 10)) as u16 & 0x3ff);
    }
    if exp == 0 && frac == 0 {
        return sign;
    }
    // value = (1.frac or 0.frac) * 2^(exp-bias)
    let (mut m, mut e) = if exp == 0 {
        (frac as u128, 1 - bias)
    } else {
        ((frac | (1 << fbits)) as u128, exp - bias)
    };
    // normalise so the top set bit is at position fbits
    while m != 0 && m >> fbits == 0 {
        m <<= 1;
        e -= 1;
    }
    // target exponent e16 = e + 15 (biased); subnormal when <= 0
    let mut e16 = e + 15;
    let mut shift = fbits as i32 - 10;
    if e16 <= 0 {
        shift += 1 - e16;
        e16 = 0;
    }
    if shift > 120 {
        return sign;
    }
    let shift = shift as u32;
    let mut q = m >> shift;
    let rem = m & ((1u128 << shift) - 1);
    let half = 1u128 << (shift - 1);
    if rem > half || (rem == half && q & 1 == 1) {
        q += 1;
    }
    // q holds (implicit bit included for normals)
    let mut out: u32 = if e16 == 0 {
        q as u32
    } else {
        ((e16 as u32 - 1) << 10) + q as u32
    };
    if out >= 0x7c00 {
        out = 0x7c00;
    }
    sign | out as u16
}

fn round_f64(x: f64, mode: u32) -> f64 {
    match mode {
        0 => x.round_ties_even(),
        1 => x.ceil(),
        2 => x.floor(),
        3 => x.trunc(),
        _ => x.round(),
    }
}

// float -> int with saturation (NaN -> 0)
fn f2i(x: f64, mode: u32, bits: usize, signed: bool) -> u64 {
    let r = round_f64(x, mode);
    match (bits, signed) {
        (32, true) => r as i32 as u32 as u64,
        (32, false) => r as u32 as u64,
        (_, true) => r as i64 as u64,
        (_, false) => r as u64,
    }
}

impl CpuState {
    pub(super) fn exec_neon_fp(&mut self, w: u32) -> Option<()> {
        self.fp_three_same(w)
            .or_else(|| self.fp_two_reg(w))
            .or_else(|| self.fp_pairwise_scalar(w))
            .or_else(|| self.fp_across(w))
            .or_else(|| self.fp_shift_imm(w))
            .or_else(|| self.fp_by_element(w))
            .or_else(|| self.fp_scalar_misc(w))
    }

    fn put_vec_fp(&mut self, d: usize, v: u128, q: bool) {
        self.set_q(d, if q { v } else { v & u128::from(u64::MAX) });
    }

    fn fp_three_same(&mut self, w: u32) -> Option<()> {
        let scalar = w & 0xdf20_0400 == 0x5e20_0400;
        if !scalar && w & 0x9f20_0400 != 0x0e20_0400 {
            return None;
        }
        let op = (w >> 11) & 31;
        if op < 0x18 {
            return None;
        }
        let u = (w >> 29) & 1 != 0;
        let a = (w >> 23) & 1 != 0;
        let double = (w >> 22) & 1 != 0;
        let q = !scalar && (w >> 30) & 1 != 0;
        if double && !scalar && !q {
            return None;
        }
        // scalar encodings exist only for a subset
        if scalar {
            let ok = matches!(
                (u, op),
                (false, 0x1b)
                    | (false, 0x1c)
                    | (false, 0x1f)
                    | (true, 0x1a)
                    | (true, 0x1c)
                    | (true, 0x1d)
            );
            if !ok || (u && op == 0x1a && !a) {
                return None;
            }
        }
        let (rd, rn, rm) = (
            (w & 31) as usize,
            ((w >> 5) & 31) as usize,
            ((w >> 16) & 31) as usize,
        );
        let (n, m, d) = (self.get_q(rn), self.get_q(rm), self.get_q(rd));
        let bits = if double { 64 } else { 32 };
        let lanes = if scalar { 1 } else { (64 << q as usize) / bits };
        let pairwise = u && matches!(op, 0x18 | 0x1a | 0x1e) && !(op == 0x1a && a);
        let mut out = 0u128;
        let mk = |v: u128, i: usize| -> u64 { ((v >> (i * bits)) & ((1u128 << bits) - 1)) as u64 };
        let call = |x: u64, y: u64, z: u64, pair_add: bool| -> Option<u64> {
            if pair_add {
                // FADDP
                return Some(if double {
                    fin::<f64>(f64::from_b(x) + f64::from_b(y), &[x, y])
                } else {
                    fin::<f32>(f32::from_b(x) + f32::from_b(y), &[x, y])
                });
            }
            if double {
                fp3::<f64>(op, u, a, x, y, z)
            } else {
                fp3::<f32>(op, u, a, x, y, z)
            }
        };
        for i in 0..lanes {
            let r = if pairwise {
                let cat = |k: usize| {
                    if k < lanes {
                        mk(n, k)
                    } else {
                        mk(m, k - lanes)
                    }
                };
                let (x, y) = (cat(2 * i), cat(2 * i + 1));
                call(x, y, 0, op == 0x1a)?
            } else {
                call(mk(n, i), mk(m, i), mk(d, i), false)?
            };
            out |= ((r & (u64::MAX >> (64 - bits))) as u128) << (i * bits);
        }
        self.put_vec_fp(rd, out, q);
        Some(())
    }

    fn fp_two_reg(&mut self, w: u32) -> Option<()> {
        let scalar = w & 0xdf3e_0c00 == 0x5e20_0800;
        if !scalar && w & 0x9f3e_0c00 != 0x0e20_0800 {
            return None;
        }
        let u = (w >> 29) & 1 != 0;
        let a = (w >> 23) & 1 != 0;
        let double = (w >> 22) & 1 != 0;
        let op = (w >> 12) & 31;
        let q = !scalar && (w >> 30) & 1 != 0;
        let (rd, rn) = ((w & 31) as usize, ((w >> 5) & 31) as usize);
        let n = self.get_q(rn);
        let d = self.get_q(rd);
        let bits = if double { 64usize } else { 32 };
        // Narrowing/widening conversions.
        match (u, op) {
            (false, 0x16) if !a => return self.fp_fcvtn(w, scalar, q, double, rd, n, d, false),
            (true, 0x16) if !a => return self.fp_fcvtn(w, scalar, q, double, rd, n, d, true),
            (false, 0x17) if !a && !scalar => {
                // FCVTL / FCVTL2
                let half = if q { 64 } else { 0 };
                let mut out = 0u128;
                if double {
                    for i in 0..2 {
                        let s = f32::from_bits(((n >> (half + 32 * i)) & 0xffff_ffff) as u32);
                        let b = if s.is_nan() {
                            (s as f64).to_bits() | 1 << 51
                        } else {
                            (s as f64).to_bits()
                        };
                        out |= (b as u128) << (64 * i);
                    }
                } else {
                    for i in 0..4 {
                        let h = ((n >> (half + 16 * i)) & 0xffff) as u16;
                        out |= (f16_to_f32_bits(h) as u128) << (32 * i);
                    }
                }
                self.set_q(rd, out);
                return Some(());
            }
            _ => {}
        }
        if double && !scalar && !q {
            return None;
        }
        let lanes = if scalar { 1 } else { (64 << q as usize) / bits };
        let mut out = 0u128;
        let rmode = |op: u32, u: bool, a: bool| -> Option<(u32, bool)> {
            // returns (rounding mode, signed) for FCVT* int conversions
            let signed = !u;
            match (op, a) {
                (0x1a, false) => Some((0, signed)),
                (0x1a, true) => Some((1, signed)),
                (0x1b, false) => Some((2, signed)),
                (0x1b, true) => Some((3, signed)),
                (0x1c, false) => Some((4, signed)),
                _ => None,
            }
        };
        for i in 0..lanes {
            let x = ((n >> (i * bits)) & ((1u128 << bits) - 1)) as u64;
            let xf = if double {
                f64::from_bits(x)
            } else {
                f64::from(f32::from_bits(x as u32))
            };
            let r: u64 = if let Some((mode, signed)) = rmode(op, u, a) {
                f2i(xf, mode, bits, signed)
            } else {
                match (u, op, a) {
                    (_, 0x1d, false) => {
                        // SCVTF / UCVTF
                        if double {
                            if u {
                                (x as f64).to_bits()
                            } else {
                                (x as i64 as f64).to_bits()
                            }
                        } else if u {
                            (x as u32 as f32).to_bits() as u64
                        } else {
                            (x as u32 as i32 as f32).to_bits() as u64
                        }
                    }
                    (false, 0x1d, true) => {
                        if double {
                            frecpe::<f64>(x, 11, 52)
                        } else {
                            frecpe::<f32>(x, 8, 23)
                        }
                    }
                    (true, 0x1d, true) => {
                        if double {
                            frsqrte::<f64>(x, 11, 52)
                        } else {
                            frsqrte::<f32>(x, 8, 23)
                        }
                    }
                    (false, 0x1c, true) => {
                        // URECPE
                        if double {
                            return None;
                        }
                        let v = x as u32;
                        if v >> 31 == 0 {
                            0xffff_ffff
                        } else {
                            (recip_estimate(v >> 23) as u64 & 0x1ff) << 23
                        }
                    }
                    (true, 0x1c, true) => {
                        if double {
                            return None;
                        }
                        let v = x as u32;
                        if v >> 30 == 0 {
                            0xffff_ffff
                        } else {
                            (rsqrt_estimate(v >> 23) as u64 & 0x1ff) << 23
                        }
                    }
                    (false, 0x1f, true) if scalar => {
                        // FRECPX
                        if let Some(p) = if double {
                            propagate::<f64>(&[x])
                        } else {
                            propagate::<f32>(&[x])
                        } {
                            p
                        } else if double {
                            let e = (x >> 52) & 0x7ff;
                            (x & (1 << 63)) | ((if e == 0 { 0x7fe } else { !e & 0x7ff }) << 52)
                        } else {
                            let e = (x >> 23) & 0xff;
                            (x & (1 << 31)) | ((if e == 0 { 0xfe } else { !e & 0xff }) << 23)
                        }
                    }
                    (true, 0x1f, true) => {
                        // FSQRT
                        if double {
                            fin::<f64>(f64::from_bits(x).sqrt(), &[x])
                        } else {
                            fin::<f32>(f32::from_bits(x as u32).sqrt(), &[x])
                        }
                    }
                    (_, 0x18 | 0x19, _) => {
                        let mode = match (u, op, a) {
                            (false, 0x18, false) => 0,
                            (false, 0x18, true) => 1,
                            (false, 0x19, false) => 2,
                            (false, 0x19, true) => 3,
                            (true, 0x18, false) => 4,
                            (true, 0x19, _) => 5, // FRINTX / FRINTI: dynamic mode
                            _ => return None,
                        };
                        if scalar {
                            return None;
                        }
                        if mode == 5 {
                            self.fp_environment.round_to_integral(x, double, !a)
                        } else if let Some(p) = if double {
                            propagate::<f64>(&[x])
                        } else {
                            propagate::<f32>(&[x])
                        } {
                            p
                        } else {
                            let r = round_f64(xf, mode);
                            let r = if r == 0.0 && xf.is_sign_negative() {
                                -0.0
                            } else {
                                r
                            };
                            if double {
                                r.to_bits()
                            } else {
                                (r as f32).to_bits() as u64
                            }
                        }
                    }
                    // compares against zero, ABS/NEG (vector forms; scalar zero-compare too)
                    (false, 0x0c, true)
                    | (false, 0x0d, true)
                    | (false, 0x0e, true)
                    | (true, 0x0c, true)
                    | (true, 0x0d, true) => {
                        let z = 0u64;
                        let (kind, swap) = match (u, op) {
                            (false, 0x0c) => (2, false), // FCMGT #0
                            (false, 0x0d) => (0, false), // FCMEQ #0
                            (false, 0x0e) => (2, true),  // FCMLT #0 : 0 > x
                            (true, 0x0c) => (1, false),  // FCMGE #0
                            _ => (1, true),              // FCMLE #0 : 0 >= x
                        };
                        let (l, r) = if swap { (z, x) } else { (x, z) };
                        if double {
                            fcmp::<f64>(l, r, kind, false)
                        } else {
                            fcmp::<f32>(l, r, kind, false)
                        }
                    }
                    (false, 0x0f, true) if !scalar => {
                        let nanp = if double {
                            propagate::<f64>(&[x])
                        } else {
                            propagate::<f32>(&[x])
                        };
                        nanp.unwrap_or(x & !(if double { 1 << 63 } else { 1 << 31 }))
                    }
                    (true, 0x0f, true) if !scalar => {
                        let nanp = if double {
                            propagate::<f64>(&[x])
                        } else {
                            propagate::<f32>(&[x])
                        };
                        nanp.unwrap_or(x ^ (if double { 1 << 63 } else { 1 << 31 }))
                    }
                    _ => return None,
                }
            };
            out |= (r as u128) << (i * bits);
        }
        self.put_vec_fp(rd, out, q);
        Some(())
    }

    #[allow(clippy::too_many_arguments)]
    fn fp_fcvtn(
        &mut self,
        _w: u32,
        scalar: bool,
        q: bool,
        double: bool,
        rd: usize,
        n: u128,
        d: u128,
        odd: bool,
    ) -> Option<()> {
        // FCVTN: !odd. sz=0: 4S -> 4H, sz=1: 2D -> 2S.  FCVTXN (odd): 2D -> 2S round-to-odd.
        if odd && !double {
            return None;
        }
        if scalar && !odd {
            return None;
        }
        let mut out = 0u128;
        if double {
            let lanes = if scalar { 1 } else { 2 };
            for i in 0..lanes {
                let x = ((n >> (64 * i)) & u128::from(u64::MAX)) as u64;
                let f = f64::from_bits(x);
                let r: u32 = if f.is_nan() {
                    (((x >> 29) as u32) & 0x7fff_ffff | 0x7fc0_0000)
                        | ((x >> 32) as u32 & 0x8000_0000)
                } else if odd {
                    let rn = f as f32;
                    let t = if f64::from(rn).abs() > f.abs() {
                        rn.to_bits() - 1
                    } else {
                        rn.to_bits()
                    };
                    if f64::from(f32::from_bits(t)) != f {
                        t | 1
                    } else {
                        t
                    }
                } else {
                    (f as f32).to_bits()
                };
                out |= (r as u128) << (32 * i);
            }
            if scalar {
                self.set_q(rd, out);
            } else if q {
                self.set_q(rd, (d & u128::from(u64::MAX)) | (out << 64));
            } else {
                self.set_q(rd, out);
            }
        } else {
            for i in 0..4 {
                let x = ((n >> (32 * i)) & 0xffff_ffff) as u32;
                let r = to_f16(x as u64, false);
                out |= (r as u128) << (16 * i);
            }
            if q {
                self.set_q(rd, (d & u128::from(u64::MAX)) | (out << 64));
            } else {
                self.set_q(rd, out);
            }
        }
        Some(())
    }

    fn fp_pairwise_scalar(&mut self, w: u32) -> Option<()> {
        // 01 U 11110 a sz 11000 opcode 10 Rn Rd
        if w & 0xdf3e_0c00 != 0x5e30_0800 {
            return None;
        }
        let u = (w >> 29) & 1 != 0;
        let op = (w >> 12) & 31;
        let a = (w >> 23) & 1 != 0;
        let double = (w >> 22) & 1 != 0;
        if !u || !matches!(op, 0x0c | 0x0d | 0x0f) {
            return None;
        }
        let n = self.get_q(((w >> 5) & 31) as usize);
        let bits = if double { 64 } else { 32 };
        let x = (n & ((1u128 << bits) - 1)) as u64;
        let y = ((n >> bits) & ((1u128 << bits) - 1)) as u64;
        let r = if op == 0x0d {
            if a {
                return None;
            }
            if double {
                fin::<f64>(f64::from_bits(x) + f64::from_bits(y), &[x, y])
            } else {
                fin::<f32>(f32::from_bits(x as u32) + f32::from_bits(y as u32), &[x, y])
            }
        } else if double {
            fmax_min::<f64>(x, y, !a, op == 0x0c)
        } else {
            fmax_min::<f32>(x, y, !a, op == 0x0c)
        };
        self.set_q((w & 31) as usize, r as u128);
        Some(())
    }

    fn fp_across(&mut self, w: u32) -> Option<()> {
        // 0 Q 1 01110 a sz 11000 opcode 10 Rn Rd : FMAXNMV(0xc) FMAXV(0xf)
        if w & 0xbf3e_0c00 != 0x2e30_0800 {
            return None;
        }
        let op = (w >> 12) & 31;
        if !matches!(op, 0x0c | 0x0f) || (w >> 22) & 1 != 0 || (w >> 30) & 1 == 0 {
            return None;
        }
        let a = (w >> 23) & 1 != 0;
        let n = self.get_q(((w >> 5) & 31) as usize);
        let lane = |i: usize| ((n >> (32 * i)) & 0xffff_ffff) as u64;
        let f = |x: u64, y: u64| fmax_min::<f32>(x, y, !a, op == 0x0c);
        let r = f(f(lane(0), lane(1)), f(lane(2), lane(3)));
        self.set_q((w & 31) as usize, r as u128);
        Some(())
    }

    fn fp_shift_imm(&mut self, w: u32) -> Option<()> {
        let scalar = w & 0xdf80_0400 == 0x5f00_0400;
        if !scalar && w & 0x9f80_0400 != 0x0f00_0400 {
            return None;
        }
        let op = (w >> 11) & 31;
        if op != 0x1c && op != 0x1f {
            return None;
        }
        let immh = (w >> 19) & 15;
        if immh < 4 {
            return None;
        }
        let u = (w >> 29) & 1 != 0;
        let q = !scalar && (w >> 30) & 1 != 0;
        let double = immh >= 8;
        if double && !scalar && !q {
            return None;
        }
        let bits = if double { 64usize } else { 32 };
        let fbits = (2 * bits as u32 - ((w >> 16) & 0x7f)) as i32;
        let n = self.get_q(((w >> 5) & 31) as usize);
        let lanes = if scalar { 1 } else { (64 << q as usize) / bits };
        let scale = 2f64.powi(fbits);
        let mut out = 0u128;
        for i in 0..lanes {
            let x = ((n >> (i * bits)) & ((1u128 << bits) - 1)) as u64;
            let r: u64 = if op == 0x1c {
                // SCVTF/UCVTF fixed
                if double {
                    let v = if u { x as f64 } else { x as i64 as f64 };
                    (v / scale).to_bits()
                } else {
                    let v = if u {
                        x as u32 as f64
                    } else {
                        x as u32 as i32 as f64
                    };
                    ((v / scale) as f32).to_bits() as u64
                }
            } else {
                let f = if double {
                    f64::from_bits(x)
                } else {
                    f64::from(f32::from_bits(x as u32))
                };
                f2i(f * scale, 3, bits, !u)
            };
            out |= (r as u128) << (i * bits);
        }
        // 64-bit SCVTF of large values loses precision identically to hardware (RNE)
        self.put_vec_fp((w & 31) as usize, out, q);
        Some(())
    }

    fn fp_by_element(&mut self, w: u32) -> Option<()> {
        let scalar = w & 0xdf00_0400 == 0x5f00_0000;
        if !scalar && w & 0x9f00_0400 != 0x0f00_0000 {
            return None;
        }
        let u = (w >> 29) & 1 != 0;
        let size = (w >> 22) & 3;
        let op = (w >> 12) & 15;
        if !matches!(op, 1 | 5 | 9) || size < 2 {
            return None;
        }
        if op != 9 && u {
            return None;
        }
        let q = !scalar && (w >> 30) & 1 != 0;
        let double = size == 3;
        let (l, m, h) = ((w >> 21) & 1, (w >> 20) & 1, (w >> 11) & 1);
        let rm = ((m << 4) | ((w >> 16) & 15)) as usize;
        let idx = if double {
            if l == 1 {
                return None;
            }
            h as usize
        } else {
            ((h << 1) | l) as usize
        };
        if double && !scalar && !q {
            return None;
        }
        let bits = if double { 64usize } else { 32 };
        let (rd, rn) = ((w & 31) as usize, ((w >> 5) & 31) as usize);
        let (n, d) = (self.get_q(rn), self.get_q(rd));
        let e = ((self.get_q(rm) >> (idx * bits)) & ((1u128 << bits) - 1)) as u64;
        let lanes = if scalar { 1 } else { (64 << q as usize) / bits };
        let mut out = 0u128;
        for i in 0..lanes {
            let x = ((n >> (i * bits)) & ((1u128 << bits) - 1)) as u64;
            let c = ((d >> (i * bits)) & ((1u128 << bits) - 1)) as u64;
            let sub = op == 5;
            let r = match op {
                9 if u => {
                    if double {
                        fp3::<f64>(0x1b, false, false, x, e, 0)
                    } else {
                        fp3::<f32>(0x1b, false, false, x, e, 0)
                    }
                }
                9 => {
                    if double {
                        fp3::<f64>(0x1b, true, false, x, e, 0)
                    } else {
                        fp3::<f32>(0x1b, true, false, x, e, 0)
                    }
                }
                _ => {
                    if double {
                        fp3::<f64>(0x19, false, sub, x, e, c)
                    } else {
                        fp3::<f32>(0x19, false, sub, x, e, c)
                    }
                }
            }?;
            out |= (r as u128) << (i * bits);
        }
        self.put_vec_fp(rd, out, q);
        Some(())
    }

    fn fp_scalar_misc(&mut self, w: u32) -> Option<()> {
        // FCVT Hd, Sn / Dn (type 00/01 -> half, opcode 000111 opc=11)
        if w & 0xffbe_7c00 == 0x1e22_4000 && (w >> 15) & 1 == 0 {
            // handled below by exact patterns
        }
        if w & 0xffff_fc00 == 0x1e23_c000 {
            let x = self.fp[((w >> 5) & 31) as usize] as u32;
            self.set_q((w & 31) as usize, u128::from(to_f16(x as u64, false)));
            return Some(());
        }
        if w & 0xffff_fc00 == 0x1e63_c000 {
            let x = self.fp[((w >> 5) & 31) as usize];
            self.set_q((w & 31) as usize, u128::from(to_f16(x, true)));
            return Some(());
        }
        // FJCVTZS Wd, Dn
        if w & 0xffff_fc00 == 0x1e7e_0000 {
            let x = f64::from_bits(self.fp[((w >> 5) & 31) as usize]);
            let (res, exact) = if x.is_nan() || x.is_infinite() {
                (0u32, false)
            } else {
                let t = x.trunc();
                let m = t.rem_euclid(4294967296.0);
                (
                    m as u64 as u32,
                    t == x && t >= -2147483648.0 && t <= 2147483647.0,
                )
            };
            self.write(w & 31, u64::from(res));
            self.n = false;
            self.z = exact;
            self.c = false;
            self.v = false;
            return Some(());
        }
        None
    }
}
