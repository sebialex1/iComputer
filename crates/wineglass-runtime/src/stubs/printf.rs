//! C99 printf-family formatting for Darwin AArch64 guests.
//!
//! Apple ARM64 passes every variadic argument in 8-byte stack slots, and a
//! `va_list` is a plain pointer to the next slot, so one slot reader serves
//! both `printf(...)` (slots start at SP) and `vprintf(fmt, va)`.
//! `format_c` is pure (no guest access except via the supplied closures) so it
//! can be tested with exact expected strings.
use crate::stubs::{stub_handler, GuestMemory, HeapState, StubArgs, StubOutcome, StubRegistry};
use std::sync::{Arc, Mutex};

const MAX_FIELD: usize = 1 << 16;
const MAX_OUT: usize = 16 * 1024 * 1024;
const MAX_STR: usize = 1 << 20;

#[derive(Default, Clone, Copy)]
struct Spec {
    left: bool,
    plus: bool,
    space: bool,
    alt: bool,
    zero: bool,
    width: usize,
    prec: Option<usize>,
}

fn pad(out: &mut Vec<u8>, s: Spec, prefix: &[u8], body: &[u8], zero_ok: bool) {
    let len = prefix.len() + body.len();
    let fill = s.width.saturating_sub(len);
    if s.left {
        out.extend_from_slice(prefix);
        out.extend_from_slice(body);
        out.extend(std::iter::repeat_n(b' ', fill));
    } else if s.zero && zero_ok {
        out.extend_from_slice(prefix);
        out.extend(std::iter::repeat_n(b'0', fill));
        out.extend_from_slice(body);
    } else {
        out.extend(std::iter::repeat_n(b' ', fill));
        out.extend_from_slice(prefix);
        out.extend_from_slice(body);
    }
}

/// Exponent form of `d` with `p` fractional digits: "d.ddde+XX".
fn exp_form(d: f64, p: usize, upper: bool) -> String {
    let raw = format!("{:.*e}", p, d.abs());
    let (m, e) = raw.split_once('e').unwrap_or((&raw, "0"));
    let e: i32 = e.parse().unwrap_or(0);
    let s = format!("{m}e{}{:02}", if e < 0 { '-' } else { '+' }, e.abs());
    if upper {
        s.to_uppercase()
    } else {
        s
    }
}

fn strip_zeros(s: &str) -> String {
    let (mant, exp) = match s.find(['e', 'E']) {
        Some(i) => (&s[..i], &s[i..]),
        None => (s, ""),
    };
    let mant = if mant.contains('.') {
        mant.trim_end_matches('0').trim_end_matches('.')
    } else {
        mant
    };
    format!("{mant}{exp}")
}

fn hex_float(d: f64, prec: Option<usize>, alt: bool, upper: bool) -> String {
    let bits = d.abs().to_bits();
    let exp_bits = ((bits >> 52) & 0x7ff) as i64;
    let mut frac = bits & ((1u64 << 52) - 1);
    let (mut lead, mut exp) = if exp_bits == 0 {
        if frac == 0 {
            (0u64, 0i64)
        } else {
            (0, -1022)
        }
    } else {
        (1, exp_bits - 1023)
    };
    let mut digits = 13usize;
    if let Some(p) = prec {
        if p < 13 {
            let shift = (13 - p) * 4;
            let rem = frac & ((1u64 << shift) - 1);
            frac >>= shift;
            let half = 1u64 << (shift - 1);
            if rem > half || (rem == half && (frac & 1 == 1 || (p == 0 && lead & 1 == 1))) {
                frac += 1;
                if frac >> (p * 4) != 0 {
                    frac = 0;
                    lead += 1;
                }
            }
            if lead > 1 {
                lead = 1;
                exp += 1;
            }
            digits = p;
        }
    }
    let mut f = if digits == 0 {
        String::new()
    } else {
        format!("{:0w$x}", frac, w = digits)
    };
    match prec {
        None => f = f.trim_end_matches('0').to_string(),
        Some(p) if p > 13 => f.push_str(&"0".repeat(p - 13)),
        _ => {}
    }
    let dot = if f.is_empty() && !alt { "" } else { "." };
    let s = format!(
        "0x{lead}{dot}{f}p{}{}",
        if exp < 0 { '-' } else { '+' },
        exp.abs()
    );
    if upper {
        s.to_uppercase()
    } else {
        s
    }
}

