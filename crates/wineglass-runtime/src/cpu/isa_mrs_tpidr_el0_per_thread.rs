//! `MRS`/`MSR` of the software thread ID registers, per guest thread.
//!
//! TPIDR_EL0 is the EL0 read/write thread ID register: "Provides a location where
//! software executing at EL0 can store thread identifying information, for OS
//! management purposes. The PE makes no use of this register." Its field is
//! architecturally UNKNOWN at reset, and it is per thread of execution, so two
//! threads never observe each other's value. TPIDRRO_EL0 is the read-only sibling,
//! writable only at EL1 or higher: the architectural pseudocode for
//! `MSR TPIDRRO_EL0, <Xt>` is `elsif PSTATE.EL == EL0 then Undefined();`.
//!
//! Two things this module exists to get right, both of which the previous
//! implementation in `exec_system.rs` got wrong:
//!
//! 1. Storage was a `thread_local! { Cell<u64> }`. Guest pthreads in this runtime are
//!    cooperative contexts on one host thread (`cpu/pthreads.rs`: "Blocking operations
//!    park the current context instead of blocking the host/UI thread. This is not a
//!    host pthread ... implementation"), so a host thread-local is shared by every
//!    guest thread: a value written by one guest thread was visible to all of them.
//!    Here the value is keyed by the guest thread id the runtime already tracks for
//!    `pthread_getspecific`, so the register is per guest thread as specified.
//! 2. `MSR TPIDRRO_EL0, Xt` was accepted and stored. At EL0 that instruction is
//!    UNDEFINED, so accepting it silently turns a guest fault into a silent write.
//!    Here the write is refused with `WriteError::ReadOnly`, which the caller should
//!    surface as an unsupported/undefined instruction rather than a store.
//!
//! Values are not shared across `Machine` instances in one process, since the store is
//! keyed only by guest thread id; a test process that runs two machines on the same
//! host thread will see them share thread 1's value. Production runs one machine per
//! process, and guest thread exit clears the entry.

use std::cell::RefCell;
use std::collections::BTreeMap;

/// Number of system registers modelled here: TPIDR_EL0 and TPIDRRO_EL0.
const REGISTERS: usize = 2;

/// `sysreg()` in `exec_system.rs`: the 16-bit key the interpreter compares against,
/// assembled from the `op0`, `op1`, `CRn`, `CRm`, `op2` fields of the instruction.
///
/// The interpreter takes `(w >> 5) & 0xffff` from the instruction word, which covers
/// bits [20:5] — exactly these fields, in this order — so the two must agree bit for
/// bit. `decode` below is the check that they do.
pub const fn sysreg_key(op0: u32, op1: u32, crn: u32, crm: u32, op2: u32) -> u16 {
    ((op0 << 14) | (op1 << 11) | (crn << 7) | (crm << 3) | op2) as u16
}

/// TPIDR_EL0: op0=0b11, op1=0b011, CRn=0b1101, CRm=0b0000, op2=0b010.
pub const TPIDR_EL0_KEY: u16 = sysreg_key(3, 3, 13, 0, 2);

/// TPIDRRO_EL0: op0=0b11, op1=0b011, CRn=0b1101, CRm=0b0000, op2=0b011.
pub const TPIDRRO_EL0_KEY: u16 = sysreg_key(3, 3, 13, 0, 3);

/// One decoded `MRS`/`MSR` system-register access.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Access {
    /// True for `MRS` (read), false for `MSR` (write).
    pub read: bool,
    /// Target/source general register, `Xt`.
    pub rt: u8,
    /// The `op0`/`op1`/`CRn`/`CRm`/`op2` key, comparable with `TPIDR_EL0_KEY`.
    pub key: u16,
}

