//! Darwin `sem_wait`/`sem_post` semantics for guest POSIX semaphores.
//!
//! Documented behaviour implemented here, from Apple's own sources:
//!
//! * `sem_wait` returns 0 when the lock was acquired, otherwise -1 with `errno`
//!   set and "the state of the semaphore is unchanged". Its documented failures
//!   are `EAGAIN` (the semaphore is already locked, i.e. `sem_trywait` on zero),
//!   `EDEADLK` (a deadlock was detected), `EINTR` (interrupted by a signal) and
//!   `EINVAL` (`sem` is not a valid semaphore descriptor).
//! * `sem_post` returns 0 on success, otherwise -1 with `errno`; its documented
//!   failure is `EINVAL` (invalid descriptor). Apple further documents that on
//!   success "all threads which are waiting on the semaphore are awakened", and
//!   that `sem_post` "is reentrant with respect to signals and may be called from
//!   within a signal handler" — so the post path here is a bounded state update
//!   with no allocation and no re-entry into guest code.
//! * `sem_t` on Darwin is `typedef int sem_t`, so the guest footprint of one
//!   semaphore is a 4-byte integer, and `SEM_FAILED` is `((sem_t *)-1)`.
//! * `SEM_VALUE_MAX` is 32767 on Darwin.
//! * errno numbers are Darwin's, which are not Linux's: `EDEADLK` is 11 and
//!   `EAGAIN` is 35 (xnu's `errno.h` even carries the comment "11 was EAGAIN").
//!   Getting these backwards would silently mis-report a blocked try-wait as a
//!   deadlock, so they are pinned by test rather than by memory.
//! * Darwin's kernel creates POSIX semaphores with `SYNC_POLICY_FIFO`, so waiter
//!   wake order here is FIFO. POSIX does not require FIFO; this follows Darwin.
//!
//! One deliberate divergence, logged rather than hidden: Darwin does not
//! implement unnamed POSIX semaphores at all — `sem_init` fails with `ENOSYS` and
//! `_POSIX_SEMAPHORES` is defined as `-1` in Darwin's `unistd.h`. If this
//! emulation reproduced that, `sem_wait`/`sem_post` would have no valid input and
//! no guest that uses POSIX semaphores could run. `init` therefore succeeds and
//! records a divergence note, so the behaviour difference is visible in a run log
//! instead of being a silent capability change.
//!
//! Deliberately not implemented; see [`UNVERIFIED`] for the reason on each.

use std::collections::{BTreeMap, VecDeque};

/// Darwin `EINTR`: interrupted system call.
pub const EINTR: u32 = 4;
/// Darwin `EDEADLK`: resource deadlock avoided. 11, not Linux's 35.
pub const EDEADLK: u32 = 11;
/// Darwin `EINVAL`: invalid argument.
pub const EINVAL: u32 = 22;
/// Darwin `ENOSPC`: no space left on device (semaphore limit reached).
pub const ENOSPC: u32 = 28;
/// Darwin `EAGAIN`: resource temporarily unavailable. 35, not Linux's 11.
pub const EAGAIN: u32 = 35;
/// Darwin `ETIMEDOUT`: operation timed out.
pub const ETIMEDOUT: u32 = 60;
/// Darwin `ENOSYS`: function not implemented.
pub const ENOSYS: u32 = 78;
/// Darwin `EOVERFLOW`: value too large to be stored in the data type.
pub const EOVERFLOW: u32 = 84;

/// Darwin's `SEM_VALUE_MAX`.
pub const SEM_VALUE_MAX: u32 = 32767;
/// `sem_t` is a 32-bit int on Darwin, so a handle occupies four guest bytes.
pub const SEM_FOOTPRINT_BYTES: usize = 4;
/// xnu's `posix_sem_max`: the default cap on POSIX semaphores per system.
pub const MAX_SEMAPHORES: usize = 10_000;

/// What a blocking wait should do next.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WaitStep {
    /// The count was decremented; the caller owns the lock.
    Acquired,
    /// The count is zero and the thread is now queued FIFO behind any others.
    Blocked,
}

