//! C-locale byte-string helpers for the Darwin guest.
use super::{stub_handler, GuestMemory, StubOutcome, StubRegistry};

const EFAULT: u32 = 14;

fn read(mem: &GuestMemory, addr: u64) -> Option<u8> {
    if addr == 0 {
        return None;
    }
    mem.read_bytes(addr, 1).ok().map(|bytes| bytes[0])
}

fn compare(mem: &GuestMemory, left: u64, right: u64, n: u64) -> Option<i32> {
    for offset in 0..n {
        let a = read(mem, left.checked_add(offset)?)?;
        let b = read(mem, right.checked_add(offset)?)?;
        let delta = i32::from(a.to_ascii_lowercase()) - i32::from(b.to_ascii_lowercase());
        if delta != 0 || a == 0 {
            return Some(delta);
        }
    }
    Some(0)
}

fn find_last(mem: &GuestMemory, mut addr: u64, needle: u8) -> Option<u64> {
    let mut found = 0;
    loop {
        let byte = read(mem, addr)?;
        if byte == needle {
            found = addr;
        }
        if byte == 0 {
            return Some(found);
        }
        addr = addr.checked_add(1)?;
    }
}

fn find_any(mem: &GuestMemory, mut addr: u64, mut accept: u64) -> Option<u64> {
    let mut set = [0u64; 4];
    loop {
        let byte = read(mem, accept)?;
        if byte == 0 {
            break;
        }
        set[usize::from(byte / 64)] |= 1u64 << (byte % 64);
        accept = accept.checked_add(1)?;
    }
    if set == [0; 4] {
        return Some(0);
    }
    // A mapped prefix alone is not a valid C string. Retain the first match
    // but validate through the terminator before returning any guest pointer.
    let mut found = 0;
    loop {
        let byte = read(mem, addr)?;
        if byte == 0 {
            return Some(found);
        }
        if found == 0 && set[usize::from(byte / 64)] & (1u64 << (byte % 64)) != 0 {
            found = addr;
        }
        addr = addr.checked_add(1)?;
    }
}

fn invalid(value: u64) -> StubOutcome {
    StubOutcome::ReturnWithErrno {
        value,
        errno: EFAULT,
    }
}