/// Decode an `MRS`/`MSR <system reg>` instruction word the way the interpreter does.
///
/// The instruction family is identified with `w & 0xffd0_0000 == 0xd510_0000`, which
/// pins bits [31:21] and bit [20] but deliberately leaves bit [21] free because that is
/// the `L` bit selecting read from write. Returns `None` for words outside that family.
pub fn decode(w: u32) -> Option<Access> {
    if w & 0xffd0_0000 != 0xd510_0000 {
        return None;
    }
    Some(Access {
        read: w & (1 << 21) != 0,
        rt: (w & 31) as u8,
        key: ((w >> 5) & 0xffff) as u16,
    })
}

/// The system registers this module stores.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Register {
    /// EL0 read/write thread ID register.
    TpidrEl0,
    /// EL0 read-only thread ID register; EL0 writes are UNDEFINED.
    TpidrroEl0,
}

impl Register {
    fn index(self) -> usize {
        match self {
            Register::TpidrEl0 => 0,
            Register::TpidrroEl0 => 1,
        }
    }

    /// Classify a decoded key, or `None` when it is not one of these registers.
    pub fn from_key(key: u16) -> Option<Register> {
        match key {
            TPIDR_EL0_KEY => Some(Register::TpidrEl0),
            TPIDRRO_EL0_KEY => Some(Register::TpidrroEl0),
            _ => None,
        }
    }
}

/// Why a write was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriteError {
    /// `MSR TPIDRRO_EL0, Xt` at EL0: the architecture makes this UNDEFINED.
    ReadOnly,
}

impl WriteError {
    /// The line to log when the guest executes a refused write. Shaped like the other
    /// ranked missing-API lines in this tree so the waves can grep them together.
    pub fn log_line(self, thread: u64) -> String {
        match self {
            WriteError::ReadOnly => format!(
                "[TPIDR:undefined] thread={thread} insn=\"MSR TPIDRRO_EL0\" \
                 reason=el0-write-undefined action=reject source=arm-arch-registers"
            ),
        }
    }
}

thread_local! {
    /// Guest-thread id -> [TPIDR_EL0, TPIDRRO_EL0].
    ///
    /// Keyed by guest thread id, not by host thread: guest pthreads are cooperative
    /// contexts sharing one host thread, so a host thread-local would merge them.
    static VALUES: RefCell<BTreeMap<u64, [u64; REGISTERS]>> = const { RefCell::new(BTreeMap::new()) };
}

/// Read a thread ID register for guest thread `thread`.
///
/// A thread that has never written the register reads as 0. The architecture says the
/// value is UNKNOWN at reset, so any deterministic choice is conforming; 0 is chosen so
/// behaviour is reproducible. This is a deliberate choice, not a claim about hardware.
pub fn read(thread: u64, register: Register) -> u64 {
    VALUES.with(|v| {
        v.borrow()
            .get(&thread)
            .map(|values| values[register.index()])
            .unwrap_or(0)
    })
}

/// Write a thread ID register for guest thread `thread`.
///
/// Returns `Err(WriteError::ReadOnly)` for `TPIDRRO_EL0`, leaving the stored value
/// untouched, because an EL0 write to that register is UNDEFINED.
pub fn write(thread: u64, register: Register, value: u64) -> Result<(), WriteError> {
    if register == Register::TpidrroEl0 {
        return Err(WriteError::ReadOnly);
    }
    VALUES.with(|v| {
        v.borrow_mut().entry(thread).or_insert([0; REGISTERS])[register.index()] = value;
    });
    Ok(())
}

/// Drop a guest thread's registers when the thread exits.
///
/// A new thread starts from the reset value, so a recycled thread id must not inherit
/// the previous occupant's value.
pub fn on_thread_exit(thread: u64) {
    VALUES.with(|v| {
        v.borrow_mut().remove(&thread);
    });
}

/// Number of guest threads with live state; used by tests and by leak checks.
pub fn tracked_threads() -> usize {
    VALUES.with(|v| v.borrow().len())
}

