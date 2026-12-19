//! C-locale integer conversions with the Darwin LP64 long/long long ABI.

use super::{stub_handler, GuestMemory, StubOutcome, StubRegistry};

const EFAULT: u32 = 14;
const EINVAL: u32 = 22;
const ERANGE: u32 = 34;

pub(super) fn install(reg: &mut StubRegistry) {
    for (name, signed) in [
        ("strtol", true),
        ("strtoll", true),
        ("strtoul", false),
        ("strtoull", false),
    ] {
        reg.register(
            name,
            stub_handler(move |args, mem, _| {
                convert(mem, args.args[0], args.args[1], args.args[2] as i32, signed)
            }),
        );
    }
}

fn convert(mem: &mut GuestMemory, input: u64, endptr: u64, base: i32, signed: bool) -> StubOutcome {
    // Invalid guest pointers would be undefined in libc. Return a fault
    // instead of reading outside mapped memory or inventing a terminator.
    let fault = StubOutcome::ReturnWithErrno {
        value: 0,
        errno: EFAULT,
    };
    if input == 0 || (endptr != 0 && !mem.is_mapped(endptr, 8)) {
        return fault;
    }
    let Some((value, end, errno)) = scan(mem, input, base, signed) else {
        return fault;
    };
    if endptr != 0 && mem.write_u64(endptr, end).is_err() {
        return fault;
    }
    match errno {
        Some(errno) => StubOutcome::ReturnWithErrno { value, errno },
        None => StubOutcome::Return(value),
    }
}

fn digit(b: u8) -> Option<u64> {
    match b {
        b'0'..=b'9' => Some(u64::from(b - b'0')),
        b'A'..=b'Z' => Some(u64::from(b - b'A' + 10)),
        b'a'..=b'z' => Some(u64::from(b - b'a' + 10)),
        _ => None,
    }
}