/// Result of a successful `sem_post`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PostReport {
    /// Threads that must be re-checked now, in FIFO order. Apple documents that
    /// "all threads which are waiting on the semaphore are awakened", so this is
    /// every queued waiter, not one.
    pub awakened: usize,
    /// The count after the increment.
    pub count: u32,
}

#[derive(Debug, Default)]
struct SemaphoreState {
    count: u32,
    waiters: VecDeque<u64>,
}

/// The guest process's POSIX semaphores, keyed by the handle stored in the
/// guest's 4-byte `sem_t`.
#[derive(Debug)]
pub struct SemTable {
    sems: BTreeMap<u32, SemaphoreState>,
    next_handle: u32,
    limit: usize,
    /// One-time notes about behaviour that differs from Darwin or that Apple's
    /// documentation leaves open, so the divergence is visible in a run log.
    notes: BTreeMap<&'static str, u64>,
}

impl Default for SemTable {
    fn default() -> Self {
        Self::new()
    }
}

impl SemTable {
    pub fn new() -> Self {
        Self::with_limit(MAX_SEMAPHORES)
    }

    /// A table with a smaller semaphore cap, for exercising the `ENOSPC` path.
    pub fn with_limit(limit: usize) -> Self {
        Self {
            sems: BTreeMap::new(),
            // Handles start at 1 so a zeroed guest `sem_t` is never valid and
            // cannot alias a live semaphore.
            next_handle: 1,
            limit,
            notes: BTreeMap::new(),
        }
    }

    /// Record `note` once and count it; returns the number of times seen.
    fn note(&mut self, note: &'static str) -> u64 {
        let count = self.notes.entry(note).or_insert(0);
        *count = count.saturating_add(1);
        *count
    }