fn format_float(out: &mut Vec<u8>, s: Spec, conv: u8, d: f64) {
    let upper = conv.is_ascii_uppercase();
    let neg = d.is_sign_negative() && !d.is_nan();
    let sign: &[u8] = if neg {
        b"-"
    } else if s.plus {
        b"+"
    } else if s.space {
        b" "
    } else {
        b""
    };
    if !d.is_finite() {
        let t = match (d.is_nan(), upper) {
            (true, false) => "nan",
            (true, true) => "NAN",
            (false, false) => "inf",
            (false, true) => "INF",
        };
        pad(out, s, sign, t.as_bytes(), false);
        return;
    }
    let p = s.prec.unwrap_or(6).min(MAX_FIELD);
    let (prefix_extra, body): (&[u8], String) = match conv.to_ascii_lowercase() {
        b'f' => {
            let mut t = format!("{:.*}", p, d.abs());
            if p == 0 && s.alt {
                t.push('.');
            }
            (b"", t)
        }
        b'e' => {
            let mut t = exp_form(d, p, upper);
            if p == 0 && s.alt {
                t = t.replacen(
                    if upper { "E" } else { "e" },
                    if upper { ".E" } else { ".e" },
                    1,
                );
            }
            (b"", t)
        }
        b'g' => {
            let pp = if p == 0 { 1 } else { p };
            let e: i32 = exp_form(d, pp - 1, false)
                .split_once('e')
                .and_then(|(_, e)| e.parse().ok())
                .unwrap_or(0);
            let mut t = if e >= -4 && (e as i64) < pp as i64 {
                format!("{:.*}", (pp as i64 - 1 - e as i64).max(0) as usize, d.abs())
            } else {
                exp_form(d, pp - 1, upper)
            };
            if !s.alt {
                t = strip_zeros(&t);
            } else if !t.contains('.') {
                t = match t.find(['e', 'E']) {
                    Some(i) => format!("{}.{}", &t[..i], &t[i..]),
                    None => format!("{t}."),
                };
            }
            (b"", t)
        }
        _ => {
            let t = hex_float(d, s.prec, s.alt, upper);
            // Zero padding goes after the "0x" prefix.
            let (pre, rest) = t.split_at(2);
            let mut full = Vec::from(sign);
            full.extend_from_slice(pre.as_bytes());
            pad(out, s, &full, rest.as_bytes(), true);
            return;
        }
    };
    let _ = prefix_extra;
    pad(out, s, sign, body.as_bytes(), true);
}

fn format_int(out: &mut Vec<u8>, s: Spec, conv: u8, raw: u64, len: Len) {
    let signed = matches!(conv, b'd' | b'i');
    let (neg, mag): (bool, u64) = if signed {
        let v: i64 = match len {
            Len::Hh => raw as i8 as i64,
            Len::H => raw as i16 as i64,
            Len::None => raw as i32 as i64,
            Len::L => raw as i64,
        };
        (v < 0, v.unsigned_abs())
    } else {
        let v = match len {
            Len::Hh => raw as u8 as u64,
            Len::H => raw as u16 as u64,
            Len::None => raw as u32 as u64,
            Len::L => raw,
        };
        (false, v)
    };
    let mut digits = match conv {
        b'x' => format!("{mag:x}"),
        b'X' => format!("{mag:X}"),
        b'o' => format!("{mag:o}"),
        _ => mag.to_string(),
    };
    if s.prec == Some(0) && mag == 0 {
        digits.clear();
    }
    if let Some(p) = s.prec {
        let p = p.min(MAX_FIELD);
        if digits.len() < p {
            digits = format!("{}{digits}", "0".repeat(p - digits.len()));
        }
    }
    if conv == b'o' && s.alt && !digits.starts_with('0') {
        digits.insert(0, '0');
    }
    let prefix: &[u8] = if signed {
        if neg {
            b"-"
        } else if s.plus {
            b"+"
        } else if s.space {
            b" "
        } else {
            b""
        }
    } else if s.alt && mag != 0 && conv == b'x' {
        b"0x"
    } else if s.alt && mag != 0 && conv == b'X' {
        b"0X"
    } else {
        b""
    };
    pad(out, s, prefix, digits.as_bytes(), s.prec.is_none());
}

