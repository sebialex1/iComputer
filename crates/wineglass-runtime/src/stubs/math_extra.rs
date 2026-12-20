//! libm coverage for Darwin AArch64: scalar double/float math (FP args in
//! d0..d2 / s0..s2), integer-returning rounding, nan(), modf, fma, sincos_stret.
//! Darwin libm does not set errno (math_errhandling is MATH_ERREXCEPT), so
//! none of these report errno.
use crate::stubs::{stub_handler, StubArgs, StubOutcome, StubRegistry};

fn d(a: &StubArgs, i: usize) -> f64 {
    f64::from_bits(a.fp[i])
}
fn s(a: &StubArgs, i: usize) -> f32 {
    f32::from_bits(a.fp[i] as u32)
}
fn rd(v: f64) -> StubOutcome {
    StubOutcome::ReturnFloat(v.to_bits())
}
fn rs(v: f32) -> StubOutcome {
    StubOutcome::ReturnFloat(v.to_bits() as u64)
}

pub fn fmin_c(x: f64, y: f64) -> f64 {
    if x.is_nan() {
        y
    } else if y.is_nan() {
        x
    } else {
        x.min(y)
    }
}
pub fn fmax_c(x: f64, y: f64) -> f64 {
    if x.is_nan() {
        y
    } else if y.is_nan() {
        x
    } else {
        x.max(y)
    }
}
pub fn fdim_c(x: f64, y: f64) -> f64 {
    if x.is_nan() || y.is_nan() {
        f64::NAN
    } else if x > y {
        x - y
    } else {
        0.0
    }
}
/// C `remainder`: x - n*y with n = round-half-even(x/y).
pub fn remainder_c(x: f64, y: f64) -> f64 {
    if y == 0.0 || x.is_infinite() || x.is_nan() || y.is_nan() {
        return f64::NAN;
    }
    if y.is_infinite() {
        return x;
    }
    let n = (x / y).round_ties_even();
    let r = (-n).mul_add(y, x);
    if r == 0.0 {
        0.0f64.copysign(x)
    } else {
        r
    }
}
/// Saturating C `lround`/`llround` (arm64 fcvtas semantics; NaN -> 0).
pub fn lround_c(x: f64) -> i64 {
    x.round() as i64
}
pub fn lrint_c(x: f64) -> i64 {
    x.round_ties_even() as i64
}

macro_rules! unary {
    ($reg:expr, $($name:literal => $f:expr),* $(,)?) => {$(
        $reg.register($name, stub_handler(|a, _, _| {
            let f: fn(f64) -> f64 = $f;
            rd(f(d(a, 0)))
        }));
        $reg.register(concat!($name, "f"), stub_handler(|a, _, _| {
            let f: fn(f64) -> f64 = $f;
            // Compute in f64 then round once: correctly rounded for the
            // exactly-representable cases (floor/round/trunc/sqrt/...).
            rs(f(s(a, 0) as f64) as f32)
        }));
    )*};
}
macro_rules! binary {
    ($reg:expr, $($name:literal => $f:expr),* $(,)?) => {$(
        $reg.register($name, stub_handler(|a, _, _| {
            let f: fn(f64, f64) -> f64 = $f;
            rd(f(d(a, 0), d(a, 1)))
        }));
        $reg.register(concat!($name, "f"), stub_handler(|a, _, _| {
            let f: fn(f64, f64) -> f64 = $f;
            rs(f(s(a, 0) as f64, s(a, 1) as f64) as f32)
        }));
    )*};
}

