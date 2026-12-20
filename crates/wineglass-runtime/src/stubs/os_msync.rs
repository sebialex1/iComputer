//! `msync(2)` for the Darwin guest ABI.
//!
//! The guest calls `msync(addr, len, flags)` and expects Darwin's answers, not the host's.
//! Two things make that non-obvious:
//!
//! * Darwin's `MS_SYNC` is `0x10`, not the `0x04` used on Linux, so a forwarded flag word
//!   silently loses its meaning. These are the values from Apple's own `<sys/mman.h>`.
//! * Darwin validates in a fixed order — address/size sanitising first, then the
//!   contradictory-flags check, then the mapping walk — and each stage has its own errno.
//!   `len == 0` is rejected even when the address is unmapped, because sanitising happens
//!   before the mapping is consulted.
//!
//! This module is the decision layer only: it classifies, checks and reports. The caller
//! supplies whether the guest range is mapped, and performs whatever host flush the
//! returned [`MsyncOp`] asks for.

/// Page size the guest sees: iOS runs 16 KiB pages on arm64.
pub const PAGE_SIZE: u64 = 0x4000;

/// `MS_ASYNC` — return immediately.
pub const MS_ASYNC: i32 = 0x0001;
/// `MS_INVALIDATE` — invalidate cached data.
pub const MS_INVALIDATE: i32 = 0x0002;
/// `MS_KILLPAGES` — invalidate pages, leave mapped.
pub const MS_KILLPAGES: i32 = 0x0004;
/// `MS_DEACTIVATE` — deactivate pages, leave mapped.
pub const MS_DEACTIVATE: i32 = 0x0008;
/// `MS_SYNC` — perform synchronous writes. Note this is `0x10` on Darwin.
pub const MS_SYNC: i32 = 0x0010;

/// `EIO` — an I/O error occurred while writing.
pub const EIO: i32 = 5;
/// `ENOMEM` — the range includes an unmapped page.
pub const ENOMEM: i32 = 12;
/// `EINVAL` — bad address, bad length, or contradictory flags.
pub const EINVAL: i32 = 22;

/// `EBUSY` is documented by Darwin for "addresses are locked and `MS_INVALIDATE` was
/// given", but the kernel's `msync` never produces it: page-lock conflicts surface as
/// `KERN_FAILURE` and come out as `EIO`. Kept here only so callers do not have to guess
/// why it is absent from [`MsyncError`].
pub const EBUSY_DOCUMENTED_ONLY: i32 = 16;

/// What the kernel does about writing pages back.
///
/// The kernel's `msync_nocancel` sets a write-back bit *only* when neither `MS_KILLPAGES`
/// nor `MS_DEACTIVATE` is present, so those two operations suppress write-back entirely
/// instead of combining with it. Modelling that explicitly is what keeps a stray
/// `MS_ASYNC` alongside `MS_KILLPAGES` from being reported as an asynchronous write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Writeback {
    /// No write-back: a kill-pages or deactivate operation.
    Suppressed,
    /// Write back and wait.
    Synchronous,
    /// Write back without waiting.
    Asynchronous,
}

/// The operations one `msync` call performs, decoded from the flags word.
///
/// `kill_pages` and `deactivate` are independent bits in the kernel and can both be set;
/// collapsing them into one choice would silently drop one of the two operations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SyncFlags {
    /// Write-back behaviour; see [`Writeback`].
    pub writeback: Writeback,
    /// `MS_KILLPAGES`: drop the pages, keep the mapping.
    pub kill_pages: bool,
    /// `MS_DEACTIVATE`: deactivate the pages, keep the mapping.
    pub deactivate: bool,
    /// `MS_INVALIDATE`: drop cached copies after writing back.
    pub invalidate: bool,
}

/// A validated `msync` request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MsyncOp {
    /// Page-aligned start of the range to synchronise.
    pub start: u64,
    /// Length rounded up to whole pages; the guest may pass a partial final page.
    pub len: u64,
    /// The operations to perform, decoded from the flags word.
    pub flags: SyncFlags,
}