    pub fn notes(&self) -> impl Iterator<Item = (&'static str, u64)> + '_ {
        self.notes.iter().map(|(name, count)| (*name, *count))
    }

    pub fn live(&self) -> usize {
        self.sems.len()
    }

    /// `sem_init`. `pshared` must be 0: process-shared semaphores are reported as
    /// unimplemented rather than silently treated as thread-shared.
    ///
    /// One-time note: real Darwin fails this call with `ENOSYS` because unnamed
    /// POSIX semaphores were never implemented there; see the module docs.
    pub fn init(&mut self, pshared: i32, value: u32) -> Result<u32, u32> {
        if pshared != 0 {
            return Err(ENOSYS);
        }
        if value > SEM_VALUE_MAX {
            // xnu's posix_sem rejects `value > SEM_VALUE_MAX` with EINVAL.
            return Err(EINVAL);
        }
        if self.sems.len() >= self.limit {
            return Err(ENOSPC);
        }
        let handle = self.next_handle;
        self.next_handle = self.next_handle.wrapping_add(1).max(1);
        self.sems.insert(
            handle,
            SemaphoreState {
                count: value,
                waiters: VecDeque::new(),
            },
        );
        self.note("sem_init succeeds; Darwin returns ENOSYS for unnamed semaphores");
        Ok(handle)
    }

    /// `sem_post`: increment, or fail with `EINVAL` for an unknown handle.
    pub fn post(&mut self, handle: u32) -> Result<PostReport, u32> {
        let note_overflow;
        let report = match self.sems.get_mut(&handle) {
            None => return Err(EINVAL),
            Some(state) => {
                if state.count >= SEM_VALUE_MAX {
                    // POSIX requires EOVERFLOW here; Apple's sem_post(2) page is
                    // silent, so the choice is recorded as a note.
                    note_overflow = true;
                    Err(EOVERFLOW)
                } else {
                    note_overflow = false;
                    state.count += 1;
                    Ok(PostReport {
                        awakened: state.waiters.len(),
                        count: state.count,
                    })
                }
            }
        };
        if note_overflow {
            self.note("sem_post at SEM_VALUE_MAX returns EOVERFLOW; Darwin's man page is silent");
        }
        report
    }

    /// `sem_wait`: acquire if the count is positive, else queue and block.
    pub fn wait(&mut self, handle: u32, thread: u64) -> Result<WaitStep, u32> {
        match self.sems.get_mut(&handle) {
            None => Err(EINVAL),
            Some(state) => {
                if state.count > 0 {
                    state.count -= 1;
                    Ok(WaitStep::Acquired)
                } else {
                    state.waiters.push_back(thread);
                    Ok(WaitStep::Blocked)
                }
            }
        }
    }

    /// `sem_trywait`: never blocks; a zero count is `EAGAIN` with the state
    /// unchanged, exactly as Apple documents.
    pub fn try_wait(&mut self, handle: u32) -> Result<(), u32> {
        match self.sems.get_mut(&handle) {
            None => Err(EINVAL),
            Some(state) if state.count == 0 => Err(EAGAIN),
            Some(state) => {
                state.count -= 1;
                Ok(())
            }
        }
    }

    /// `sem_timedwait`: acquire, block, or fail with `ETIMEDOUT` once the absolute
    /// deadline has been reached. A timed-out waiter is removed, so a later post
    /// cannot wake a thread that has already returned.
    pub fn timed_wait(
        &mut self,
        handle: u32,
        thread: u64,
        deadline_ns: u64,
        now_ns: u64,
    ) -> Result<WaitStep, u32> {
        // Acquire without queueing first: a wait that can succeed immediately
        // must not leave a stale queue entry behind.
        match self.sems.get_mut(&handle) {
            None => return Err(EINVAL),
            Some(state) if state.count > 0 => {
                state.count -= 1;
                return Ok(WaitStep::Acquired);
            }
            Some(_) => {}
        }
        // POSIX requires an already-expired timeout not to block at all, so the
        // timeout is decided before the thread is queued. Queueing first and
        // dequeuing afterwards double-queues a thread that polls the semaphore.
        if now_ns >= deadline_ns {
            // This thread may already hold a queue entry from the earlier
            // blocking call this timeout is ending; that entry must go, or a
            // later post would wake a thread that already returned.
            if let Some(state) = self.sems.get_mut(&handle) {
                state.waiters.retain(|queued| *queued != thread);
            }
            return Err(ETIMEDOUT);
        }
        if let Some(state) = self.sems.get_mut(&handle) {
            if !state.waiters.contains(&thread) {
                state.waiters.push_back(thread);
            }
        }
        Ok(WaitStep::Blocked)
    }

    /// Signal interruption of a blocked `sem_wait`: the call returns `EINTR` and
    /// the semaphore state is unchanged, which means the waiter must be dequeued.
    pub fn interrupt_wait(&mut self, handle: u32, thread: u64) -> Result<(), u32> {
        match self.sems.get_mut(&handle) {
            None => Err(EINVAL),
            Some(state) => {
                // Drop every queue entry for the interrupted thread: leaving a
                // stale one would let a later post wake a thread that has already
                // returned EINTR.
                state.waiters.retain(|queued| *queued != thread);
                Err(EINTR)
            }
        }
    }

    /// After a post, hand the lock to waiting threads in FIFO order while the
    /// count allows. This is the re-check half of Apple's "all threads which are
    /// waiting on the semaphore are awakened": awakened threads that find a zero
    /// count simply block again, which is why counting semantics survive a
    /// wake-all.
    pub fn drain_acquired(&mut self, handle: u32) -> Vec<u64> {
        let mut acquired = Vec::new();
        if let Some(state) = self.sems.get_mut(&handle) {
            while state.count > 0 {
                match state.waiters.pop_front() {
                    Some(thread) => {
                        state.count -= 1;
                        acquired.push(thread);
                    }
                    None => break,
                }
            }
        }
        acquired
    }

    /// Current count, or `None` for an unknown handle.
    pub fn value(&self, handle: u32) -> Option<u32> {
        self.sems.get(&handle).map(|state| state.count)
    }

    pub fn waiters(&self, handle: u32) -> Option<usize> {
        self.sems.get(&handle).map(|state| state.waiters.len())
    }

    /// `sem_destroy` for a semaphore with no waiters. A semaphore that threads are
    /// blocked on is refused with `EINVAL` rather than being torn out from under
    /// them; POSIX leaves that case undefined, so refusing is the safe reading.
    pub fn destroy(&mut self, handle: u32) -> Result<(), u32> {
        match self.sems.get(&handle) {
            None => Err(EINVAL),
            Some(state) if !state.waiters.is_empty() => Err(EINVAL),
            Some(_) => {
                self.sems.remove(&handle);
                Ok(())
            }
        }
    }
}

/// Encode a handle into the guest's 4-byte `sem_t`.
pub fn encode_handle(handle: u32) -> [u8; SEM_FOOTPRINT_BYTES] {
    handle.to_le_bytes()
}

/// Decode a guest `sem_t`. `None` means the bytes cannot be a handle this
/// emulation ever issued, which the caller must report as `EINVAL`.
pub fn decode_handle(bytes: [u8; SEM_FOOTPRINT_BYTES]) -> Option<u32> {
    let handle = u32::from_le_bytes(bytes);
    // 0 is a zeroed sem_t and 0xffff_ffff is Darwin's SEM_FAILED sentinel.
    if handle == 0 || handle == u32::MAX {
        None
    } else {
        Some(handle)
    }
}

/// Adjacent or documented-but-unspecified semaphore behaviour that this module
/// does not implement, each with the reason it stays on the allowlist.
pub const UNVERIFIED: &[(&str, &str)] = &[
    (
        "sem_getvalue",
        "POSIX permits two different results when threads are blocked (0, or a \
         negative count of waiters) and no Apple documentation was found pinning \
         which one Darwin returns, so implementing either would encode a guess",
    ),
    (
        "EDEADLK detection in sem_wait",
        "deciding that a wait can never be satisfied needs knowledge of every other \
         runnable guest thread, which lives in the scheduler rather than here; a \
         local guess would report deadlock where another thread could still post",
    ),
    (
        "sem_timedwait clock selection",
        "the deadline is taken as an absolute monotonic nanosecond value from the \
         caller; mapping CLOCK_REALTIME versus CLOCK_MONOTONIC timespecs to that is \
         the syscall layer's job and is not exercised here",
    ),
    (
        "process-shared semaphores (pshared != 0)",
        "no shared-memory mapping between guest processes is modelled, so init \
         reports ENOSYS for them instead of pretending they are thread-shared",
    ),
];

pub fn is_unverified(name: &str) -> bool {
    UNVERIFIED.iter().any(|(entry, _)| *entry == name)
}

/// Log line for an allowlisted semaphore gap.
pub fn unverified_log_line(name: &str) -> String {
    match UNVERIFIED.iter().find(|(entry, _)| *entry == name) {
        Some((entry, why)) => format!("[sem:unsupported] {entry}: {why}"),
        None => format!(
            "[sem:unsupported] {name}: not on the semaphore allowlist; no reason \
             recorded, so treat as unimplemented"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table_with(count: u32) -> (SemTable, u32) {
        let mut table = SemTable::new();
        let handle = table.init(0, count).expect("init");
        (table, handle)
    }

    #[test]
    fn wait_on_a_positive_count_decrements_and_returns_zero() {
        let (mut table, handle) = table_with(2);
        assert_eq!(table.wait(handle, 1), Ok(WaitStep::Acquired));
        assert_eq!(table.value(handle), Some(1));
        assert_eq!(table.wait(handle, 1), Ok(WaitStep::Acquired));
        assert_eq!(table.value(handle), Some(0));
        assert_eq!(table.wait(handle, 1), Ok(WaitStep::Blocked));
        assert_eq!(table.value(handle), Some(0), "a blocked wait changes nothing");
    }

    #[test]
    fn post_increments_and_reports_every_awakened_waiter() {
        let (mut table, handle) = table_with(0);
        table.wait(handle, 7).expect("wait");
        table.wait(handle, 8).expect("wait");
        let report = table.post(handle).expect("post");
        assert_eq!(report.count, 1);
        // Apple: "all threads which are waiting on the semaphore are awakened".
        assert_eq!(report.awakened, 2);
        // Re-checking in FIFO order hands the single unit to the first waiter,
        // and the second blocks again: counting semantics survive wake-all.
        assert_eq!(table.drain_acquired(handle), vec![7]);
        assert_eq!(table.value(handle), Some(0));
        assert_eq!(table.waiters(handle), Some(1));
    }

    #[test]
    fn try_wait_on_zero_is_eagain_with_state_unchanged() {
        let (mut table, handle) = table_with(0);
        assert_eq!(table.try_wait(handle), Err(EAGAIN));
        assert_eq!(EAGAIN, 35, "Darwin's EAGAIN, not Linux's 11");
        assert_eq!(table.value(handle), Some(0));
        assert_eq!(table.waiters(handle), Some(0), "trywait never queues");
        table.post(handle).expect("post");
        assert_eq!(table.try_wait(handle), Ok(()));
        assert_eq!(table.value(handle), Some(0));
    }

    #[test]
    fn interrupted_wait_returns_eintr_and_unchanged_state() {
        let (mut table, handle) = table_with(0);
        assert_eq!(table.wait(handle, 3), Ok(WaitStep::Blocked));
        assert_eq!(table.interrupt_wait(handle, 3), Err(EINTR));
        assert_eq!(table.waiters(handle), Some(0), "an interrupted waiter is dequeued");
        assert_eq!(table.value(handle), Some(0));
        // A later post must not resurrect the interrupted thread.
        table.post(handle).expect("post");
        assert!(table.drain_acquired(handle).is_empty());
    }

    #[test]
    fn timed_wait_times_out_and_removes_only_that_waiter() {
        let (mut table, handle) = table_with(0);
        assert_eq!(table.timed_wait(handle, 1, 1_000, 500), Ok(WaitStep::Blocked));
        assert_eq!(table.timed_wait(handle, 2, 1_000, 500), Ok(WaitStep::Blocked));
        assert_eq!(
            table.timed_wait(handle, 1, 1_000, 600),
            Ok(WaitStep::Blocked),
            "re-entering must not queue the same thread twice"
        );
        assert_eq!(table.waiters(handle), Some(2));
        assert_eq!(table.timed_wait(handle, 1, 1_000, 1_000), Err(ETIMEDOUT));
        assert_eq!(table.waiters(handle), Some(1), "only thread 1 timed out");
        // An expired deadline must not block or queue, even on a free semaphore.
        table.post(handle).expect("post");
        assert_eq!(table.drain_acquired(handle), vec![2]);
        assert_eq!(table.timed_wait(handle, 3, 10, 10), Err(ETIMEDOUT));
        assert_eq!(table.waiters(handle), Some(0), "an expired wait never queues");
        // The post that served the remaining waiter left the count at zero.
        assert_eq!(table.value(handle), Some(0));
        assert!(table.drain_acquired(handle).is_empty());
    }

    #[test]
    fn invalid_handles_are_einval_for_wait_post_and_trywait() {
        let mut table = SemTable::new();
        assert_eq!(table.wait(999, 1), Err(EINVAL));
        assert_eq!(table.post(999), Err(EINVAL));
        assert_eq!(table.try_wait(999), Err(EINVAL));
        assert_eq!(table.interrupt_wait(999, 1), Err(EINVAL));
        assert_eq!(table.destroy(999), Err(EINVAL));
        assert_eq!(EINVAL, 22);
    }

    #[test]
    fn guest_sem_t_footprint_is_four_bytes_and_rejects_sentinels() {
        assert_eq!(SEM_FOOTPRINT_BYTES, 4, "Darwin typedefs sem_t as int");
        let handle = 42u32;
        assert_eq!(decode_handle(encode_handle(handle)), Some(handle));
        assert_eq!(decode_handle([0, 0, 0, 0]), None, "a zeroed sem_t is not valid");
        assert_eq!(
            decode_handle(u32::MAX.to_le_bytes()),
            None,
            "SEM_FAILED must be rejected"
        );
    }

    #[test]
    fn init_rejects_values_above_sem_value_max_and_honours_the_limit() {
        let mut table = SemTable::with_limit(2);
        assert_eq!(table.init(0, SEM_VALUE_MAX), Ok(1));
        assert_eq!(table.init(0, SEM_VALUE_MAX + 1), Err(EINVAL));
        assert_eq!(table.init(1, 0), Err(ENOSYS), "process-shared is refused");
        assert_eq!(table.init(0, 0), Ok(2));
        assert_eq!(table.init(0, 0), Err(ENOSPC), "xnu caps POSIX semaphores");
        assert_eq!(SEM_VALUE_MAX, 32767);
    }

    #[test]
    fn post_at_the_maximum_reports_overflow_without_changing_the_count() {
        let mut table = SemTable::new();
        let handle = table.init(0, SEM_VALUE_MAX).expect("init");
        assert_eq!(table.post(handle), Err(EOVERFLOW));
        assert_eq!(table.value(handle), Some(SEM_VALUE_MAX), "count is unchanged");
        assert!(
            table
                .notes()
                .any(|(note, _)| note.contains("Darwin's man page is silent")),
            "the silent-documentation choice must be logged"
        );
    }

    #[test]
    fn waiters_are_served_in_fifo_order() {
        let (mut table, handle) = table_with(0);
        for thread in [10u64, 11, 12] {
            assert_eq!(table.wait(handle, thread), Ok(WaitStep::Blocked));
        }
        table.post(handle).expect("post");
        assert_eq!(table.drain_acquired(handle), vec![10], "FIFO, per SYNC_POLICY_FIFO");
        table.post(handle).expect("post");
        assert_eq!(table.drain_acquired(handle), vec![11]);
        assert_eq!(table.waiters(handle), Some(1), "thread 12 still waits");
        table.post(handle).expect("post");
        assert_eq!(table.drain_acquired(handle), vec![12]);
        assert_eq!(table.waiters(handle), Some(0));
    }

    #[test]
    fn count_never_exceeds_sem_value_max_under_repeated_posts() {
        let (mut table, handle) = table_with(SEM_VALUE_MAX - 1);
        assert_eq!(table.post(handle).expect("post").count, SEM_VALUE_MAX);
        assert_eq!(table.post(handle), Err(EOVERFLOW));
        assert_eq!(table.value(handle), Some(SEM_VALUE_MAX));
    }

    #[test]
    fn destroy_refuses_a_semaphore_with_blocked_waiters() {
        let (mut table, handle) = table_with(0);
        table.wait(handle, 5).expect("wait");
        assert_eq!(table.destroy(handle), Err(EINVAL));
        assert_eq!(table.live(), 1, "refused destroy leaves it alive");
        assert_eq!(table.interrupt_wait(handle, 5), Err(EINTR));
        assert_eq!(table.destroy(handle), Ok(()));
        assert_eq!(table.live(), 0);
        assert_eq!(table.post(handle), Err(EINVAL), "destroyed handle is invalid");
    }

    #[test]
    fn the_darwin_divergence_is_logged_once_per_reason() {
        let mut table = SemTable::new();
        table.init(0, 0).expect("init");
        table.init(0, 0).expect("init");
        let notes: Vec<(&str, u64)> = table.notes().collect();
        assert_eq!(notes.len(), 1, "one distinct reason, not one line per call");
        assert!(notes[0].0.contains("Darwin returns ENOSYS"), "{}", notes[0].0);
        assert_eq!(notes[0].1, 2, "both calls counted");
    }

    #[test]
    fn allowlisted_gaps_carry_reasons() {
        assert!(UNVERIFIED.len() >= 4);
        for (name, why) in UNVERIFIED.iter() {
            assert!(why.len() > 40, "{name} needs a real reason");
        }
        assert!(is_unverified("sem_getvalue"));
        assert!(!is_unverified("sem_post"));
        let line = unverified_log_line("sem_getvalue");
        assert!(line.starts_with("[sem:unsupported] sem_getvalue: "), "{line}");
        assert!(unverified_log_line("sem_post").contains("treat as unimplemented"));
    }
}
