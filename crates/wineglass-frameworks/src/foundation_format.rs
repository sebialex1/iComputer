//! Bounded integer formatting for Foundation NSString using Darwin ARM64
//! variadic stack slots, not the unused integer argument registers.
use super::FrameworkState;
use std::borrow::Cow;
use std::iter::Peekable;
use std::str::Chars;
use wineglass_runtime::stubs::{StubArgs, StubOutcome};
use wineglass_runtime::GuestMemory;

const MAX_FORMAT: usize = 4096;
const MAX_OUTPUT: usize = 16 * 1024;
const MAX_FIELD: usize = 1024;
const MAX_ARGS: usize = 64;
const CONSTANT_CFSTRING_8BIT: u64 = 0x7c8;

pub(super) fn string_with_format(
    state: &mut FrameworkState,
    args: &StubArgs,
    mem: &GuestMemory,
) -> StubOutcome {
    let Some(text) = format_object(state, mem, args.args[2])
        .and_then(|format| format_ints(state, &format, mem, args.sp))
    else {
        return StubOutcome::Return(0);
    };
    StubOutcome::Return(state.ns_string(text))
}

fn format_object<'a>(
    state: &'a FrameworkState,
    mem: &GuestMemory,
    obj: u64,
) -> Option<Cow<'a, str>> {
    if let Some(format) = state.get_string(obj) {
        return (format.len() <= MAX_FORMAT).then_some(Cow::Borrowed(format));
    }
    // Clang's 64-bit constant CFString: flags at +8, contents at +16,
    // character count at +24. The 8-bit storage has one byte per unit.
    if obj == 0 || mem.read_u64(obj.checked_add(8)?).ok()? != CONSTANT_CFSTRING_8BIT {
        return None;
    }
    let contents = super::mask48(mem.read_u64(obj.checked_add(16)?).ok()?);
    let len = mem.read_u64(obj.checked_add(24)?).ok()?;
    if contents == 0 || len > MAX_FORMAT as u64 {
        return None;
    }
    let bytes = mem.read_bytes(contents, len as usize).ok()?;
    String::from_utf8(bytes).ok().map(Cow::Owned)
}

#[derive(Default)]
struct Flags {
    left: bool,
    plus: bool,
    space: bool,
    zero: bool,
    alternate: bool,
}

impl Flags {
    fn parse(chars: &mut Peekable<Chars<'_>>) -> Self {
        let mut flags = Self::default();
        while let Some(c) = chars.peek().copied() {
            match c {
                '-' => flags.left = true,
                '+' => flags.plus = true,
                ' ' => flags.space = true,
                '0' => flags.zero = true,
                '#' => flags.alternate = true,
                _ => break,
            }
            chars.next();
        }
        flags
    }
}

fn decimal_field(chars: &mut Peekable<Chars<'_>>) -> Option<usize> {
    let mut field = 0;
    while let Some(c @ '0'..='9') = chars.peek().copied() {
        chars.next();
        field = field * 10 + usize::from(c as u8 - b'0');
        if field > MAX_FIELD {
            return None;
        }
    }
    Some(field)
}

#[derive(Clone, Copy)]
enum IntWidth {
    Byte,
    Short,
    Int,
    Long,
}

impl IntWidth {
    fn parse(chars: &mut Peekable<Chars<'_>>) -> Self {
        match chars.peek().copied() {
            Some('h') => {
                chars.next();
                if chars.next_if_eq(&'h').is_some() {
                    Self::Byte
                } else {
                    Self::Short
                }
            }
            Some('l') => {
                chars.next();
                chars.next_if_eq(&'l');
                Self::Long
            }
            Some('j' | 'z' | 't' | 'q') => {
                chars.next();
                Self::Long
            }
            _ => Self::Int,
        }
    }

    fn signed(self, word: u64) -> i64 {
        match self {
            Self::Byte => i64::from(word as i8),
            Self::Short => i64::from(word as i16),
            Self::Int => i64::from(word as i32),
            Self::Long => word as i64,
        }
    }

    fn unsigned(self, word: u64) -> u64 {
        match self {
            Self::Byte => u64::from(word as u8),
            Self::Short => u64::from(word as u16),
            Self::Int => u64::from(word as u32),
            Self::Long => word,
        }
    }
}

/// Fetches the next 8-byte Darwin ARM64 variadic stack slot.
struct VaList<'m> {
    mem: &'m GuestMemory,
    sp: u64,
    used: usize,
}

impl VaList<'_> {
    fn next(&mut self) -> Option<u64> {
        if self.used == MAX_ARGS || self.sp == 0 {
            return None;
        }
        let word = self
            .mem
            .read_u64(self.sp.checked_add((self.used as u64) * 8)?)
            .ok()?;
        self.used += 1;
        Some(word)
    }
}