pub(crate) fn install(reg: &mut StubRegistry) {
    unary!(reg,
        "floor" => f64::floor, "ceil" => f64::ceil, "round" => f64::round,
        "trunc" => f64::trunc, "sqrt" => f64::sqrt, "cbrt" => f64::cbrt,
        "fabs" => f64::abs, "rint" => f64::round_ties_even,
        "nearbyint" => f64::round_ties_even,
        "exp" => f64::exp, "exp2" => f64::exp2, "expm1" => f64::exp_m1,
        "log" => f64::ln, "log2" => f64::log2, "log10" => f64::log10,
        "log1p" => f64::ln_1p,
        "sin" => f64::sin, "cos" => f64::cos, "tan" => f64::tan,
        "asin" => f64::asin, "acos" => f64::acos, "atan" => f64::atan,
        "sinh" => f64::sinh, "cosh" => f64::cosh, "tanh" => f64::tanh,
        "asinh" => f64::asinh, "acosh" => f64::acosh, "atanh" => f64::atanh,
        "exp10" => |x| 10f64.powf(x), "__exp10" => |x| 10f64.powf(x),
    );
    // Single-precision transcendental results should come from f32 libm, not a
    // double round-trip; override the generic f32 entries for those.
    macro_rules! f32_native {
        ($($name:literal => $f:expr),* $(,)?) => {$(
            reg.register($name, stub_handler(|a, _, _| {
                let f: fn(f32) -> f32 = $f;
                rs(f(s(a, 0)))
            }));
        )*};
    }
    f32_native!(
        "expf" => f32::exp, "exp2f" => f32::exp2, "expm1f" => f32::exp_m1,
        "logf" => f32::ln, "log2f" => f32::log2, "log10f" => f32::log10,
        "log1pf" => f32::ln_1p, "sinf" => f32::sin, "cosf" => f32::cos,
        "tanf" => f32::tan, "asinf" => f32::asin, "acosf" => f32::acos,
        "atanf" => f32::atan, "sinhf" => f32::sinh, "coshf" => f32::cosh,
        "tanhf" => f32::tanh, "asinhf" => f32::asinh, "acoshf" => f32::acosh,
        "atanhf" => f32::atanh, "cbrtf" => f32::cbrt,
        "__exp10f" => |x| 10f32.powf(x),
    );
    binary!(reg,
        "pow" => f64::powf, "atan2" => f64::atan2, "hypot" => f64::hypot,
        "fmod" => |x, y| x % y, "copysign" => f64::copysign,
        "fmin" => fmin_c, "fmax" => fmax_c, "fdim" => fdim_c,
        "remainder" => remainder_c,
    );
    reg.register("powf", stub_handler(|a, _, _| rs(s(a, 0).powf(s(a, 1)))));
    reg.register("atan2f", stub_handler(|a, _, _| rs(s(a, 0).atan2(s(a, 1)))));
    reg.register("hypotf", stub_handler(|a, _, _| rs(s(a, 0).hypot(s(a, 1)))));
    reg.register("fmodf", stub_handler(|a, _, _| rs(s(a, 0) % s(a, 1))));
    reg.register(
        "fma",
        stub_handler(|a, _, _| rd(d(a, 0).mul_add(d(a, 1), d(a, 2)))),
    );
    reg.register(
        "fmaf",
        stub_handler(|a, _, _| rs(s(a, 0).mul_add(s(a, 1), s(a, 2)))),
    );
    for n in ["lround", "llround"] {
        reg.register(
            n,
            stub_handler(|a, _, _| StubOutcome::Return(lround_c(d(a, 0)) as u64)),
        );
    }
    for n in ["lroundf", "llroundf"] {
        reg.register(
            n,
            stub_handler(|a, _, _| StubOutcome::Return(lround_c(s(a, 0) as f64) as u64)),
        );
    }
    for n in ["lrint", "llrint"] {
        reg.register(
            n,
            stub_handler(|a, _, _| StubOutcome::Return(lrint_c(d(a, 0)) as u64)),
        );
    }
    for n in ["lrintf", "llrintf"] {
        reg.register(
            n,
            stub_handler(|a, _, _| StubOutcome::Return(lrint_c(s(a, 0) as f64) as u64)),
        );
    }
    // nan(tagp) / nanf(tagp): quiet NaN; the payload tag is ignored.
    reg.register("nan", stub_handler(|_, _, _| rd(f64::NAN)));
    reg.register("nanf", stub_handler(|_, _, _| rs(f32::NAN)));
    // modf(x, double *iptr) / modff(x, float *iptr)
    reg.register(
        "modf",
        stub_handler(|a, mem, _| {
            let x = d(a, 0);
            let i = x.trunc();
            let frac = if x.is_infinite() {
                0.0f64.copysign(x)
            } else {
                (x - i).copysign(x)
            };
            let _ = mem.write_u64(a.args[0], i.to_bits());
            rd(frac)
        }),
    );
    reg.register(
        "modff",
        stub_handler(|a, mem, _| {
            let x = s(a, 0);
            let i = x.trunc();
            let frac = if x.is_infinite() {
                0.0f32.copysign(x)
            } else {
                (x - i).copysign(x)
            };
            let _ = mem.write_u32(a.args[0], i.to_bits());
            rs(frac)
        }),
    );
    // Classification helpers (return int in w0).
    for n in ["__isnand", "__inline_isnand", "isnan"] {
        reg.register(
            n,
            stub_handler(|a, _, _| StubOutcome::Return(d(a, 0).is_nan() as u64)),
        );
    }
    for n in ["__isnanf", "__inline_isnanf"] {
        reg.register(
            n,
            stub_handler(|a, _, _| StubOutcome::Return(s(a, 0).is_nan() as u64)),
        );
    }
    for n in ["__isinfd", "__inline_isinfd"] {
        reg.register(
            n,
            stub_handler(|a, _, _| StubOutcome::Return(d(a, 0).is_infinite() as u64)),
        );
    }
    for n in ["__isinff", "__inline_isinff"] {
        reg.register(
            n,
            stub_handler(|a, _, _| StubOutcome::Return(s(a, 0).is_infinite() as u64)),
        );
    }
    for n in ["__isfinited", "__inline_isfinited"] {
        reg.register(
            n,
            stub_handler(|a, _, _| StubOutcome::Return(d(a, 0).is_finite() as u64)),
        );
    }
    for n in ["__isfinitef", "__inline_isfinitef"] {
        reg.register(
            n,
            stub_handler(|a, _, _| StubOutcome::Return(s(a, 0).is_finite() as u64)),
        );
    }
    for n in ["__signbitd", "__inline_signbitd"] {
        reg.register(
            n,
            stub_handler(|a, _, _| StubOutcome::Return(d(a, 0).is_sign_negative() as u64)),
        );
    }
    for n in ["__signbitf", "__inline_signbitf"] {
        reg.register(
            n,
            stub_handler(|a, _, _| StubOutcome::Return(s(a, 0).is_sign_negative() as u64)),
        );
    }
    reg.register(
        "__fpclassifyd",
        stub_handler(|a, _, _| StubOutcome::Return(classify(d(a, 0).classify()))),
    );
    reg.register(
        "__fpclassifyf",
        stub_handler(|a, _, _| StubOutcome::Return(classify(s(a, 0).classify()))),
    );
    // Darwin returns {sin, cos} in d0/d1 (s0/s1 for float).
    reg.register(
        "__sincos_stret",
        stub_handler(|a, _, _| {
            let (sn, cs) = d(a, 0).sin_cos();
            StubOutcome::ReturnRect([sn.to_bits(), cs.to_bits(), 0, 0])
        }),
    );
    reg.register(
        "__sincosf_stret",
        stub_handler(|a, _, _| {
            let (sn, cs) = s(a, 0).sin_cos();
            StubOutcome::ReturnRect([sn.to_bits() as u64, cs.to_bits() as u64, 0, 0])
        }),
    );
}