fn scan(mem: &GuestMemory, input: u64, base: i32, signed: bool) -> Option<(u64, u64, Option<u32>)> {
    let bad_value = (0, input, Some(EINVAL));
    if base != 0 && !(2..=36).contains(&base) {
        return Some(bad_value);
    }

    let mut at = input;
    let read = |p| mem.read_bytes(p, 1).ok().map(|bytes| bytes[0]);
    let mut current = read(at)?;
    while matches!(current, b' ' | b'\t'..=b'\r') {
        at = at.checked_add(1)?;
        current = read(at)?;
    }
    let negative = current == b'-';
    if matches!(current, b'+' | b'-') {
        at = at.checked_add(1)?;
        current = read(at)?;
    }

    let mut radix = base as u64;
    if matches!(base, 0 | 16) && current == b'0' {
        // The prefix is part of the subject only if a hex digit follows it.
        if matches!(read(at.checked_add(1)?)?, b'x' | b'X') {
            let after_prefix = at.checked_add(2)?;
            let next = read(after_prefix)?;
            if digit(next).is_some_and(|d| d < 16) {
                at = after_prefix;
                current = next;
                radix = 16;
            }
        }
    }
    if radix == 0 {
        radix = if current == b'0' { 8 } else { 10 };
    }

    let limit = if !signed {
        u64::MAX
    } else if negative {
        1 << 63
    } else {
        i64::MAX as u64
    };
    let cutoff = limit / radix;
    let remainder = limit % radix;
    let mut magnitude = 0;
    let mut overflow = false;
    let digits_begin = at;
    while let Some(d) = digit(current).filter(|&d| d < radix) {
        if !overflow {
            overflow = magnitude > cutoff || (magnitude == cutoff && d > remainder);
            if !overflow {
                magnitude = magnitude * radix + d;
            }
        }
        // Consume the entire subject even when the value has saturated.
        at = at.checked_add(1)?;
        current = read(at)?;
    }

    if overflow {
        Some((limit, at, Some(ERANGE)))
    } else if at == digits_begin {
        // Darwin sets EINVAL for no conversion and stores the original nptr.
        Some(bad_value)
    } else {
        let value = if negative {
            magnitude.wrapping_neg()
        } else {
            magnitude
        };
        Some((value, at, None))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const INPUT: u64 = 0x1_0000_1000;
    const END: u64 = INPUT + 0x80;

    fn fixture() -> (StubRegistry, GuestMemory) {
        let mut reg = StubRegistry::new();
        install(&mut reg);
        let mut mem = GuestMemory::new();
        mem.map_region(INPUT, 0x100);
        (reg, mem)
    }

    fn call(
        reg: &mut StubRegistry,
        mem: &mut GuestMemory,
        name: &str,
        input: u64,
        end: u64,
        base: i32,
    ) -> StubOutcome {
        reg.dispatch(name, [input, end, base as u64, 0, 0, 0, 0, 0], 0, 0, 0, mem)
            .expect("integer conversion stub")
    }

    #[test]
    fn strto_int_darwin_base_prefix_sign_and_end_pointer() {
        let (mut reg, mut mem) = fixture();
        for (text, base, expected, stop) in [
            (&b" \t\x0b\x0c\r\n-0X1f!\0"[..], 0, (-31i64) as u64, 11),
            (b"+0778\0", 0, 63, 4),
            (b"0xg\0", 16, 0, 1),
            (b"-0X\0", 0, 0, 2),
            (b"0b101\0", 0, 0, 1),
            (b"0x\0", 36, 33, 2),
            (b"Zz?\0", 36, 1295, 2),
            (b"+1012\0", 2, 5, 4),
            (b"123\xff\0", 10, 123, 3),
        ] {
            mem.write_bytes(INPUT, text).unwrap();
            assert_eq!(
                call(&mut reg, &mut mem, "_strtol", INPUT, END, base),
                StubOutcome::Return(expected),
                "{text:?}"
            );
            assert_eq!(mem.read_u64(END).unwrap(), INPUT + stop, "{text:?}");
        }
    }

    #[test]
    fn strto_int_signed_boundaries_and_full_consumption_after_overflow() {
        let (mut reg, mut mem) = fixture();
        for (text, outcome) in [
            (
                &b"9223372036854775807;\0"[..],
                StubOutcome::Return(i64::MAX as u64),
            ),
            (
                b"-9223372036854775808;\0",
                StubOutcome::Return(i64::MIN as u64),
            ),
            (
                b"9223372036854775808999999;\0",
                StubOutcome::ReturnWithErrno {
                    value: i64::MAX as u64,
                    errno: 34,
                },
            ),
            (
                b"-9223372036854775808999999;\0",
                StubOutcome::ReturnWithErrno {
                    value: i64::MIN as u64,
                    errno: 34,
                },
            ),
        ] {
            mem.write_bytes(INPUT, text).unwrap();
            assert_eq!(
                call(&mut reg, &mut mem, "_strtoll", INPUT, END, 10),
                outcome
            );
            assert_eq!(mem.read_u64(END).unwrap(), INPUT + text.len() as u64 - 2);
        }
    }

    #[test]
    fn strto_int_unsigned_negation_wraps_only_if_magnitude_is_in_range() {
        let (mut reg, mut mem) = fixture();
        for (text, outcome) in [
            (&b"-1;\0"[..], StubOutcome::Return(u64::MAX)),
            (b"18446744073709551615;\0", StubOutcome::Return(u64::MAX)),
            (b"-18446744073709551615;\0", StubOutcome::Return(1)),
            (
                b"18446744073709551616;\0",
                StubOutcome::ReturnWithErrno {
                    value: u64::MAX,
                    errno: 34,
                },
            ),
            (
                b"-18446744073709551616;\0",
                StubOutcome::ReturnWithErrno {
                    value: u64::MAX,
                    errno: 34,
                },
            ),
        ] {
            mem.write_bytes(INPUT, text).unwrap();
            assert_eq!(
                call(&mut reg, &mut mem, "_strtoull", INPUT, END, 10),
                outcome
            );
            assert_eq!(mem.read_u64(END).unwrap(), INPUT + text.len() as u64 - 2);
        }
    }

    #[test]
    fn strto_int_darwin_no_conversion_reports_einval_at_original_pointer() {
        let (mut reg, mut mem) = fixture();
        for (text, base) in [
            (&b"\0"[..], 10),
            (b" +xyz\0", 16),
            (b" \t-\0", 0),
            (b"101\0", 1),
            (b"101\0", 37),
            (b"101\0", -1),
        ] {
            mem.write_bytes(INPUT, text).unwrap();
            assert_eq!(
                call(&mut reg, &mut mem, "strtoul", INPUT, END, base),
                StubOutcome::ReturnWithErrno {
                    value: 0,
                    errno: 22
                }
            );
            assert_eq!(mem.read_u64(END).unwrap(), INPUT);
        }
    }

    #[test]
    fn strto_int_reads_only_the_numeric_subject_and_respects_guest_mapping() {
        let (mut reg, mut mem) = fixture();
        let top = INPUT + 0x100;
        mem.write_bytes(top - 3, b"42!").unwrap();
        assert_eq!(
            call(&mut reg, &mut mem, "strtoul", top - 3, 0, 10),
            StubOutcome::Return(42)
        );
        mem.write_bytes(top - 2, b"42").unwrap();
        mem.write_u64(END, 0xcafe).unwrap();
        let fault = StubOutcome::ReturnWithErrno {
            value: 0,
            errno: 14,
        };
        assert_eq!(call(&mut reg, &mut mem, "strtoul", top - 2, END, 10), fault);
        assert_eq!(mem.read_u64(END).unwrap(), 0xcafe);
        assert_eq!(call(&mut reg, &mut mem, "strtol", 0, END, 10), fault);
        assert_eq!(
            call(&mut reg, &mut mem, "strtol", INPUT, top - 4, 10),
            fault
        );
        assert_eq!(mem.read_bytes(top - 2, 2).unwrap(), b"42");
    }
}