fn object_description(state: &FrameworkState, mem: &GuestMemory, obj: u64) -> Option<String> {
    if obj == 0 {
        return Some("(null)".into());
    }
    format_object(state, mem, obj).map(Cow::into_owned)
}

/// Rust `{:e}` -> C `%e` (two-digit signed exponent).
fn c_exp(value: f64, precision: usize, upper: bool) -> String {
    let raw = format!("{value:.precision$e}");
    let (mant, exp) = raw.split_once('e').unwrap_or((&raw, "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    let s = format!(
        "{mant}e{}{:02}",
        if exp < 0 { '-' } else { '+' },
        exp.unsigned_abs()
    );
    if upper {
        s.to_uppercase()
    } else {
        s
    }
}

fn c_general(value: f64, precision: Option<usize>, alternate: bool, upper: bool) -> String {
    let p = match precision {
        None => 6,
        Some(0) => 1,
        Some(p) => p,
    };
    let exp = if value == 0.0 {
        0
    } else {
        c_exp(value, p - 1, false)
            .split_once('e')
            .and_then(|(_, e)| e.parse::<i32>().ok())
            .unwrap_or(0)
    };
    let mut s = if exp < -4 || exp >= p as i32 {
        c_exp(value, p - 1, upper)
    } else {
        format!(
            "{value:.prec$}",
            prec = (p as i32 - 1 - exp).max(0) as usize
        )
    };
    if !alternate {
        let (mant, tail) = match s.find(['e', 'E']) {
            Some(i) => (s[..i].to_string(), s[i..].to_string()),
            None => (s.clone(), String::new()),
        };
        let mant = if mant.contains('.') {
            mant.trim_end_matches('0').trim_end_matches('.').to_string()
        } else {
            mant
        };
        s = mant + &tail;
    }
    s
}

fn format_ints(state: &FrameworkState, format: &str, mem: &GuestMemory, sp: u64) -> Option<String> {
    let mut out = String::new();
    let mut chars = format.chars().peekable();
    let mut va = VaList { mem, sp, used: 0 };
    while let Some(c) = chars.next() {
        if c != '%' {
            if out.len() + c.len_utf8() > MAX_OUTPUT {
                return None;
            }
            out.push(c);
            continue;
        }
        if chars.next_if_eq(&'%').is_some() {
            if out.len() == MAX_OUTPUT {
                return None;
            }
            out.push('%');
            continue;
        }
        let mut flags = Flags::parse(&mut chars);
        let width = if chars.next_if_eq(&'*').is_some() {
            let w = va.next()? as i32 as i64;
            if w < 0 {
                flags.left = true;
            }
            let w = w.unsigned_abs() as usize;
            if w > MAX_FIELD {
                return None;
            }
            w
        } else {
            decimal_field(&mut chars)?
        };
        let precision = if chars.next_if_eq(&'.').is_some() {
            if chars.next_if_eq(&'*').is_some() {
                let p = va.next()? as i32;
                // Negative precision means "unspecified".
                if p < 0 {
                    None
                } else if p as usize > MAX_FIELD {
                    return None;
                } else {
                    Some(p as usize)
                }
            } else {
                Some(decimal_field(&mut chars)?)
            }
        } else {
            None
        };
        let int = IntWidth::parse(&mut chars);
        let conversion = chars.next()?;
        // Never follow the write-through %n. Positional arguments are not
        // implemented. %s only reads a bounded NUL-terminated guest string.
        let (prefix, body, numeric): (&str, String, bool) = match conversion {
            'd' | 'i' | 'u' | 'o' | 'x' | 'X' => {
                let word = va.next()?;
                let (prefix, value) = match conversion {
                    'd' | 'i' => {
                        let v = int.signed(word);
                        let prefix = if v < 0 {
                            "-"
                        } else if flags.plus {
                            "+"
                        } else if flags.space {
                            " "
                        } else {
                            ""
                        };
                        (prefix, v.unsigned_abs())
                    }
                    _ => {
                        let v = int.unsigned(word);
                        let prefix = match conversion {
                            'x' if flags.alternate && v != 0 => "0x",
                            'X' if flags.alternate && v != 0 => "0X",
                            _ => "",
                        };
                        (prefix, v)
                    }
                };
                let mut digits = if value == 0 && precision == Some(0) {
                    String::new()
                } else {
                    match conversion {
                        'o' => format!("{value:o}"),
                        'x' => format!("{value:x}"),
                        'X' => format!("{value:X}"),
                        _ => value.to_string(),
                    }
                };
                let mut zeros = precision.unwrap_or(0).saturating_sub(digits.len());
                if conversion == 'o' && flags.alternate && zeros == 0 && !digits.starts_with('0') {
                    if digits.is_empty() {
                        digits.push('0');
                    } else {
                        zeros = 1;
                    }
                }
                let mut body = "0".repeat(zeros);
                body.push_str(&digits);
                (prefix, body, precision.is_none())
            }
            'f' | 'F' | 'e' | 'E' | 'g' | 'G' => {
                let v = f64::from_bits(va.next()?);
                let prefix = if v.is_sign_negative() && !v.is_nan() {
                    "-"
                } else if flags.plus {
                    "+"
                } else if flags.space {
                    " "
                } else {
                    ""
                };
                let a = v.abs();
                let upper = conversion.is_ascii_uppercase();
                let finite = a.is_finite();
                let body = if v.is_nan() {
                    if upper { "NAN" } else { "nan" }.to_string()
                } else if !finite {
                    if upper { "INF" } else { "inf" }.to_string()
                } else {
                    match conversion {
                        'f' | 'F' => format!("{a:.prec$}", prec = precision.unwrap_or(6)),
                        'e' | 'E' => c_exp(a, precision.unwrap_or(6), upper),
                        _ => c_general(a, precision, flags.alternate, upper),
                    }
                };
                (prefix, body, finite)
            }
            'c' => {
                let ch = char::from_u32(va.next()? as u8 as u32)?;
                ("", ch.to_string(), false)
            }
            'C' => {
                let unit = va.next()? as u16;
                (
                    "",
                    char::decode_utf16([unit]).next()?.ok()?.to_string(),
                    false,
                )
            }
            's' => {
                let ptr = va.next()?;
                let mut text = if ptr == 0 {
                    "(null)".to_string()
                } else {
                    let raw = mem.read_cstring(ptr, MAX_OUTPUT).ok()?;
                    raw.to_string()
                };
                if let Some(p) = precision {
                    let end = text
                        .char_indices()
                        .map(|(i, _)| i)
                        .chain(std::iter::once(text.len()))
                        .take_while(|&i| i <= p)
                        .last()
                        .unwrap_or(0);
                    text.truncate(end);
                }
                ("", text, false)
            }
            '@' => {
                let obj = va.next()?;
                let mut text = object_description(state, mem, obj)?;
                if let Some(p) = precision {
                    text = text.chars().take(p).collect();
                }
                ("", text, false)
            }
            'p' => ("0x", format!("{:x}", va.next()?), false),
            _ => return None,
        };
        let used = prefix.chars().count() + body.chars().count();
        let mut spaces = width.saturating_sub(used);
        let mut zeros = 0;
        if flags.zero && !flags.left && numeric {
            zeros = spaces;
            spaces = 0;
        }
        if out.len() + prefix.len() + body.len() + zeros + spaces > MAX_OUTPUT {
            return None;
        }
        if !flags.left {
            out.extend(std::iter::repeat(' ').take(spaces));
        }
        out.push_str(prefix);
        out.extend(std::iter::repeat('0').take(zeros));
        out.push_str(&body);
        if flags.left {
            out.extend(std::iter::repeat(' ').take(spaces));
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use wineglass_runtime::StubRegistry;

    struct Fixture {
        state: Arc<Mutex<FrameworkState>>,
        registry: StubRegistry,
        mem: GuestMemory,
        class: u64,
        selector: u64,
    }

    impl Fixture {
        fn new() -> Self {
            let state = Arc::new(Mutex::new(FrameworkState::new()));
            let (class, selector) = {
                let mut g = state.lock().unwrap();
                (
                    g.objc.register_class("NSString", Some("NSObject"), vec![]),
                    g.objc.intern_selector("stringWithFormat:"),
                )
            };
            let mut registry = StubRegistry::new();
            crate::install_framework_stubs(&mut registry, state.clone());
            let mut mem = GuestMemory::new();
            mem.map_region(0x1000, 0x1000);
            Self {
                state,
                registry,
                mem,
                class,
                selector,
            }
        }

        fn format(&mut self, object: u64, sp: u64) -> u64 {
            self.registry
                .dispatch(
                    "objc_msgSend",
                    [self.class, self.selector, object, 99, 98, 97, 96, 95],
                    0,
                    0,
                    sp,
                    &mut self.mem,
                )
                .and_then(|value| match value {
                    StubOutcome::Return(id) => Some(id),
                    _ => None,
                })
                .unwrap()
        }
    }

    #[test]
    fn foundation_format_uses_darwin_stack_and_constant_cfstring_for_four_promoted_ints() {
        let mut f = Fixture::new();
        let fmt = b"%d.%d.%d.%d";
        let record = 0x1000;
        f.mem.write_u64(record + 8, 0x7c8).unwrap();
        f.mem.write_u64(record + 16, 0x1100).unwrap();
        f.mem.write_u64(record + 24, fmt.len() as u64).unwrap();
        f.mem.write_bytes(0x1100, fmt).unwrap();
        // Nonzero padding proves %d consumes only the promoted 32-bit int,
        // with the next argument in the following 8-byte Darwin stack slot.
        for (i, int) in [192u64, 0, 2, 9].into_iter().enumerate() {
            f.mem
                .write_u64(0x1200 + i as u64 * 8, 0xffff_ffff_0000_0000 | int)
                .unwrap();
        }
        let result = f.format(record, 0x1200);
        assert_ne!(result, 0);
        assert_eq!(
            f.state.lock().unwrap().get_string(result),
            Some("192.0.2.9")
        );
        let utf8 = f.state.lock().unwrap().objc.intern_selector("UTF8String");
        let Some(StubOutcome::Return(bytes)) = f.registry.dispatch(
            "objc_msgSend",
            [result, utf8, 0, 0, 0, 0, 0, 0],
            0,
            0,
            0,
            &mut f.mem,
        ) else {
            panic!("missing NSString result");
        };
        assert_eq!(f.mem.read_cstring(bytes, 32).unwrap(), "192.0.2.9");
    }

    #[test]
    fn foundation_format_supports_integer_sign_lengths_and_literal_percent() {
        let mut f = Fixture::new();
        let input = f
            .state
            .lock()
            .unwrap()
            .ns_string("%% %+05d %#x %.0u %hhd %lld %#o".into());
        for (i, val) in [10u64, 0x1234, 0, 0xff, i64::MIN as u64, 8]
            .into_iter()
            .enumerate()
        {
            f.mem.write_u64(0x1200 + i as u64 * 8, val).unwrap();
        }
        let result = f.format(input, 0x1200);
        assert_eq!(
            f.state.lock().unwrap().get_string(result),
            Some("% +0010 0x1234  -1 -9223372036854775808 010")
        );
    }

    #[test]
    fn foundation_format_rejects_bad_formats_missing_stack_and_untrusted_buffer_sizes() {
        let mut f = Fixture::new();
        for bad in ["%n", "%40000000d", "%1$d", "%", "%d", "%q"] {
            let fmt = f.state.lock().unwrap().ns_string(bad.into());
            assert_eq!(f.format(fmt, 0x3000), 0);
        }
        f.mem.write_u64(0x1008, 0x7c8).unwrap();
        f.mem.write_u64(0x1010, 0x1100).unwrap();
        f.mem.write_u64(0x1018, u64::MAX).unwrap();
        assert_eq!(f.format(0x1000, 0x1200), 0);
    }

    #[test]
    fn foundation_format_supports_object_string_char_and_float_specifiers() {
        let mut f = Fixture::new();
        let name = f.state.lock().unwrap().ns_string("w\u{e9}".into());
        f.mem.write_bytes(0x1400, b"hi there\0").unwrap();
        let fmt = f
            .state
            .lock()
            .unwrap()
            .ns_string("%@|%s|%.2s|%c|%lu|%x|%f|%.2f|%8.3f|%-6d|%e|%g|%g|%@|%%".into());
        let slots = [
            name,
            0x1400,
            0x1400,
            b'Z' as u64,
            u64::MAX,
            0xbeef,
            3.5f64.to_bits(),
            2.0f64.to_bits(),
            (-3.14159f64).to_bits(),
            42,
            12345.678f64.to_bits(),
            0.0001f64.to_bits(),
            1e10f64.to_bits(),
            0,
        ];
        for (i, v) in slots.into_iter().enumerate() {
            f.mem.write_u64(0x1200 + i as u64 * 8, v).unwrap();
        }
        let result = f.format(fmt, 0x1200);
        assert_eq!(
            f.state.lock().unwrap().get_string(result),
            Some("w\u{e9}|hi there|hi|Z|18446744073709551615|beef|3.500000|2.00|  -3.142|42    |1.234568e+04|0.0001|1e+10|(null)|%")
        );
    }

    #[test]
    fn foundation_format_star_width_and_precision() {
        let mut f = Fixture::new();
        let fmt = f
            .state
            .lock()
            .unwrap()
            .ns_string("[%*d][%-*d][%.*f]".into());
        let slots = [5u64, 42, (-4i32) as u32 as u64, 7, 1, 1.25f64.to_bits()];
        for (i, v) in slots.into_iter().enumerate() {
            f.mem.write_u64(0x1200 + i as u64 * 8, v).unwrap();
        }
        let result = f.format(fmt, 0x1200);
        assert_eq!(
            f.state.lock().unwrap().get_string(result),
            Some("[   42][7   ][1.2]")
        );
    }
}