impl MsyncOp {
    /// Stable diagnostic line for the stub trace.
    pub fn log_line(&self, addr: u64, guest_len: u64) -> String {
        let mode = match self.flags.writeback {
            Writeback::Synchronous => "sync",
            Writeback::Asynchronous => "async",
            Writeback::Suppressed => "none",
        };
        let mut ops = String::new();
        if self.flags.kill_pages {
            ops.push_str("+killpages");
        }
        if self.flags.deactivate {
            ops.push_str("+deactivate");
        }
        format!(
            "[os:msync] addr={addr:#x} len={guest_len} mode={mode}{ops} invalidate={} pages={} -> 0",
            self.flags.invalidate,
            self.len / PAGE_SIZE
        )
    }
}

/// Why an `msync` request was rejected, with the errno the guest must see.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MsyncError {
    /// Address not page-aligned, zero length, range overflow, or contradictory flags.
    Invalid,
    /// The range (after rounding up) touches a page that is not mapped.
    Hole,
    /// The host reported an I/O failure while writing back.
    Io,
}

impl MsyncError {
    /// The errno value the guest observes.
    pub fn errno(self) -> i32 {
        match self {
            MsyncError::Invalid => EINVAL,
            MsyncError::Hole => ENOMEM,
            MsyncError::Io => EIO,
        }
    }

    /// Stable diagnostic line for the stub trace.
    pub fn log_line(self, addr: u64, guest_len: u64) -> String {
        let name = match self {
            MsyncError::Invalid => "EINVAL",
            MsyncError::Hole => "ENOMEM",
            MsyncError::Io => "EIO",
        };
        format!(
            "[os:msync] addr={addr:#x} len={guest_len} -> -1 {name} ({})",
            self.errno()
        )
    }
}

/// Decode the flags word, rejecting only what Darwin rejects.
///
/// Darwin's kernel checks exactly one contradiction — `MS_SYNC` together with `MS_ASYNC` —
/// and does not mask off unknown bits, so stray bits are accepted rather than refused.
/// It also permits `MS_ASYNC | MS_INVALIDATE`, which FreeBSD rejects; guest code written
/// against FreeBSD may therefore rely on a combination Linux would refuse.
///
/// When neither `MS_ASYNC` nor a kill/deactivate bit is present the operation is
/// synchronous, so `flags == 0` is a valid synchronous sync on Darwin.
pub fn classify(flags: i32) -> Result<SyncFlags, MsyncError> {
    if flags & MS_SYNC != 0 && flags & MS_ASYNC != 0 {
        return Err(MsyncError::Invalid);
    }
    let kill_pages = flags & MS_KILLPAGES != 0;
    let deactivate = flags & MS_DEACTIVATE != 0;
    // The kernel's write-back choice is guarded by `!(flags & (MS_KILLPAGES |
    // MS_DEACTIVATE))`, so a kill or deactivate operation never also writes back, and an
    // async bit supplied alongside one of them is ignored rather than honoured.
    let writeback = if kill_pages || deactivate {
        Writeback::Suppressed
    } else if flags & MS_ASYNC != 0 {
        Writeback::Asynchronous
    } else {
        Writeback::Synchronous
    };
    Ok(SyncFlags {
        writeback,
        kill_pages,
        deactivate,
        invalidate: flags & MS_INVALIDATE != 0,
    })
}

/// Validate `addr`/`len` the way the kernel's sanitiser does, before flags are looked at.
///
/// Only the start address must be page-aligned; a partial final page is legal and the
/// range is rounded up. A wrapping range and a zero length are both `EINVAL`.
pub fn sanitize(addr: u64, len: u64) -> Result<(u64, u64), MsyncError> {
    if addr.checked_add(len).is_none() {
        return Err(MsyncError::Invalid);
    }
    if addr % PAGE_SIZE != 0 {
        return Err(MsyncError::Invalid);
    }
    if len == 0 {
        return Err(MsyncError::Invalid);
    }
    let rounded = len.div_ceil(PAGE_SIZE) * PAGE_SIZE;
    Ok((addr, rounded))
}

