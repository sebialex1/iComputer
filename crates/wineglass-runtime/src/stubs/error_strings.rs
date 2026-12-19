//! Error text for the Darwin guest C locale. Do not query host libc: both
//! errno numbers and messages differ between Darwin, Linux, and Windows.
use super::{stub_handler, GuestMemory, StubOutcome, StubRegistry};
use std::borrow::Cow;

const EINVAL: u32 = 22;
const ENOMEM: u32 = 12;
const ERANGE: u64 = 34;
const SLOT_BYTES: usize = 64;

// The Darwin errno values in order, not the host's errno values.
// Reference: Apple Libc gen/errlst.c and string/FreeBSD/strerror.c.
const DARWIN_ERRORS: [&str; 108] = [
    "Undefined error: 0",
    "Operation not permitted",
    "No such file or directory",
    "No such process",
    "Interrupted system call",
    "Input/output error",
    "Device not configured",
    "Argument list too long",
    "Exec format error",
    "Bad file descriptor",
    "No child processes",
    "Resource deadlock avoided",
    "Cannot allocate memory",
    "Permission denied",
    "Bad address",
    "Block device required",
    "Resource busy",
    "File exists",
    "Cross-device link",
    "Operation not supported by device",
    "Not a directory",
    "Is a directory",
    "Invalid argument",
    "Too many open files in system",
    "Too many open files",
    "Inappropriate ioctl for device",
    "Text file busy",
    "File too large",
    "No space left on device",
    "Illegal seek",
    "Read-only file system",
    "Too many links",
    "Broken pipe",
    "Numerical argument out of domain",
    "Result too large",
    "Resource temporarily unavailable",
    "Operation now in progress",
    "Operation already in progress",
    "Socket operation on non-socket",
    "Destination address required",
    "Message too long",
    "Protocol wrong type for socket",
    "Protocol not available",
    "Protocol not supported",
    "Socket type not supported",
    "Operation not supported",
    "Protocol family not supported",
    "Address family not supported by protocol family",
    "Address already in use",
    "Can't assign requested address",
    "Network is down",
    "Network is unreachable",
    "Network dropped connection on reset",
    "Software caused connection abort",
    "Connection reset by peer",
    "No buffer space available",
    "Socket is already connected",
    "Socket is not connected",
    "Can't send after socket shutdown",
    "Too many references: can't splice",
    "Operation timed out",
    "Connection refused",
    "Too many levels of symbolic links",
    "File name too long",
    "Host is down",
    "No route to host",
    "Directory not empty",
    "Too many processes",
    "Too many users",
    "Disc quota exceeded",
    "Stale NFS file handle",
    "Too many levels of remote in path",
    "RPC struct is bad",
    "RPC version wrong",
    "RPC prog. not avail",
    "Program version wrong",
    "Bad procedure for program",
    "No locks available",
    "Function not implemented",
    "Inappropriate file type or format",
    "Authentication error",
    "Need authenticator",
    "Device power is off",
    "Device error",
    "Value too large to be stored in data type",
    "Bad executable (or shared library)",
    "Bad CPU type in executable",
    "Shared library version mismatch",
    "Malformed Mach-o file",
    "Operation canceled",
    "Identifier removed",
    "No message of desired type",
    "Illegal byte sequence",
    "Attribute not found",
    "Bad message",
    "EMULTIHOP (Reserved)",
    "No message available on STREAM",
    "ENOLINK (Reserved)",
    "No STREAM resources",
    "Not a STREAM",
    "Protocol error",
    "STREAM ioctl timeout",
    "Operation not supported on socket",
    "Policy not found",
    "State not recoverable",
    "Previous owner died",
    "Interface output queue is full",
    "Capabilities insufficient",
];

fn message(code: i32) -> (Option<usize>, Cow<'static, str>) {
    let index = code as usize;
    if let Some(text) = DARWIN_ERRORS.get(index) {
        (Some(index), Cow::Borrowed(text))
    } else {
        (None, Cow::Owned(format!("Unknown error: {code}")))
    }
}

/// One process-local guest allocation, one immutable address per known code,
/// and one reusable buffer for unknown codes (Darwin permits overwriting it).
#[derive(Default)]
struct ErrorArena {
    base: Option<u64>,
    filled: u128,
}

impl ErrorArena {
    fn store(&mut self, mem: &mut GuestMemory, index: Option<usize>, text: &str) -> Option<u64> {
        let size = ((DARWIN_ERRORS.len() + 1) * SLOT_BYTES) as u64;
        let base = match self.base.filter(|&ptr| mem.is_mapped(ptr, size)) {
            Some(base) => base,
            None => {
                let base = mem.allocate_scratch(size)?;
                self.base = Some(base);
                self.filled = 0;
                base
            }
        };
        let slot = index.unwrap_or(DARWIN_ERRORS.len());
        let addr = base + (slot * SLOT_BYTES) as u64;
        if index.is_some_and(|i| self.filled & (1u128 << i) != 0) {
            return Some(addr);
        }
        let mut bytes = [0; SLOT_BYTES];
        bytes
            .get_mut(..text.len())?
            .copy_from_slice(text.as_bytes());
        mem.write_bytes(addr, bytes.get(..=text.len())?).ok()?;
        if let Some(i) = index {
            self.filled |= 1u128 << i;
        }
        Some(addr)
    }
}