/// Darwin FP_* values: NAN 1, INFINITE 2, ZERO 3, NORMAL 4, SUBNORMAL 5.
fn classify(c: std::num::FpCategory) -> u64 {
    use std::num::FpCategory::*;
    match c {
        Nan => 1,
        Infinite => 2,
        Zero => 3,
        Normal => 4,
        Subnormal => 5,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stubs::GuestMemory;

    fn call(
        reg: &mut StubRegistry,
        mem: &mut GuestMemory,
        n: &str,
        args: [u64; 8],
        fp: [u64; 8],
    ) -> StubOutcome {
        reg.dispatch_fp(n, args, fp, 0, 0, 0, [0; 31], mem).unwrap()
    }
    fn fp1(x: f64) -> [u64; 8] {
        let mut a = [0; 8];
        a[0] = x.to_bits();
        a
    }
    fn fp2(x: f64, y: f64) -> [u64; 8] {
        let mut a = fp1(x);
        a[1] = y.to_bits();
        a
    }
    fn f1(x: f32) -> [u64; 8] {
        let mut a = [0; 8];
        a[0] = x.to_bits() as u64;
        a
    }
    fn setup() -> (StubRegistry, GuestMemory) {
        let mut r = StubRegistry::new();
        install(&mut r);
        let mut m = GuestMemory::new();
        m.map_region(0x1000, 0x1000);
        (r, m)
    }
    fn dv(o: StubOutcome) -> f64 {
        match o {
            StubOutcome::ReturnFloat(b) => f64::from_bits(b),
            o => panic!("{o:?}"),
        }
    }
    fn sv(o: StubOutcome) -> f32 {
        match o {
            StubOutcome::ReturnFloat(b) => f32::from_bits(b as u32),
            o => panic!("{o:?}"),
        }
    }

    #[test]
    fn rounding_and_basics() {
        let (mut r, mut m) = setup();
        let z = [0u64; 8];
        assert_eq!(dv(call(&mut r, &mut m, "floor", z, fp1(-1.5))), -2.0);
        assert_eq!(dv(call(&mut r, &mut m, "ceil", z, fp1(-1.5))), -1.0);
        assert_eq!(dv(call(&mut r, &mut m, "round", z, fp1(2.5))), 3.0);
        assert_eq!(dv(call(&mut r, &mut m, "round", z, fp1(-2.5))), -3.0);
        assert_eq!(dv(call(&mut r, &mut m, "trunc", z, fp1(-2.7))), -2.0);
        assert_eq!(dv(call(&mut r, &mut m, "rint", z, fp1(2.5))), 2.0);
        assert_eq!(dv(call(&mut r, &mut m, "sqrt", z, fp1(9.0))), 3.0);
        assert_eq!(dv(call(&mut r, &mut m, "hypot", z, fp2(3.0, 4.0))), 5.0);
        assert_eq!(dv(call(&mut r, &mut m, "pow", z, fp2(2.0, 10.0))), 1024.0);
        assert_eq!(dv(call(&mut r, &mut m, "fmod", z, fp2(7.5, 2.0))), 1.5);
        assert_eq!(dv(call(&mut r, &mut m, "fmod", z, fp2(-7.5, 2.0))), -1.5);
        assert_eq!(
            dv(call(&mut r, &mut m, "atan2", z, fp2(1.0, 1.0))),
            std::f64::consts::FRAC_PI_4
        );
        assert_eq!(dv(call(&mut r, &mut m, "exp", z, fp1(0.0))), 1.0);
        assert_eq!(dv(call(&mut r, &mut m, "log", z, fp1(1.0))), 0.0);
        assert_eq!(dv(call(&mut r, &mut m, "log2", z, fp1(8.0))), 3.0);
        assert_eq!(dv(call(&mut r, &mut m, "sin", z, fp1(0.0))), 0.0);
        assert_eq!(dv(call(&mut r, &mut m, "cos", z, fp1(0.0))), 1.0);
        assert_eq!(dv(call(&mut r, &mut m, "tan", z, fp1(0.0))), 0.0);
        assert_eq!(dv(call(&mut r, &mut m, "fmin", z, fp2(f64::NAN, 2.0))), 2.0);
        assert_eq!(dv(call(&mut r, &mut m, "fmax", z, fp2(1.0, 2.0))), 2.0);
        assert_eq!(
            dv(call(&mut r, &mut m, "copysign", z, fp2(3.0, -0.0))),
            -3.0
        );
        assert_eq!(
            dv(call(&mut r, &mut m, "remainder", z, fp2(7.0, 2.0))),
            -1.0
        );
        assert!(dv(call(&mut r, &mut m, "nan", z, [0; 8])).is_nan());
        assert!(dv(call(&mut r, &mut m, "sqrt", z, fp1(-1.0))).is_nan());
    }

    #[test]
    fn float_variants_use_s_registers() {
        let (mut r, mut m) = setup();
        let z = [0u64; 8];
        assert_eq!(sv(call(&mut r, &mut m, "floorf", z, f1(-1.5))), -2.0);
        assert_eq!(sv(call(&mut r, &mut m, "sqrtf", z, f1(16.0))), 4.0);
        assert_eq!(sv(call(&mut r, &mut m, "roundf", z, f1(0.5))), 1.0);
        let mut a = f1(2.0);
        a[1] = 3.0f32.to_bits() as u64;
        assert_eq!(sv(call(&mut r, &mut m, "powf", z, a)), 8.0);
        assert_eq!(
            sv(call(&mut r, &mut m, "hypotf", z, {
                let mut b = f1(3.0);
                b[1] = 4.0f32.to_bits() as u64;
                b
            })),
            5.0
        );
        assert_eq!(sv(call(&mut r, &mut m, "cosf", z, f1(0.0))), 1.0);
    }

    #[test]
    fn integer_returns() {
        let (mut r, mut m) = setup();
        let z = [0u64; 8];
        let v = |o| match o {
            StubOutcome::Return(v) => v as i64,
            o => panic!("{o:?}"),
        };
        assert_eq!(v(call(&mut r, &mut m, "lround", z, fp1(-2.5))), -3);
        assert_eq!(v(call(&mut r, &mut m, "lround", z, fp1(2.4))), 2);
        assert_eq!(
            v(call(&mut r, &mut m, "llround", z, fp1(1e10 + 0.5))),
            10_000_000_001
        );
        assert_eq!(v(call(&mut r, &mut m, "lrint", z, fp1(2.5))), 2);
        assert_eq!(v(call(&mut r, &mut m, "lround", z, fp1(f64::NAN))), 0);
        assert_eq!(v(call(&mut r, &mut m, "lround", z, fp1(1e30))), i64::MAX);
        assert_eq!(v(call(&mut r, &mut m, "__isnand", z, fp1(f64::NAN))), 1);
        assert_eq!(v(call(&mut r, &mut m, "__isnand", z, fp1(1.0))), 0);
        assert_eq!(v(call(&mut r, &mut m, "__fpclassifyd", z, fp1(0.0))), 3);
    }

    #[test]
    fn modf_and_sincos() {
        let (mut r, mut m) = setup();
        let mut a = [0u64; 8];
        a[0] = 0x1000;
        assert_eq!(dv(call(&mut r, &mut m, "modf", a, fp1(-3.25))), -0.25);
        assert_eq!(f64::from_bits(m.read_u64(0x1000).unwrap()), -3.0);
        let z = [0u64; 8];
        assert_eq!(
            call(&mut r, &mut m, "__sincosf_stret", z, f1(0.0)),
            StubOutcome::ReturnRect([0, 1.0f32.to_bits() as u64, 0, 0])
        );
        assert_eq!(
            call(&mut r, &mut m, "__sincos_stret", z, fp1(0.0)),
            StubOutcome::ReturnRect([0, 1.0f64.to_bits(), 0, 0])
        );
    }
}