/// Why a system register that this module does not model is not emulated.
///
/// Returning a value for these would be worse than refusing: their EL0 behaviour is a
/// trap or UNDEFINED, so a plausible-looking number would hide a guest fault.
pub fn unsupported_reason(key: u16) -> &'static str {
    // Keys are sysreg_key(op0, op1, CRn, CRm, op2) from the register encodings.
    match key {
        // MIDR_EL1: op0=0b11, op1=0b000, CRn=0b0000, CRm=0b0000, op2=0b000.
        k if k == sysreg_key(3, 0, 0, 0, 0) => {
            "EL1-only ID register; EL0 access traps (ESR EC 0x18) or is UNDEFINED"
        }
        // MPIDR_EL1: op0=0b11, op1=0b000, CRn=0b0000, CRm=0b0000, op2=0b101.
        k if k == sysreg_key(3, 0, 0, 0, 5) => {
            "EL1-only affinity register; EL0 access is UNDEFINED"
        }
        // TPIDR_EL1: op0=0b11, op1=0b000, CRn=0b1101, CRm=0b0000, op2=0b100.
        k if k == sysreg_key(3, 0, 13, 0, 4) => "EL1-only thread ID register; not readable at EL0",
        _ => "not emulated; no measured EL0 behaviour to report",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Hand-computed instruction words, one bit field at a time:
    //   MRS Xt, <reg>  = 0xD53B_D000 | (op2 << 5) | rt   (L = 1 at bit 21, CRn = 13)
    //   MSR <reg>, Xt  = 0xD51B_D000 | (op2 << 5) | rt   (L = 0 at bit 21, CRn = 13)
    // so TPIDR_EL0 (op2 = 2) read into x6 is 0xD53B_D046, and TPIDRRO_EL0 (op2 = 3)
    // written from x0 is 0xD51B_D060. These are also the words the shipped unit test
    // in exec_system.rs uses, which is an independent check on the field layout.
    const MRS_TPIDR_EL0_X6: u32 = 0xd53b_d046;
    const MSR_TPIDR_EL0_X5: u32 = 0xd51b_d045;
    const MRS_TPIDRRO_EL0_X9: u32 = 0xd53b_d069;
    const MSR_TPIDRRO_EL0_X0: u32 = 0xd51b_d060;
    const MRS_MIDR_EL1_X0: u32 = 0xd538_0000;

    #[test]
    fn hand_computed_encodings_decode_to_the_documented_fields() {
        assert_eq!(
            decode(MRS_TPIDR_EL0_X6),
            Some(Access {
                read: true,
                rt: 6,
                key: 0xde82
            })
        );
        assert_eq!(
            decode(MSR_TPIDR_EL0_X5),
            Some(Access {
                read: false,
                rt: 5,
                key: 0xde82
            })
        );
        assert_eq!(
            decode(MRS_TPIDRRO_EL0_X9),
            Some(Access {
                read: true,
                rt: 9,
                key: 0xde83
            })
        );
        assert_eq!(
            decode(MSR_TPIDRRO_EL0_X0),
            Some(Access {
                read: false,
                rt: 0,
                key: 0xde83
            })
        );
        // 0xde82 = 0b11_011_1101_0000_010: op0=3, op1=3, CRn=13, CRm=0, op2=2.
        assert_eq!(TPIDR_EL0_KEY, 0xde82);
        assert_eq!(0xde82, 0b11_011_1101_0000_010);
        assert_eq!(TPIDRRO_EL0_KEY, 0xde83);
        assert_eq!(Register::from_key(0xde82), Some(Register::TpidrEl0));
        assert_eq!(Register::from_key(0xde83), Some(Register::TpidrroEl0));
    }

    #[test]
    fn el1_only_registers_decode_but_are_refused_with_a_reason() {
        // MIDR_EL1 reaches the MRS/MSR decoder (the family mask matches) but is not one
        // of ours, so it must fall through to the unsupported path with a reason. This
        // mirrors the shipped test that expects the interpreter to return "unsupported".
        let access = decode(MRS_MIDR_EL1_X0).expect("MIDR_EL1 is in the MRS family");
        assert!(access.read);
        assert_eq!(access.rt, 0);
        assert_eq!(access.key, sysreg_key(3, 0, 0, 0, 0));
        assert_eq!(Register::from_key(access.key), None);
        assert!(unsupported_reason(access.key).contains("EL1-only"));
        assert!(!unsupported_reason(0x1234).contains("EL1-only"));
    }

    #[test]
    fn tpidr_el0_is_per_guest_thread_not_per_host_thread() {
        let a = 7;
        let b = 8;
        write(a, Register::TpidrEl0, 0xdead_beef_0000_0010).unwrap();
        assert_eq!(read(a, Register::TpidrEl0), 0xdead_beef_0000_0010);
        // A second guest thread on the same host thread sees nothing: the whole point.
        assert_eq!(read(b, Register::TpidrEl0), 0);
        write(b, Register::TpidrEl0, 0x1234).unwrap();
        assert_eq!(read(b, Register::TpidrEl0), 0x1234);
        assert_eq!(read(a, Register::TpidrEl0), 0xdead_beef_0000_0010);
        on_thread_exit(a);
        on_thread_exit(b);
        assert_eq!(read(a, Register::TpidrEl0), 0);
        assert_eq!(tracked_threads(), 0);
    }

    #[test]
    fn the_previous_host_thread_local_storage_leaks_between_guest_threads() {
        // The pattern the interpreter used: one host thread-local Cell shared by every
        // cooperative guest context. Two guest threads are simulated by simply using the
        // same host thread twice, which is what the runtime does.
        use std::cell::Cell;
        thread_local! {
            static SHIPPED: Cell<u64> = const { Cell::new(0) };
        }
        let guest_thread_one = 1;
        let guest_thread_two = 2;
        SHIPPED.with(|c| c.set(0xabc << 4));
        // guest_thread_one writes, guest_thread_two reads: the value leaks across.
        assert_eq!(SHIPPED.with(Cell::get), 0xabc << 4);
        // The keyed store does not leak for the same pair of guest threads.
        write(guest_thread_one, Register::TpidrEl0, 0xabc << 4).unwrap();
        assert_eq!(read(guest_thread_two, Register::TpidrEl0), 0);
        on_thread_exit(guest_thread_one);
        on_thread_exit(guest_thread_two);
    }

    #[test]
    fn an_el0_write_to_tpidrro_el0_is_refused_and_leaves_the_value_alone() {
        let thread = 3;
        assert_eq!(
            write(thread, Register::TpidrroEl0, 0x5555),
            Err(WriteError::ReadOnly)
        );
        assert_eq!(read(thread, Register::TpidrroEl0), 0);
        let line = WriteError::ReadOnly.log_line(thread);
        assert!(line.starts_with("[TPIDR:undefined] thread=3"));
        assert!(line.contains("MSR TPIDRRO_EL0"));
        on_thread_exit(thread);
    }

    #[test]
    fn thread_exit_clears_state_so_a_recycled_id_starts_fresh() {
        let thread = 42;
        write(thread, Register::TpidrEl0, 0x9999).unwrap();
        on_thread_exit(thread);
        assert_eq!(read(thread, Register::TpidrEl0), 0);
        // Writing again after exit must not resurrect the old value.
        write(thread, Register::TpidrEl0, 0x1).unwrap();
        assert_eq!(read(thread, Register::TpidrEl0), 0x1);
        on_thread_exit(thread);
    }

    #[test]
    fn writes_outside_the_family_are_not_decoded() {
        // A plain ADD is not a system register access at all.
        assert_eq!(decode(0x8b01_0200), None);
        // A DC ZVA (0xD50B7420) keeps bit 20 clear and must not be claimed here.
        assert_eq!(decode(0xd50b_7420), None);
    }
}