#[derive(Clone, Copy)]
enum Len {
    Hh,
    H,
    None,
    L,
}

/// Format `fmt` (without NUL). `next` yields successive 8-byte variadic slots;
/// `read_str(ptr, max_len)` returns the bytes of a guest C string, or `None`
/// if unreadable. Returns the full (untruncated) output.
pub fn format_c(
    fmt: &[u8],
    read_str: &dyn Fn(u64, Option<usize>, bool) -> Option<Vec<u8>>,
    next: &mut dyn FnMut() -> u64,
) -> Vec<u8> {
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < fmt.len() && out.len() < MAX_OUT {
        let c = fmt[i];
        i += 1;
        if c != b'%' {
            out.push(c);
            continue;
        }
        let mut s = Spec::default();
        while let Some(&f) = fmt.get(i) {
            match f {
                b'-' => s.left = true,
                b'+' => s.plus = true,
                b' ' => s.space = true,
                b'#' => s.alt = true,
                b'0' => s.zero = true,
                _ => break,
            }
            i += 1;
        }
        if fmt.get(i) == Some(&b'*') {
            i += 1;
            let w = next() as i32;
            s.left |= w < 0;
            s.width = (w.unsigned_abs() as usize).min(MAX_FIELD);
        } else {
            while let Some(d) = fmt.get(i).filter(|b| b.is_ascii_digit()) {
                s.width = (s.width * 10 + (d - b'0') as usize).min(MAX_FIELD);
                i += 1;
            }
        }
        if fmt.get(i) == Some(&b'.') {
            i += 1;
            if fmt.get(i) == Some(&b'*') {
                i += 1;
                let p = next() as i32;
                s.prec = (p >= 0).then_some((p as usize).min(MAX_FIELD));
            } else {
                let mut p = 0usize;
                while let Some(d) = fmt.get(i).filter(|b| b.is_ascii_digit()) {
                    p = (p * 10 + (d - b'0') as usize).min(MAX_FIELD);
                    i += 1;
                }
                s.prec = Some(p);
            }
        }
        let mut len = Len::None;
        loop {
            match fmt.get(i) {
                Some(b'h') => {
                    len = if matches!(len, Len::H) {
                        Len::Hh
                    } else {
                        Len::H
                    };
                }
                Some(b'l' | b'z' | b'j' | b't' | b'q' | b'L') => len = Len::L,
                _ => break,
            }
            i += 1;
        }
        let wide = i > 0 && fmt.get(i - 1) == Some(&b'l');
        let Some(&conv) = fmt.get(i) else {
            break;
        };
        i += 1;
        match conv {
            b'%' => out.push(b'%'),
            b'd' | b'i' | b'u' | b'x' | b'X' | b'o' => format_int(&mut out, s, conv, next(), len),
            b'D' | b'U' | b'O' => {
                format_int(&mut out, s, conv.to_ascii_lowercase(), next(), Len::L)
            }
            b'p' => {
                let v = next();
                let mut t = s;
                t.alt = false;
                t.prec = None;
                pad(&mut out, t, b"0x", format!("{v:x}").as_bytes(), true);
            }
            b'c' => {
                let v = next();
                if wide {
                    let ch = char::from_u32(v as u32).unwrap_or('?');
                    let mut b = [0u8; 4];
                    pad(&mut out, s, b"", ch.encode_utf8(&mut b).as_bytes(), false);
                } else {
                    pad(&mut out, s, b"", &[v as u8], false);
                }
            }
            b's' | b'S' => {
                let ptr = next();
                let wide = wide || conv == b'S';
                let bytes = if ptr == 0 {
                    // Darwin libc prints "(null)" (precision still applies).
                    b"(null)".to_vec()
                } else {
                    read_str(ptr, s.prec, wide).unwrap_or_else(|| b"(null)".to_vec())
                };
                let n = s.prec.map_or(bytes.len(), |p| p.min(bytes.len()));
                pad(&mut out, s, b"", &bytes[..n], false);
            }
            b'f' | b'F' | b'e' | b'E' | b'g' | b'G' | b'a' | b'A' => {
                format_float(&mut out, s, conv, f64::from_bits(next()));
            }
            b'n' => {
                let _ = next();
            }
            other => {
                out.push(b'%');
                out.push(other);
            }
        }
    }
    out
}

