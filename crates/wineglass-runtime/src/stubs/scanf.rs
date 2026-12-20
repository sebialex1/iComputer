//! Bounded C-locale numeric scanning for Darwin AArch64 `sscanf`.
use super::{stub_handler, GuestMemory, StubArgs, StubOutcome, StubRegistry};

const MAX_SCAN_BYTES: usize = 8192;
const EOF: u64 = u32::MAX as u64;

pub(super) fn install(reg: &mut StubRegistry) {
    reg.register(
        "sscanf",
        stub_handler(|a, mem, _| {
            let Ok(input) = mem.read_cstring(a.args[0], MAX_SCAN_BYTES) else {
                return StubOutcome::Return(EOF);
            };
            let Ok(fmt) = mem.read_cstring(a.args[1], MAX_SCAN_BYTES) else {
                return StubOutcome::Return(0);
            };
            if input.len() >= MAX_SCAN_BYTES || fmt.len() >= MAX_SCAN_BYTES {
                return StubOutcome::Return(0);
            }
            StubOutcome::Return(scan(a, mem, input.as_bytes(), fmt.as_bytes()))
        }),
    );
}

fn c_space(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)
}

fn destination(a: &StubArgs, mem: &GuestMemory, i: usize) -> Option<u64> {
    if a.sp == 0 {
        a.args.get(i.checked_add(2)?).copied()
    } else {
        mem.read_u64(a.sp.checked_add((i as u64).checked_mul(8)?)?)
            .ok()
    }
}

fn scan(a: &StubArgs, mem: &mut GuestMemory, input: &[u8], fmt: &[u8]) -> u64 {
    let (mut i, mut f, mut assigned) = (0, 0, 0u64);
    while f < fmt.len() {
        let ch = fmt[f];
        f += 1;
        if c_space(ch) {
            while i < input.len() && c_space(input[i]) {
                i += 1;
            }
            continue;
        }
        if ch != b'%' || fmt.get(f) == Some(&b'%') {
            if ch == b'%' {
                f += 1;
                while i < input.len() && c_space(input[i]) {
                    i += 1;
                }
            }
            match input.get(i) {
                Some(&b) if b == ch => {
                    i += 1;
                    continue;
                }
                None if assigned == 0 => return EOF,
                _ => break,
            }
        }

        let suppress = fmt.get(f) == Some(&b'*');
        if suppress {
            f += 1;
        }
        let mut width = 0usize;
        while let Some(d) = fmt.get(f).copied().filter(u8::is_ascii_digit) {
            width = (width * 10 + usize::from(d - b'0')).min(MAX_SCAN_BYTES);
            f += 1;
        }
        let had_width = width != 0;
        if width == 0 {
            width = MAX_SCAN_BYTES;
        }

        let size = match fmt.get(f) {
            Some(b'h') => {
                f += 1;
                if fmt.get(f) == Some(&b'h') {
                    f += 1;
                    1
                } else {
                    2
                }
            }
            Some(b'l') => {
                f += 1;
                if fmt.get(f) == Some(&b'l') {
                    f += 1;
                }
                8
            }
            _ => 4,
        };
        let Some(&spec) = fmt.get(f) else {
            break;
        };
        f += 1;
        if matches!(spec, b'c' | b's' | b'[') {
            // Character-class conversions (curl's URL parser relies on these).
            let mut set = [false; 256];
            if spec == b'[' {
                let negate = fmt.get(f) == Some(&b'^');
                if negate {
                    f += 1;
                }
                let first = f;
                while f < fmt.len() && (fmt[f] != b']' || f == first) {
                    if fmt.get(f + 1) == Some(&b'-')
                        && fmt.get(f + 2).is_some_and(|&hi| hi != b']')
                        && fmt[f] <= fmt[f + 2]
                    {
                        for b in fmt[f]..=fmt[f + 2] {
                            set[usize::from(b)] = true;
                        }
                        f += 3;
                    } else {
                        set[usize::from(fmt[f])] = true;
                        f += 1;
                    }
                }
                f += 1; // closing ']'
                if negate {
                    for v in set.iter_mut() {
                        *v = !*v;
                    }
                }
            } else if spec == b's' {
                for (b, v) in set.iter_mut().enumerate() {
                    *v = !c_space(b as u8);
                }
                while i < input.len() && c_space(input[i]) {
                    i += 1;
                }
            }
            if i >= input.len() {
                return if assigned == 0 { EOF } else { assigned };
            }
            let limit = if spec == b'c' {
                if had_width {
                    width
                } else {
                    1
                }
            } else {
                width
            };
            let mut n = 0;
            while n < limit
                && i + n < input.len()
                && (spec == b'c' || set[usize::from(input[i + n])])
            {
                n += 1;
            }
            if n == 0 || (spec == b'c' && n < limit) {
                break;
            }
            let text = &input[i..i + n];
            i += n;
            if suppress {
                continue;
            }
            let Some(ptr) = destination(a, mem, assigned as usize).filter(|p| *p != 0) else {
                break;
            };
            let mut out = text.to_vec();
            if spec != b'c' {
                out.push(0);
            }
            if mem.write_bytes(ptr, &out).is_err() {
                break;
            }
            assigned += 1;
            continue;
        }
        let integer = matches!(spec, b'd' | b'i' | b'u' | b'x' | b'X' | b'o');
        let float = matches!(spec, b'f' | b'F' | b'e' | b'E' | b'g' | b'G') && size >= 4;
        if !(integer || float) {
            break;
        }
        while i < input.len() && c_space(input[i]) {
            i += 1;
        }
        if i == input.len() {
            return if assigned == 0 { EOF } else { assigned };
        }
        let rest = &input[i..input.len().min(i + width)];
        let Some((consumed, data)) = (if integer {
            integer_token(rest, spec)
        } else {
            decimal_float_token(rest, size)
        }) else {
            break;
        };
        i += consumed;
        if suppress {
            continue;
        }
        let Some(ptr) = destination(a, mem, assigned as usize).filter(|p| *p != 0) else {
            break;
        };
        if mem.read_bytes(ptr, size).is_err() || mem.write_bytes(ptr, &data[..size]).is_err() {
            break;
        }
        assigned += 1;
    }
    assigned
}