pub(super) fn install(reg: &mut StubRegistry) {
    let mut arena = ErrorArena::default();
    reg.register(
        "strerror",
        stub_handler(move |a, mem, _| {
            let (index, text) = message(a.args[0] as i32);
            match arena.store(mem, index, &text) {
                Some(value) if index.is_some() => StubOutcome::Return(value),
                Some(value) => StubOutcome::ReturnWithErrno {
                    value,
                    errno: EINVAL,
                },
                None => StubOutcome::ReturnWithErrno {
                    value: 0,
                    errno: ENOMEM,
                },
            }
        }),
    );
    reg.register(
        "strerror_r",
        stub_handler(|a, mem, _| {
            let [code, dst, size, ..] = a.args;
            let (index, text) = message(code as i32);
            // Darwin gives invalid errno precedence over truncation. No attempt
            // to write at all for size zero, even when the pointer is null.
            let status = if index.is_none() {
                u64::from(EINVAL)
            } else if size <= text.len() as u64 {
                ERANGE
            } else {
                0
            };
            if size > 0 {
                let n = (size - 1).min(text.len() as u64) as usize;
                let mut bytes = [0; SLOT_BYTES];
                bytes[..n].copy_from_slice(&text.as_bytes()[..n]);
                // A short valid buffer gets the documented NUL-terminated
                // truncation. An invalid range never sees a partial write.
                if dst == 0 || mem.write_bytes(dst, &bytes[..=n]).is_err() {
                    return StubOutcome::Return(u64::from(EINVAL));
                }
            }
            StubOutcome::Return(status)
        }),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dispatch(
        reg: &mut StubRegistry,
        mem: &mut GuestMemory,
        symbol: &str,
        a: u64,
        b: u64,
        c: u64,
    ) -> StubOutcome {
        reg.dispatch(symbol, [a, b, c, 0, 0, 0, 0, 0], 0, 0, 0, mem)
            .unwrap()
    }

    #[test]
    fn known_strerror_pointers_are_stable_and_use_darwin_values() {
        let mut r = StubRegistry::new();
        let mut m = GuestMemory::new();
        install(&mut r);
        let StubOutcome::Return(p) = dispatch(&mut r, &mut m, "_strerror", 35, 0, 0) else {
            panic!("no Darwin EAGAIN string")
        };
        assert_eq!(
            m.read_cstring(p, 64).unwrap(),
            "Resource temporarily unavailable"
        );
        let StubOutcome::Return(q) = dispatch(&mut r, &mut m, "_strerror", 102, 0, 0) else {
            panic!("no Darwin EOPNOTSUPP string")
        };
        assert_eq!(
            m.read_cstring(q, 64).unwrap(),
            "Operation not supported on socket"
        );
        assert_ne!(p, q);
        assert_eq!(
            dispatch(&mut r, &mut m, "_strerror", 35, 0, 0),
            StubOutcome::Return(p)
        );
        assert_eq!(
            m.read_cstring(p, 64).unwrap(),
            "Resource temporarily unavailable"
        );
    }

    #[test]
    fn unknown_strerror_reuses_one_scratch_slot_and_sets_errno() {
        let mut r = StubRegistry::new();
        let mut m = GuestMemory::new();
        install(&mut r);
        let StubOutcome::ReturnWithErrno {
            value: p,
            errno: 22,
        } = dispatch(&mut r, &mut m, "_strerror", u64::MAX, 0, 0)
        else {
            panic!("unknown errno did not set EINVAL")
        };
        assert_eq!(m.read_cstring(p, 64).unwrap(), "Unknown error: -1");
        assert_eq!(
            dispatch(&mut r, &mut m, "_strerror", 127, 0, 0),
            StubOutcome::ReturnWithErrno {
                value: p,
                errno: 22
            }
        );
        assert_eq!(m.read_cstring(p, 64).unwrap(), "Unknown error: 127");
    }

    #[test]
    fn strerror_r_truncates_valid_buffer_but_never_overwrites_its_neighbor() {
        let mut r = StubRegistry::new();
        let mut m = GuestMemory::new();
        m.map_region(0x1000, 0x1000);
        install(&mut r);
        m.write_bytes(0x1100, &[0xA5; 32]).unwrap();
        assert_eq!(
            dispatch(&mut r, &mut m, "_strerror_r", 22, 0x1100, 8),
            StubOutcome::Return(34)
        );
        assert_eq!(m.read_bytes(0x1100, 9).unwrap(), b"Invalid\0\xA5");
        assert_eq!(
            dispatch(&mut r, &mut m, "_strerror_r", 127, 0x1100, 8),
            StubOutcome::Return(22)
        );
        assert_eq!(m.read_bytes(0x1100, 9).unwrap(), b"Unknown\0\xA5");
        assert_eq!(
            dispatch(&mut r, &mut m, "_strerror_r", 2, 0x1100, 32),
            StubOutcome::Return(0)
        );
        assert_eq!(
            m.read_cstring(0x1100, 32).unwrap(),
            "No such file or directory"
        );
        assert_eq!(
            dispatch(&mut r, &mut m, "_strerror_r", 2, 0, 0),
            StubOutcome::Return(34)
        );
        assert_eq!(
            dispatch(&mut r, &mut m, "_strerror_r", 127, 0, 0),
            StubOutcome::Return(22)
        );
    }

    #[test]
    fn strerror_r_does_not_partially_write_an_unmapped_destination() {
        let mut r = StubRegistry::new();
        let mut m = GuestMemory::new();
        m.map_region(0x1000, 0x1000);
        install(&mut r);
        m.write_bytes(0x1ffc, &[0xA5; 4]).unwrap();
        assert_eq!(
            dispatch(&mut r, &mut m, "_strerror_r", 2, 0x1ffc, 8),
            StubOutcome::Return(22)
        );
        assert_eq!(m.read_bytes(0x1ffc, 4).unwrap(), [0xA5; 4]);
        assert_eq!(
            dispatch(&mut r, &mut m, "_strerror_r", 2, 0, 12),
            StubOutcome::Return(22)
        );
    }
}