fn guest_reader(mem: &GuestMemory) -> impl Fn(u64, Option<usize>, bool) -> Option<Vec<u8>> + '_ {
    move |ptr, max, wide| {
        let limit = max.map_or(MAX_STR, |m| m.min(MAX_STR));
        let mut v = Vec::new();
        if wide {
            for k in 0..limit as u64 {
                let w = mem.read_u32(ptr.checked_add(k * 4)?).ok()?;
                if w == 0 {
                    break;
                }
                let mut b = [0u8; 4];
                v.extend_from_slice(
                    char::from_u32(w)
                        .unwrap_or('?')
                        .encode_utf8(&mut b)
                        .as_bytes(),
                );
            }
        } else {
            for k in 0..limit as u64 {
                let b = mem.read_u8(ptr.checked_add(k)?).ok()?;
                if b == 0 {
                    break;
                }
                v.push(b);
            }
        }
        Some(v)
    }
}

fn read_fmt(mem: &GuestMemory, ptr: u64) -> Vec<u8> {
    guest_reader(mem)(ptr, None, false).unwrap_or_default()
}

/// Format with variadic slots read from the stack at `a.sp`.
fn fmt_stack(a: &StubArgs, mem: &GuestMemory, fmt_idx: usize) -> Vec<u8> {
    let fmt = read_fmt(mem, a.args[fmt_idx]);
    let mut slot = 0u64;
    let sp = a.sp;
    format_c(&fmt, &guest_reader(mem), &mut || {
        let v = if sp == 0 {
            0
        } else {
            mem.read_u64(sp.wrapping_add(slot * 8)).unwrap_or(0)
        };
        slot += 1;
        v
    })
}

/// Format with a Darwin `va_list` (pointer to the next 8-byte slot).
fn fmt_va(a: &StubArgs, mem: &GuestMemory, fmt_idx: usize, va_idx: usize) -> Vec<u8> {
    let fmt = read_fmt(mem, a.args[fmt_idx]);
    let mut va = a.args[va_idx];
    format_c(&fmt, &guest_reader(mem), &mut || {
        let v = mem.read_u64(va).unwrap_or(0);
        va = va.wrapping_add(8);
        v
    })
}

fn store_bounded(mem: &mut GuestMemory, dst: u64, cap: usize, text: &[u8]) {
    if cap > 0 && dst != 0 {
        let n = text.len().min(cap - 1);
        let _ = mem.write_bytes(dst, &text[..n]);
        let _ = mem.write_bytes(dst + n as u64, &[0]);
    }
}

fn ret(text: &[u8]) -> StubOutcome {
    StubOutcome::Return(text.len().min(i32::MAX as usize) as u64)
}

fn emit_stream(fp: u64, text: &[u8]) {
    if fp <= 2 {
        let n = text.len().min(4096);
        eprintln!(
            "[guest-stdio] {}",
            String::from_utf8_lossy(&text[..n]).trim_end()
        );
    }
}