fn integer_token(input: &[u8], spec: u8) -> Option<(usize, [u8; 8])> {
    let sign = input.first().copied();
    let mut i = usize::from(matches!(sign, Some(b'+' | b'-')));
    let mut radix = match spec {
        b'o' => 8,
        b'x' | b'X' => 16,
        _ => 10,
    };
    if matches!(spec, b'i' | b'x' | b'X')
        && input.get(i) == Some(&b'0')
        && matches!(input.get(i + 1), Some(b'x' | b'X'))
        && input.get(i + 2).is_some_and(u8::is_ascii_hexdigit)
    {
        i += 2;
        radix = 16;
    } else if spec == b'i' && input.get(i) == Some(&b'0') {
        radix = 8;
    }
    let start = i;
    while let Some(b) = input.get(i) {
        if (*b as char).to_digit(radix).is_none() {
            break;
        }
        i += 1;
    }
    if i == start {
        return None;
    }
    let digits = std::str::from_utf8(&input[start..i]).ok()?;
    let n = u64::from_str_radix(digits, radix).ok()?;
    Some((
        i,
        if sign == Some(b'-') {
            n.wrapping_neg()
        } else {
            n
        }
        .to_le_bytes(),
    ))
}

fn decimal_float_token(input: &[u8], size: usize) -> Option<(usize, [u8; 8])> {
    let mut i = usize::from(matches!(input.first(), Some(b'+' | b'-')));
    let int_start = i;
    while input.get(i).is_some_and(u8::is_ascii_digit) {
        i += 1;
    }
    let mut digits = i - int_start;
    if input.get(i) == Some(&b'.') {
        i += 1;
        let frac_start = i;
        while input.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
        digits += i - frac_start;
    }
    if digits == 0 {
        return None;
    }
    if matches!(input.get(i), Some(b'e' | b'E')) {
        let mut j = i + 1;
        if matches!(input.get(j), Some(b'+' | b'-')) {
            j += 1;
        }
        let exp_start = j;
        while input.get(j).is_some_and(u8::is_ascii_digit) {
            j += 1;
        }
        if j != exp_start {
            i = j;
        }
    }
    let token = std::str::from_utf8(&input[..i]).ok()?;
    let data = if size == 8 {
        token.parse::<f64>().ok()?.to_bits().to_le_bytes()
    } else {
        u64::from(token.parse::<f32>().ok()?.to_bits()).to_le_bytes()
    };
    Some((i, data))
}