/// Full `msync` decision for a guest range.
///
/// `mapped` must answer for whole pages: true only when every byte of `[start, start+len)`
/// belongs to a guest mapping. Darwin sets `VM_SYNC_CONTIGUOUS`, so a single unmapped page
/// anywhere in the range fails the call with `ENOMEM` rather than syncing the rest.
///
/// The stage order mirrors the kernel: a bad address reports `EINVAL` even when the range
/// is also unmapped, and a contradictory flag word also reports `EINVAL`.
pub fn plan(
    addr: u64,
    len: u64,
    flags: i32,
    mapped: impl FnOnce(u64, u64) -> bool,
) -> Result<MsyncOp, MsyncError> {
    let (start, rounded) = sanitize(addr, len)?;
    let flags = classify(flags)?;
    if !mapped(start, rounded) {
        return Err(MsyncError::Hole);
    }
    Ok(MsyncOp {
        start,
        len: rounded,
        flags,
    })
}

/// Map a host write-back failure onto the errno Darwin reports.
///
/// `KERN_SUCCESS` becomes `Ok`, `KERN_INVALID_ADDRESS` becomes `ENOMEM`,
/// `KERN_FAILURE` becomes `EIO`, and anything else — `KERN_NO_SPACE` included, since the
/// kernel's switch has no case for it — becomes `EINVAL`.
pub fn from_host_status(status: i32) -> Result<(), MsyncError> {
    match status {
        0 => Ok(()),
        // KERN_INVALID_ADDRESS is the documented hole case.
        1 => Err(MsyncError::Hole),
        // KERN_FAILURE is the documented I/O failure.
        5 => Err(MsyncError::Io),
        // Everything else, KERN_NO_SPACE included, falls into the kernel's `default:` arm
        // and is reported as EINVAL. KERN_NO_SPACE is *not* an out-of-memory answer from
        // msync even though its name suggests it; the switch in `msync_nocancel` has no
        // case for it.
        _ => Err(MsyncError::Invalid),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Range `[base, base + pages * PAGE_SIZE)` is mapped; nothing else is.
    fn only(base: u64, pages: u64) -> impl FnOnce(u64, u64) -> bool {
        let end = base + pages * PAGE_SIZE;
        move |start, len| start >= base && start + len <= end
    }

    fn nothing(_start: u64, _len: u64) -> bool {
        false
    }

    #[test]
    fn flag_values_are_darwins_not_linuxs() {
        assert_eq!(MS_ASYNC, 0x1);
        assert_eq!(MS_INVALIDATE, 0x2);
        assert_eq!(MS_KILLPAGES, 0x4);
        assert_eq!(MS_DEACTIVATE, 0x8);
        assert_eq!(MS_SYNC, 0x10);
        // The whole point: forwarding a Linux flag word would lose the sync bit.
        assert_ne!(MS_SYNC, 0x04, "0x04 is the Linux MS_SYNC");
        assert_eq!(EINVAL, 22);
        assert_eq!(ENOMEM, 12);
        assert_eq!(EIO, 5);
    }

    #[test]
    fn zero_flags_is_a_valid_synchronous_sync() {
        // Darwin's MS_SYNC is a bit, so "no sync/async bit" means synchronous. Linux
        // rejects a zero flags word; Darwin accepts it.
        let op = plan(PAGE_SIZE, 100, 0, only(PAGE_SIZE, 1)).expect("flags 0 is valid");
        assert_eq!(op.flags.writeback, Writeback::Synchronous);
        assert!(!op.flags.invalidate);
        assert!(!op.flags.kill_pages && !op.flags.deactivate);
        assert_eq!(op.len, PAGE_SIZE, "100 bytes round up to one page");
    }

    #[test]
    fn contradictory_sync_and_async_flags_are_invalid() {
        let e = plan(PAGE_SIZE, PAGE_SIZE, MS_SYNC | MS_ASYNC, only(PAGE_SIZE, 1)).unwrap_err();
        assert_eq!(e, MsyncError::Invalid);
        assert_eq!(e.errno(), EINVAL);
        assert!(e.log_line(PAGE_SIZE, PAGE_SIZE).contains("EINVAL"));
    }

    #[test]
    fn async_with_invalidate_is_accepted_although_freebsd_refuses_it() {
        let op = plan(
            PAGE_SIZE,
            PAGE_SIZE,
            MS_ASYNC | MS_INVALIDATE,
            only(PAGE_SIZE, 1),
        )
        .expect("Darwin allows MS_ASYNC | MS_INVALIDATE");
        assert_eq!(op.flags.writeback, Writeback::Asynchronous);
        assert!(op.flags.invalidate);
    }

    #[test]
    fn unknown_flag_bits_are_ignored_rather_than_refused() {
        // The kernel checks only the MS_SYNC/MS_ASYNC contradiction and never masks the
        // flag word, so a stray bit does not fail the call.
        let op = plan(PAGE_SIZE, PAGE_SIZE, MS_SYNC | 0x100, only(PAGE_SIZE, 1))
            .expect("unknown bits are accepted");
        assert_eq!(op.flags.writeback, Writeback::Synchronous);
        let op = plan(PAGE_SIZE, PAGE_SIZE, 0x8000, only(PAGE_SIZE, 1))
            .expect("unknown bits without sync semantics still succeed");
        assert_eq!(op.flags.writeback, Writeback::Synchronous);
    }

    #[test]
    fn killpages_and_deactivate_suppress_write_back() {
        let op = plan(PAGE_SIZE, PAGE_SIZE, MS_KILLPAGES, only(PAGE_SIZE, 1)).unwrap();
        assert_eq!(op.flags.writeback, Writeback::Suppressed);
        assert!(op.flags.kill_pages && !op.flags.deactivate);
        let op = plan(
            PAGE_SIZE,
            PAGE_SIZE,
            MS_DEACTIVATE | MS_INVALIDATE,
            only(PAGE_SIZE, 1),
        )
        .unwrap();
        assert_eq!(op.flags.writeback, Writeback::Suppressed);
        assert!(op.flags.deactivate && !op.flags.kill_pages);
        assert!(op.flags.invalidate);
    }

    #[test]
    fn killpages_together_with_deactivate_performs_both_operations() {
        // The kernel sets each bit independently, so both operations happen. An
        // either/or model would drop one of them silently.
        let op = plan(
            PAGE_SIZE,
            PAGE_SIZE,
            MS_KILLPAGES | MS_DEACTIVATE,
            only(PAGE_SIZE, 1),
        )
        .unwrap();
        assert!(op.flags.kill_pages, "MS_KILLPAGES must not be lost");
        assert!(op.flags.deactivate, "MS_DEACTIVATE must not be lost");
        assert_eq!(op.flags.writeback, Writeback::Suppressed);
    }

    #[test]
    fn an_async_bit_alongside_killpages_does_not_write_back() {
        // The kernel guards its write-back choice on the absence of the kill/deactivate
        // bits, so MS_ASYNC together with MS_KILLPAGES is not an asynchronous write.
        let op = plan(
            PAGE_SIZE,
            PAGE_SIZE,
            MS_KILLPAGES | MS_ASYNC,
            only(PAGE_SIZE, 1),
        )
        .unwrap();
        assert_eq!(op.flags.writeback, Writeback::Suppressed);
        assert!(op.flags.kill_pages);
    }

    #[test]
    fn unaligned_start_is_invalid_but_a_partial_final_page_is_fine() {
        assert_eq!(
            plan(PAGE_SIZE + 1, PAGE_SIZE, MS_SYNC, only(PAGE_SIZE, 2)).unwrap_err(),
            MsyncError::Invalid
        );
        // One byte short of two pages: rounded up to two, still valid.
        let op = plan(
            2 * PAGE_SIZE,
            2 * PAGE_SIZE - 1,
            MS_SYNC,
            only(2 * PAGE_SIZE, 2),
        )
        .unwrap();
        assert_eq!(op.len, 2 * PAGE_SIZE);
    }

    #[test]
    fn zero_length_fails_before_the_mapping_is_consulted() {
        // Unmapped address, but the kernel sanitises first, so the guest sees EINVAL and
        // never ENOMEM.
        let e = plan(0x80_0000, 0, MS_SYNC, nothing).unwrap_err();
        assert_eq!(e, MsyncError::Invalid);
        assert_eq!(e.errno(), EINVAL);
        assert_zero_len_would_be_mapped_errno_otherwise();
    }

    fn assert_zero_len_would_be_mapped_errno_otherwise() {
        // Same unmapped address with a non-zero length reports ENOMEM instead, proving the
        // zero-length case is decided by sanitising and not by the mapping.
        let e = plan(0x80_0000, PAGE_SIZE, MS_SYNC, nothing).unwrap_err();
        assert_eq!(e.errno(), ENOMEM);
    }

    #[test]
    fn wrapping_range_is_invalid() {
        let e = plan(u64::MAX - PAGE_SIZE + 1, PAGE_SIZE, MS_SYNC, only(0, 1)).unwrap_err();
        assert_eq!(e, MsyncError::Invalid);
        let e = plan(u64::MAX - PAGE_SIZE + 1, 2 * PAGE_SIZE, MS_SYNC, only(0, 1)).unwrap_err();
        assert_eq!(e.errno(), EINVAL);
    }

    #[test]
    fn an_unmapped_page_anywhere_in_the_range_is_enomem() {
        // Contiguous range requirement: three pages requested, only two mapped.
        let e = plan(PAGE_SIZE, 3 * PAGE_SIZE, MS_SYNC, only(PAGE_SIZE, 2)).unwrap_err();
        assert_eq!(e, MsyncError::Hole);
        assert_eq!(e.errno(), ENOMEM);
        assert!(e.log_line(PAGE_SIZE, 3 * PAGE_SIZE).contains("ENOMEM"));
        // Exactly the mapped part succeeds.
        let op = plan(PAGE_SIZE, 2 * PAGE_SIZE, MS_SYNC, only(PAGE_SIZE, 2)).unwrap();
        assert_eq!(op.len, 2 * PAGE_SIZE);
    }

    #[test]
    fn host_status_maps_to_darwin_errnos() {
        assert_eq!(from_host_status(0), Ok(()));
        assert_eq!(from_host_status(1).unwrap_err().errno(), ENOMEM); // KERN_INVALID_ADDRESS
                                                                      // KERN_NO_SPACE has no case in the kernel's switch, so it lands on the default arm
                                                                      // and the guest sees EINVAL, not ENOMEM.
        assert_eq!(from_host_status(3).unwrap_err().errno(), EINVAL);
        assert_eq!(from_host_status(5).unwrap_err().errno(), EIO); // KERN_FAILURE
        assert_eq!(from_host_status(2).unwrap_err().errno(), EINVAL); // anything else
    }

    #[test]
    fn log_lines_are_stable() {
        let op = plan(
            PAGE_SIZE,
            2 * PAGE_SIZE,
            MS_SYNC | MS_INVALIDATE,
            only(PAGE_SIZE, 2),
        )
        .unwrap();
        assert_eq!(
            op.log_line(0x4000, 2 * PAGE_SIZE as u64),
            "[os:msync] addr=0x4000 len=32768 mode=sync invalidate=true pages=2 -> 0"
        );
        let op = plan(PAGE_SIZE, PAGE_SIZE, MS_ASYNC, only(PAGE_SIZE, 1)).unwrap();
        assert!(op
            .log_line(0x4000, PAGE_SIZE as u64)
            .contains("mode=async invalidate=false"));
    }
}