pub(crate) fn install(reg: &mut StubRegistry, heap: Arc<Mutex<HeapState>>) {
    // Same opt-in success trace as the legacy handlers, so diagnostics and the
    // hot_libc_success_trace_is_opt_in contract are unchanged.
    let verbose =
        std::env::var_os("WINEGLASS_VERBOSE_RUNTIME_TRACE").is_some_and(|value| value == "1");
    reg.register(
        "printf",
        stub_handler(|a, mem, out| {
            let t = fmt_stack(a, mem, 0);
            out.extend_from_slice(&t);
            ret(&t)
        }),
    );
    reg.register(
        "vprintf",
        stub_handler(|a, mem, out| {
            let t = fmt_va(a, mem, 0, 1);
            out.extend_from_slice(&t);
            ret(&t)
        }),
    );
    reg.register(
        "fprintf",
        stub_handler(|a, mem, _| {
            let t = fmt_stack(a, mem, 1);
            emit_stream(a.args[0], &t);
            ret(&t)
        }),
    );
    reg.register(
        "vfprintf",
        stub_handler(|a, mem, _| {
            let t = fmt_va(a, mem, 1, 2);
            emit_stream(a.args[0], &t);
            ret(&t)
        }),
    );
    reg.register(
        "dprintf",
        stub_handler(|a, mem, out| {
            let t = fmt_stack(a, mem, 1);
            if a.args[0] == 1 {
                out.extend_from_slice(&t);
            } else {
                emit_stream(a.args[0], &t);
            }
            ret(&t)
        }),
    );
    reg.register(
        "snprintf",
        stub_handler(move |a, mem, _| {
            let t = fmt_stack(a, mem, 2);
            store_bounded(mem, a.args[0], a.args[1] as usize, &t);
            if verbose {
                let shown = String::from_utf8_lossy(&t);
                eprintln!(
                    "[wineglass:stub] snprintf -> {shown:?} call_site=0x{:x}",
                    a.call_site
                );
            }
            ret(&t)
        }),
    );
    reg.register(
        "vsnprintf",
        stub_handler(move |a, mem, _| {
            let t = fmt_va(a, mem, 2, 3);
            store_bounded(mem, a.args[0], a.args[1] as usize, &t);
            if verbose {
                let shown = String::from_utf8_lossy(&t);
                eprintln!(
                    "[wineglass:stub] snprintf -> {shown:?} call_site=0x{:x}",
                    a.call_site
                );
            }
            ret(&t)
        }),
    );
    reg.register(
        "sprintf",
        stub_handler(move |a, mem, _| {
            let t = fmt_stack(a, mem, 1);
            store_bounded(mem, a.args[0], t.len() + 1, &t);
            if verbose {
                let shown = String::from_utf8_lossy(&t);
                eprintln!(
                    "[wineglass:stub] snprintf -> {shown:?} call_site=0x{:x}",
                    a.call_site
                );
            }
            ret(&t)
        }),
    );
    reg.register(
        "vsprintf",
        stub_handler(|a, mem, _| {
            let t = fmt_va(a, mem, 1, 2);
            store_bounded(mem, a.args[0], t.len() + 1, &t);
            ret(&t)
        }),
    );
    for (name, va) in [("asprintf", false), ("vasprintf", true)] {
        let heap = heap.clone();
        reg.register(
            name,
            stub_handler(move |a, mem, _| {
                let t = if va {
                    fmt_va(a, mem, 1, 2)
                } else {
                    fmt_stack(a, mem, 1)
                };
                let fail = |errno| StubOutcome::ReturnWithErrno {
                    value: u64::MAX,
                    errno,
                };
                let p = heap.lock().unwrap().alloc(t.len() as u64 + 1);
                if p == 0 {
                    return fail(12);
                }
                let mut z = t.clone();
                z.push(0);
                if mem.write_bytes(p, &z).is_err() || mem.write_u64(a.args[0], p).is_err() {
                    heap.lock().unwrap().free(p);
                    return fail(14);
                }
                ret(&t)
            }),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(fmt: &str, args: &[u64]) -> String {
        let mut it = args.iter().copied();
        let rd = |_p: u64, _m: Option<usize>, _w: bool| Some(b"hello".to_vec());
        String::from_utf8(format_c(fmt.as_bytes(), &rd, &mut || {
            it.next().unwrap_or(0)
        }))
        .unwrap()
    }
    fn d(x: f64) -> u64 {
        x.to_bits()
    }

    #[test]
    fn integers() {
        assert_eq!(
            f(
                "%d|%5d|%-5d|%05d|%+d|% d",
                &[(-42i32) as u32 as u64, 42, 42, 42, 42, 42]
            ),
            "-42|   42|42   |00042|+42| 42"
        );
        assert_eq!(f("%ld", &[i64::MIN as u64]), "-9223372036854775808");
        assert_eq!(
            f("%lld %llu", &[u64::MAX, u64::MAX]),
            "-1 18446744073709551615"
        );
        assert_eq!(
            f("%zu %zx %jd %td", &[1 << 40, 255, 7, 8]),
            "1099511627776 ff 7 8"
        );
        assert_eq!(
            f("%hhd %hd %hu", &[0x1ff, 0x18000, 0x1ffff]),
            "-1 -32768 65535"
        );
        assert_eq!(
            f("%x %X %#x %#X %#o %o", &[255, 255, 255, 255, 8, 8]),
            "ff FF 0xff 0XFF 010 10"
        );
        assert_eq!(
            f("%#x|%.0d|%.3d|%8.3d|%-8.3d|", &[0, 0, 5, 5, 5]),
            "0||005|     005|005     |"
        );
        assert_eq!(f("%08.3d", &[5]), "     005");
        assert_eq!(f("%*d|%-*d|%.*d", &[4, 7, 4, 7, 3, 7]), "   7|7   |007");
        assert_eq!(f("%*d", &[(-4i32) as u32 as u64, 7]), "7   ");
        assert_eq!(f("%u", &[(-1i32) as u32 as u64]), "4294967295");
        assert_eq!(f("100%% %y", &[]), "100% %y");
    }

    #[test]
    fn pointers_chars_strings() {
        assert_eq!(f("%p", &[0x1234abcd]), "0x1234abcd");
        assert_eq!(f("%p", &[0]), "0x0");
        assert_eq!(f("%c%c|%3c|%-3c|", &[65, 66, 67, 68]), "AB|  C|D  |");
        assert_eq!(
            f("%s|%8s|%-8s|%.2s", &[1, 1, 1, 1]),
            "hello|   hello|hello   |he"
        );
        assert_eq!(f("%s|%.3s", &[0, 0]), "(null)|(nu");
    }

    #[test]
    fn floats_fixed_exp() {
        assert_eq!(f("%f", &[d(3.14159265)]), "3.141593");
        assert_eq!(
            f("%.2f|%.0f|%#.0f", &[d(2.675), d(2.5), d(2.5)]),
            "2.67|2|2."
        );
        assert_eq!(
            f(
                "%8.3f|%-8.3f|%08.3f|%+.1f",
                &[d(-1.5), d(1.5), d(-1.5), d(1.0)]
            ),
            "  -1.500|1.500   |-001.500|+1.0"
        );
        assert_eq!(f("%e", &[d(12345.678)]), "1.234568e+04");
        assert_eq!(f("%E", &[d(0.000123)]), "1.230000E-04");
        assert_eq!(f("%.0e|%.3e", &[d(5.0), d(0.0)]), "5e+00|0.000e+00");
        assert_eq!(f("%e", &[d(1e100)]), "1.000000e+100");
        assert_eq!(
            f(
                "%f|%F|%e|%E",
                &[
                    d(f64::INFINITY),
                    d(f64::NEG_INFINITY),
                    d(f64::NAN),
                    d(f64::NAN)
                ]
            ),
            "inf|-INF|nan|NAN"
        );
        assert_eq!(f("%06f", &[d(f64::INFINITY)]), "   inf");
        assert_eq!(f("%f", &[d(-0.0)]), "-0.000000");
    }

    #[test]
    fn floats_g() {
        assert_eq!(
            f("%g|%g|%g", &[d(100000.0), d(1000000.0), d(0.0001)]),
            "100000|1e+06|0.0001"
        );
        assert_eq!(f("%g|%g", &[d(0.00001), d(0.5)]), "1e-05|0.5");
        assert_eq!(f("%g|%G", &[d(1234567.0), d(1e-10)]), "1.23457e+06|1E-10");
        assert_eq!(
            f(
                "%.3g|%.10g|%#g|%g",
                &[d(3.14159), d(3.14159), d(1.0), d(0.0)]
            ),
            "3.14|3.14159|1.00000|0"
        );
        assert_eq!(
            f("%.0g|%10g|%-10g|", &[d(2.5), d(1.5), d(1.5)]),
            "2|       1.5|1.5       |"
        );
    }

    #[test]
    fn floats_hex() {
        assert_eq!(
            f("%a|%a|%a", &[d(1.0), d(0.5), d(-3.5)]),
            "0x1p+0|0x1p-1|-0x1.cp+1"
        );
        assert_eq!(f("%A", &[d(255.0)]), "0X1.FEP+7");
        assert_eq!(
            f("%.2a|%.0a|%a", &[d(1.999), d(1.5), d(0.0)]),
            "0x1.00p+1|0x1p+1|0x0p+0"
        );
    }

    #[test]
    fn non_ascii_wide() {
        let rd = |_p: u64, _m: Option<usize>, w: bool| {
            Some(if w { b"w".to_vec() } else { b"n".to_vec() })
        };
        let mut it = [1u64, 2].into_iter();
        let o = format_c(b"%ls%s", &rd, &mut || it.next().unwrap());
        assert_eq!(o, b"wn");
    }
}