pub(super) fn install(reg: &mut StubRegistry) {
    for (name, bounded) in [("strcasecmp", false), ("strncasecmp", true)] {
        reg.register(
            name,
            stub_handler(move |a, mem, _| {
                let [left, right, count, ..] = a.args;
                // With count zero the loop never touches either pointer.
                match compare(mem, left, right, if bounded { count } else { u64::MAX }) {
                    Some(result) => StubOutcome::Return(result as u32 as u64),
                    None => invalid(u64::from(u32::MAX)),
                }
            }),
        );
    }
    reg.register(
        "strrchr",
        stub_handler(|a, mem, _| {
            find_last(mem, a.args[0], a.args[1] as u8)
                .map_or_else(|| invalid(0), StubOutcome::Return)
        }),
    );
    reg.register(
        "strpbrk",
        stub_handler(|a, mem, _| {
            find_any(mem, a.args[0], a.args[1]).map_or_else(|| invalid(0), StubOutcome::Return)
        }),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() -> (StubRegistry, GuestMemory) {
        let mut r = StubRegistry::new();
        install(&mut r);
        let mut m = GuestMemory::new();
        m.map_region(0x1000, 0x1000);
        (r, m)
    }

    fn call(
        r: &mut StubRegistry,
        m: &mut GuestMemory,
        name: &str,
        x: u64,
        y: u64,
        n: u64,
    ) -> StubOutcome {
        r.dispatch(name, [x, y, n, 0, 0, 0, 0, 0], 0, 0, 0, m)
            .unwrap()
    }

    #[test]
    fn strncasecmp_honors_the_count_and_touches_nothing_at_zero() {
        let (mut r, mut m) = setup();
        m.write_bytes(0x1100, b"RuStX\0").unwrap();
        m.write_bytes(0x1180, b"rUsTy\0").unwrap();
        assert_eq!(
            call(&mut r, &mut m, "_strncasecmp", 0x1100, 0x1180, 4),
            StubOutcome::Return(0)
        );
        assert_eq!(
            call(&mut r, &mut m, "_strncasecmp", 0x1100, 0x1180, 5),
            StubOutcome::Return(u64::from(u32::MAX))
        );
        assert_eq!(
            call(&mut r, &mut m, "_strncasecmp", 0, u64::MAX, 0),
            StubOutcome::Return(0)
        );
        m.write_bytes(0x1fff, b"R").unwrap();
        assert_eq!(
            call(&mut r, &mut m, "_strncasecmp", 0x1fff, 0x1180, 1),
            StubOutcome::Return(0)
        );
        assert_eq!(
            call(&mut r, &mut m, "_strncasecmp", 0x1fff, 0x1180, 2),
            invalid(u64::from(u32::MAX))
        );
    }

    #[test]
    fn strcasecmp_stops_at_nul_and_folds_only_ascii() {
        let (mut r, mut m) = setup();
        m.write_bytes(0x1100, b"RaD\0first").unwrap();
        m.write_bytes(0x1180, b"rAd\0second").unwrap();
        assert_eq!(
            call(&mut r, &mut m, "_strcasecmp", 0x1100, 0x1180, 0),
            StubOutcome::Return(0)
        );
        m.write_bytes(0x1100, &[0xc0, 0]).unwrap();
        m.write_bytes(0x1180, &[0xe0, 0]).unwrap();
        assert_eq!(
            call(&mut r, &mut m, "_strcasecmp", 0x1100, 0x1180, 0),
            StubOutcome::Return((-32i32) as u32 as u64)
        );
        assert_eq!(
            call(&mut r, &mut m, "_strcasecmp", 0x1180, 0x1100, 0),
            StubOutcome::Return(32)
        );
        assert_eq!(
            call(&mut r, &mut m, "_strcasecmp", 0x1180, 0, 0),
            invalid(u64::from(u32::MAX))
        );
    }

    #[test]
    fn strrchr_returns_last_matching_byte_including_the_terminator() {
        let (mut r, mut m) = setup();
        m.write_bytes(0x1100, &[0xff, b'x', 0xff, 0, 0xff]).unwrap();
        assert_eq!(
            call(&mut r, &mut m, "_strrchr", 0x1100, u64::MAX, 0),
            StubOutcome::Return(0x1102)
        );
        assert_eq!(
            call(&mut r, &mut m, "_strrchr", 0x1100, 0, 0),
            StubOutcome::Return(0x1103)
        );
        assert_eq!(
            call(&mut r, &mut m, "_strrchr", 0x1100, b'y' as u64, 0),
            StubOutcome::Return(0)
        );
        m.write_bytes(0x1fff, b"x").unwrap();
        assert_eq!(
            call(&mut r, &mut m, "_strrchr", 0x1fff, b'x' as u64, 0),
            invalid(0)
        );
    }

    #[test]
    fn strpbrk_returns_first_match_and_never_uses_an_unterminated_prefix() {
        let (mut r, mut m) = setup();
        m.write_bytes(0x1100, &[b'a', 0xff, b'b', 0, b'z']).unwrap();
        m.write_bytes(0x1180, &[b'b', 0xff, 0]).unwrap();
        m.write_bytes(0x1190, b"z\0a").unwrap();
        assert_eq!(
            call(&mut r, &mut m, "_strpbrk", 0x1100, 0x1180, 0),
            StubOutcome::Return(0x1101)
        );
        assert_eq!(
            call(&mut r, &mut m, "_strpbrk", 0x1100, 0x1190, 0),
            StubOutcome::Return(0)
        );
        assert_eq!(
            call(&mut r, &mut m, "_strpbrk", 0x1100, 0x1191, 0),
            StubOutcome::Return(0)
        );
        m.write_bytes(0x1fff, b"b").unwrap();
        assert_eq!(
            call(&mut r, &mut m, "_strpbrk", 0x1fff, 0x1180, 0),
            invalid(0)
        );
        assert_eq!(
            call(&mut r, &mut m, "_strpbrk", 0x1100, 0x1fff, 0),
            invalid(0)
        );
    }
}
