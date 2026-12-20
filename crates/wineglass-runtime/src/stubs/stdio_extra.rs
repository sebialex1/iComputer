//! Cheap stdio/POSIX stubs: fflush, setbuf, fputc, fprintf, remove, stat, tty, dup2, gz*.
//! FILE* identity is not modelled here: stdio streams are recognised only as
//! FILE* values 0..=2 (fd-style); other streams get counts but no output.
//! zlib gz* file APIs are unsupported (gzopen returns NULL).
use super::{
    format_guest, stack_variadic_arg, stub_handler, GuestMemory, StubArgs, StubOutcome,
    StubRegistry,
};

#[path = "math_extra.rs"]
pub(super) mod math_extra;
#[path = "printf.rs"]
pub(super) mod printf;

const MAX_TEXT: usize = 4096;
const FAIL: u64 = u64::MAX;

fn err(errno: u32) -> StubOutcome {
    StubOutcome::ReturnWithErrno { value: FAIL, errno }
}

fn is_std(fp: u64) -> bool {
    fp <= 2
}

fn log(fp: u64, bytes: &[u8]) {
    if is_std(fp) {
        let n = bytes.len().min(MAX_TEXT);
        eprintln!(
            "[guest-stdio] {}",
            String::from_utf8_lossy(&bytes[..n]).trim_end()
        );
    }
}

pub(super) fn install(reg: &mut StubRegistry) {
    for n in ["fflush", "setbuf", "setvbuf"] {
        reg.register(n, stub_handler(|_, _, _| StubOutcome::Return(0)));
    }
    reg.register(
        "fputc",
        stub_handler(|a, _, _| {
            log(a.args[1], &[a.args[0] as u8]);
            StubOutcome::Return(a.args[0] & 0xff)
        }),
    );
    reg.register(
        "fputs",
        stub_handler(|a, mem, _| {
            let s = mem.read_cstring(a.args[0], MAX_TEXT).unwrap_or_default();
            log(a.args[1], s.as_bytes());
            StubOutcome::Return(if s.is_empty() { 0 } else { s.len() as u64 })
        }),
    );
    reg.register(
        "fprintf",
        stub_handler(|a, mem, _| {
            let fmt = mem.read_cstring(a.args[1], 8192).unwrap_or_default();
            let mut idx = 1usize;
            let text = format_guest(&fmt, mem, &mut |m: &GuestMemory| {
                let v = stack_variadic_arg(a, m, idx);
                idx += 1;
                v
            });
            log(a.args[0], text.as_bytes());
            StubOutcome::Return(text.len() as u64)
        }),
    );
    reg.register(
        "vfprintf",
        stub_handler(|a, mem, _| {
            let fmt = mem.read_cstring(a.args[1], 8192).unwrap_or_default();
            let (va, mut i) = (a.args[2], 0u64);
            let text = format_guest(&fmt, mem, &mut |m: &GuestMemory| {
                let v = m.read_u64(va.wrapping_add(i * 8)).unwrap_or(0);
                i += 1;
                v
            });
            log(a.args[0], text.as_bytes());
            StubOutcome::Return(text.len() as u64)
        }),
    );
    reg.register(
        "fileno",
        stub_handler(|a, _, _| {
            StubOutcome::Return(if is_std(a.args[0]) { a.args[0] } else { FAIL })
        }),
    );
    for n in ["remove", "stat", "stat$INODE64", "lstat", "lstat$INODE64"] {
        reg.register(n, stub_handler(|_, _, _| err(2)));
    }
    for n in ["tcgetattr", "tcsetattr"] {
        reg.register(n, stub_handler(|_, _, _| err(25)));
    }
    reg.register(
        "dup2",
        stub_handler(|a: &StubArgs, _, _| {
            if (a.args[0] as i32) >= 0 && (a.args[0] as i32) <= 2 && (a.args[1] as i32) >= 0 {
                StubOutcome::Return(a.args[1] as u32 as u64)
            } else {
                err(9)
            }
        }),
    );
    reg.register("gzopen", stub_handler(|_, _, _| StubOutcome::Return(0)));
    for n in ["gzread", "gzclose"] {
        reg.register(n, stub_handler(|_, _, _| StubOutcome::Return(FAIL)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(
        reg: &mut StubRegistry,
        mem: &mut GuestMemory,
        n: &str,
        a: [u64; 8],
        sp: u64,
    ) -> StubOutcome {
        reg.dispatch(n, a, 0, 0, sp, mem).unwrap()
    }

    #[test]
    fn basics() {
        let mut reg = StubRegistry::with_builtins();
        let mut mem = GuestMemory::new();
        mem.map_region(0x1000, 0x2000);
        mem.write_bytes(0x1000, b"n=%d\0").unwrap();
        mem.write_u64(0x1800, 7).unwrap();
        assert_eq!(
            call(
                &mut reg,
                &mut mem,
                "fprintf",
                [2, 0x1000, 0, 0, 0, 0, 0, 0],
                0x1800
            ),
            StubOutcome::Return(3)
        );
        assert_eq!(
            call(
                &mut reg,
                &mut mem,
                "fputs",
                [0x1000, 9, 0, 0, 0, 0, 0, 0],
                0
            ),
            StubOutcome::Return(4)
        );
        assert_eq!(
            call(&mut reg, &mut mem, "fflush", [0; 8], 0),
            StubOutcome::Return(0)
        );
        assert_eq!(
            call(
                &mut reg,
                &mut mem,
                "remove",
                [0x1000, 0, 0, 0, 0, 0, 0, 0],
                0
            ),
            err(2)
        );
        assert_eq!(call(&mut reg, &mut mem, "tcgetattr", [0; 8], 0), err(25));
        assert_eq!(
            call(&mut reg, &mut mem, "dup2", [1, 5, 0, 0, 0, 0, 0, 0], 0),
            StubOutcome::Return(5)
        );
        assert_eq!(
            call(&mut reg, &mut mem, "dup2", [77, 5, 0, 0, 0, 0, 0, 0], 0),
            err(9)
        );
        assert_eq!(
            call(&mut reg, &mut mem, "gzopen", [0; 8], 0),
            StubOutcome::Return(0)
        );
    }
}
