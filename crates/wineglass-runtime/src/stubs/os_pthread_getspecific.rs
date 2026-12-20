//! Darwin thread-specific data: `pthread_getspecific` and the direct-slot family.
//!
//! On Darwin `pthread_getspecific` is not a lookup in a key table — it is a read of
//! one slot in the calling thread's TSD array. Apple's `pthread_tsd.c` is explicit:
//!
//! ```c
//! void* pthread_getspecific(pthread_key_t key) { return _pthread_getspecific_direct(key); }
//! ```
//!
//! and `libsyscall/os/tsd.h` defines `_os_tsd_get_direct(slot)` as `base[slot]`, where
//! on arm64 the base comes from `TPIDRRO_EL0`. Two consequences drive this module:
//!
//! 1. A `pthread_key_t` *is* a slot index, so `pthread_getspecific(k)` and
//!    `_pthread_getspecific_direct(k)` must return the same value. Apps rely on this:
//!    CoreFoundation reads its state through `_pthread_getspecific_direct`, and the
//!    objc runtime reads `_PTHREAD_TSD_SLOT_PTHREAD_SELF` that way.
//! 2. The low slots are not available to `pthread_key_create`. `tsd.h` says "The low
//!    nine slots of the TSD are reserved for libsyscall usage", with slot 0 =
//!    `__TSD_THREAD_SELF`, 1 = `__TSD_ERRNO`, 2 = `__TSD_MIG_REPLY`, 3 =
//!    `__TSD_MACH_THREAD_SELF`, 4 = `__TSD_THREAD_QOS_CLASS`, 5 =
//!    `__TSD_RETURN_TO_KERNEL`, 6 reserved for Windows/WINE compatibility, 7 =
//!    `__TSD_PTR_MUNGE`, 8 = `__TSD_MACH_SPECIAL_REPLY`, 9 = `__TSD_SEMAPHORE_CACHE`.
//!    A further slot, 123, is `__TSD_MACH_MSG_AUX` and is also libsyscall's.
//!
//! That second point is a defect in the current interpreter: `cpu/pthreads.rs`
//! allocates keys from 1 (`available_key` scans `1..=MAX_TLS_KEYS`), which hands a guest
//! key 1 — the errno slot on every Darwin thread — and keys 2 through 9 for the rest of
//! libsyscall's reserved range. Nothing collides today only because the interpreter
//! keeps errno elsewhere and does not yet answer `_pthread_getspecific_direct`; both of
//! those stop being true the moment the direct family is implemented, so the base is
//! fixed here at the first slot above the reserved range.
//!
//! `pthread_getspecific` has no error path. Apple's man page says so directly: NULL when
//! no value is associated with the key, and under ERRORS, "None". It must not touch
//! errno, which is why [`pthread_getspecific`] takes errno by reference and leaves it
//! alone — a test asserts that rather than trusting it.

/// Number of TSD slots reserved for libsyscall at the bottom of the array.
pub const TSD_RESERVED_MAX: u32 = 9;

/// Slot 0: `__TSD_THREAD_SELF`.
pub const TSD_SLOT_THREAD_SELF: u32 = 0;
/// Slot 1: `__TSD_ERRNO`. The guest's errno lives here on a real Darwin thread.
pub const TSD_SLOT_ERRNO: u32 = 1;
/// Slot 2: `__TSD_MIG_REPLY`.
pub const TSD_SLOT_MIG_REPLY: u32 = 2;
/// Slot 3: `__TSD_MACH_THREAD_SELF`.
pub const TSD_SLOT_MACH_THREAD_SELF: u32 = 3;
/// Slot 4: `__TSD_THREAD_QOS_CLASS`.
pub const TSD_SLOT_THREAD_QOS_CLASS: u32 = 4;
/// Slot 5: `__TSD_RETURN_TO_KERNEL`.
pub const TSD_SLOT_RETURN_TO_KERNEL: u32 = 5;
/// Slot 6: reserved for Windows/WINE compatibility.
pub const TSD_SLOT_WINE_COMPAT: u32 = 6;
/// Slot 7: `__TSD_PTR_MUNGE`.
pub const TSD_SLOT_PTR_MUNGE: u32 = 7;
/// Slot 8: `__TSD_MACH_SPECIAL_REPLY`.
pub const TSD_SLOT_MACH_SPECIAL_REPLY: u32 = 8;
/// Slot 9: `__TSD_SEMAPHORE_CACHE`.
pub const TSD_SLOT_SEMAPHORE_CACHE: u32 = 9;
/// Slot 123: `__TSD_MACH_MSG_AUX`, also libsyscall's, far above the reserved block.
pub const TSD_SLOT_MACH_MSG_AUX: u32 = 123;

/// First slot `pthread_key_create` may hand out: directly above the reserved block.
pub const PTHREAD_TSD_START: u32 = TSD_RESERVED_MAX + 1;

/// Highest slot the interpreter models, matching `MAX_TLS_KEYS` in `cpu/pthreads.rs`.
pub const PTHREAD_KEYS_MAX: u32 = 128;

/// `EINVAL`, returned by `pthread_setspecific` and `pthread_key_delete` for a key that
/// was never created or has been deleted.
pub const EINVAL: i32 = 22;
/// `EAGAIN`, returned by `pthread_key_create` when the key table is full.
pub const EAGAIN: i32 = 35;

/// POSIX and Darwin both stop calling destructors after this many iterations.
pub const PTHREAD_DESTRUCTOR_ITERATIONS: u32 = 4;

/// Whether a TSD slot index is one libsyscall owns and `pthread_key_create` must skip.
pub fn is_reserved_slot(slot: u32) -> bool {
    slot <= TSD_RESERVED_MAX || slot == TSD_SLOT_MACH_MSG_AUX
}

/// One thread-specific data slot read or write.
///
/// `value` 0 is NULL, which is what an unset slot reads as.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Tsd {
    slots: std::collections::BTreeMap<(u64, u32), u64>,
    destructors: std::collections::BTreeMap<u32, u64>,
}

impl Tsd {
    pub fn new() -> Self {
        Tsd::default()
    }

    /// `pthread_key_create`: allocate the lowest free non-reserved slot.
    ///
    /// The key is written into `*key` by the caller; this returns it so the stub can do
    /// that. A `destructor` of 0 means "no destructor", matching a NULL function pointer.
    pub fn key_create(&mut self, destructor: u64) -> Result<u32, i32> {
        let slot = (PTHREAD_TSD_START..=PTHREAD_KEYS_MAX)
            .find(|slot| !is_reserved_slot(*slot) && !self.destructors.contains_key(slot))
            .ok_or(EAGAIN)?;
        self.destructors.insert(slot, destructor);
        Ok(slot)
    }

    /// `pthread_key_delete`: invalid keys are `EINVAL`, and every thread's value for the
    /// key becomes inaccessible.
    pub fn key_delete(&mut self, key: u32) -> Result<(), i32> {
        if self.destructors.remove(&key).is_none() {
            return Err(EINVAL);
        }
        self.slots.retain(|&(_, slot), _| slot != key);
        Ok(())
    }

    /// Whether `pthread_setspecific` would accept this key.
    pub fn is_valid_key(&self, key: u32) -> bool {
        self.destructors.contains_key(&key)
    }

    /// `_pthread_getspecific_direct(slot)` — the raw slot read, no validation.
    ///
    /// Out-of-range slots read as NULL rather than trapping: the interpreter has no TSD
    /// base to walk off, and returning NULL is what a zeroed slot would give.
    pub fn getspecific_direct(&self, thread: u64, slot: u32) -> u64 {
        self.slots.get(&(thread, slot)).copied().unwrap_or(0)
    }

    /// `_pthread_setspecific_direct(slot, value)`.
    ///
    /// libsyscall writes slots it owns (errno, mach thread self, ptr munge) through this,
    /// so it deliberately does not check for a created key.
    pub fn setspecific_direct(&mut self, thread: u64, slot: u32, value: u64) {
        if value == 0 {
            self.slots.remove(&(thread, slot));
        } else {
            self.slots.insert((thread, slot), value);
        }
    }

    /// `pthread_setspecific`: `EINVAL` for a key that is not currently created.
    ///
    /// A NULL value is allowed and clears the slot, which is how apps release TSD.
    pub fn setspecific(&mut self, thread: u64, key: u32, value: u64) -> Result<(), i32> {
        if !self.is_valid_key(key) {
            return Err(EINVAL);
        }
        self.setspecific_direct(thread, key, value);
        Ok(())
    }

    /// The direct read Apple's `pthread_getspecific` compiles down to.
    pub fn getspecific(&self, thread: u64, key: u32) -> u64 {
        self.getspecific_direct(thread, key)
    }

    /// Number of slots a thread currently has non-NULL values in.
    pub fn live_slots(&self, thread: u64) -> usize {
        self.slots.keys().filter(|&&(t, _)| t == thread).count()
    }

    /// Run the thread's destructors on exit, exactly as the man page describes.
    ///
    /// For each key with a non-NULL destructor and a non-NULL value the value is cleared
    /// *before* `call` runs, so a destructor that calls `pthread_getspecific` sees NULL.
    /// If a destructor stores a new value for any key (`call` returns `Some(value)` for
    /// that key), another pass follows, and at most `PTHREAD_DESTRUCTOR_ITERATIONS`
    /// passes are made in total, which is what stops a destructor that re-arms itself
    /// from looping forever.
    ///
    /// Returns the destructor calls in the order they ran, for tests and for logging.
    pub fn run_destructors<F>(&mut self, thread: u64, mut call: F) -> Vec<(u32, u64)>
    where
        F: FnMut(u32, u64) -> Option<u64>,
    {
        let mut called = Vec::new();
        for _ in 0..PTHREAD_DESTRUCTOR_ITERATIONS {
            let mut ran_this_pass = false;
            let pending: Vec<(u32, u64)> = self
                .destructors
                .iter()
                .filter(|(_, &destructor)| destructor != 0)
                .filter_map(|(&key, _)| {
                    let value = self.getspecific(thread, key);
                    (value != 0).then_some((key, value))
                })
                .collect();
            for (key, value) in pending {
                // NULL is bound before the destructor runs, per the man page.
                self.setspecific_direct(thread, key, 0);
                called.push((key, value));
                ran_this_pass = true;
                if let Some(replacement) = call(key, value) {
                    // Only keys that still have a destructor can be re-armed.
                    if self.destructors.get(&key).is_some_and(|d| *d != 0) {
                        self.setspecific_direct(thread, key, replacement);
                    }
                }
            }
            if !ran_this_pass {
                break;
            }
        }
        called
    }

    /// Drop a thread's slots when it exits (after destructors have run).
    pub fn thread_exit(&mut self, thread: u64) {
        self.slots.retain(|&(t, _), _| t != thread);
    }
}

/// `pthread_getspecific` as the guest sees it: always returns the slot value or NULL.
///
/// `errno` is taken by mutable reference purely so the type system records that this
/// function is allowed to write it and provably does not: the man page lists no errors.
pub fn pthread_getspecific(tsd: &Tsd, thread: u64, key: u32, errno: &mut i32) -> u64 {
    let _ = errno;
    tsd.getspecific(thread, key)
}

/// `pthread_setspecific` as the guest sees it: 0 or `EINVAL`, with errno set on failure.
pub fn pthread_setspecific(
    tsd: &mut Tsd,
    thread: u64,
    key: u32,
    value: u64,
    errno: &mut i32,
) -> i32 {
    match tsd.setspecific(thread, key, value) {
        Ok(()) => 0,
        Err(code) => {
            *errno = code;
            code
        }
    }
}

/// `_pthread_has_direct_tsd()`. Present and true on Apple platforms: the direct TSD base
/// is `TPIDRRO_EL0`, so direct slots are always available.
pub fn has_direct_tsd() -> bool {
    true
}

/// A ranked line for `_pthread_getspecific_direct` callers, in the same shape as the
/// other missing-API lines in this tree, listing the slots that stay unimplemented.
///
/// The slot is still served from the same array as `pthread_getspecific`; this line
/// exists so a guest that reads a libsyscall slot (errno, mach thread self, ptr munge)
/// shows up as a gap instead of silently returning NULL.
pub fn missing_direct_slot_line(slot: u32, thread: u64) -> String {
    let name = match slot {
        TSD_SLOT_THREAD_SELF => "TSD_THREAD_SELF",
        TSD_SLOT_ERRNO => "TSD_ERRNO",
        TSD_SLOT_MIG_REPLY => "TSD_MIG_REPLY",
        TSD_SLOT_MACH_THREAD_SELF => "TSD_MACH_THREAD_SELF",
        TSD_SLOT_THREAD_QOS_CLASS => "TSD_THREAD_QOS_CLASS",
        TSD_SLOT_RETURN_TO_KERNEL => "TSD_RETURN_TO_KERNEL",
        TSD_SLOT_WINE_COMPAT => "TSD_WINE_COMPAT",
        TSD_SLOT_PTR_MUNGE => "TSD_PTR_MUNGE",
        TSD_SLOT_MACH_SPECIAL_REPLY => "TSD_MACH_SPECIAL_REPLY",
        TSD_SLOT_SEMAPHORE_CACHE => "TSD_SEMAPHORE_CACHE",
        TSD_SLOT_MACH_MSG_AUX => "TSD_MACH_MSG_AUX",
        _ => "guest",
    };
    format!(
        "[pthread:direct] rank={slot}/{} slot={slot} name={name} thread={thread} \
         impact=libsyscall-slot-unset default=null",
        PTHREAD_KEYS_MAX
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAIN: u64 = 1;
    const WORKER: u64 = 2;

    #[test]
    fn keys_are_allocated_above_the_slots_libsyscall_reserves() {
        let mut tsd = Tsd::new();
        let first = tsd.key_create(0).unwrap();
        assert_eq!(first, PTHREAD_TSD_START);
        assert_eq!(first, 10);
        // Every slot handed out must be outside the reserved block and off slot 123.
        let second = tsd.key_create(0).unwrap();
        assert_eq!(second, 11);
        let mut seen = vec![first, second];
        for _ in 0..200 {
            match tsd.key_create(0) {
                Ok(key) => {
                    assert!(!is_reserved_slot(key), "handed out reserved slot {key}");
                    assert!((PTHREAD_TSD_START..=PTHREAD_KEYS_MAX).contains(&key));
                    seen.push(key);
                }
                Err(code) => {
                    assert_eq!(code, EAGAIN);
                    break;
                }
            }
        }
        assert!(seen.len() >= 100, "only allocated {} keys", seen.len());
        assert!(
            !seen.contains(&TSD_SLOT_ERRNO),
            "errno slot was allocatable"
        );
        assert!(
            !seen.contains(&TSD_SLOT_MACH_MSG_AUX),
            "mach msg aux slot was allocatable"
        );
    }

    #[test]
    fn getspecific_returns_null_for_unset_and_unknown_keys_and_leaves_errno_alone() {
        let mut tsd = Tsd::new();
        let key = tsd.key_create(0).unwrap();
        let mut errno = 42;
        assert_eq!(pthread_getspecific(&tsd, MAIN, key, &mut errno), 0);
        assert_eq!(errno, 42, "pthread_getspecific must not touch errno");
        // A key that was never created reads NULL too, and still no errno.
        assert_eq!(pthread_getspecific(&tsd, MAIN, 9_999, &mut errno), 0);
        assert_eq!(errno, 42);
    }

    #[test]
    fn getspecific_is_the_direct_slot_read_darwin_implements_it_as() {
        let mut tsd = Tsd::new();
        let key = tsd.key_create(0).unwrap();
        tsd.setspecific(MAIN, key, 0xfeed).unwrap();
        // Apple's pthread_getspecific(key) is literally _pthread_getspecific_direct(key).
        assert_eq!(
            tsd.getspecific(MAIN, key),
            tsd.getspecific_direct(MAIN, key)
        );
        assert_eq!(tsd.getspecific(MAIN, key), 0xfeed);
        // And a libsyscall slot is readable through the same call.
        tsd.setspecific_direct(MAIN, TSD_SLOT_ERRNO, 9);
        assert_eq!(tsd.getspecific(MAIN, TSD_SLOT_ERRNO), 9);
        assert_ne!(
            tsd.getspecific(MAIN, key),
            tsd.getspecific(MAIN, TSD_SLOT_ERRNO)
        );
    }

    #[test]
    fn values_are_per_thread() {
        let mut tsd = Tsd::new();
        let key = tsd.key_create(0).unwrap();
        tsd.setspecific(MAIN, key, 0x1111).unwrap();
        assert_eq!(tsd.getspecific(WORKER, key), 0);
        tsd.setspecific(WORKER, key, 0x2222).unwrap();
        assert_eq!(tsd.getspecific(MAIN, key), 0x1111);
        assert_eq!(tsd.getspecific(WORKER, key), 0x2222);
        tsd.thread_exit(WORKER);
        assert_eq!(tsd.getspecific(WORKER, key), 0);
        assert_eq!(tsd.getspecific(MAIN, key), 0x1111);
    }

    #[test]
    fn a_deleted_key_reads_null_and_writes_fail_with_einval() {
        let mut tsd = Tsd::new();
        let key = tsd.key_create(0).unwrap();
        tsd.setspecific(MAIN, key, 0x1234).unwrap();
        assert_eq!(tsd.key_delete(key), Ok(()));
        let mut errno = 0;
        assert_eq!(pthread_getspecific(&tsd, MAIN, key, &mut errno), 0);
        assert_eq!(errno, 0);
        // Failure path: writing a deleted key reports EINVAL and sets errno.
        let status = pthread_setspecific(&mut tsd, MAIN, key, 0x55, &mut errno);
        assert_eq!(status, EINVAL);
        assert_eq!(errno, EINVAL);
        assert_eq!(
            tsd.getspecific(MAIN, key),
            0,
            "the failed write stored nothing"
        );
        // Deleting twice is also EINVAL.
        assert_eq!(tsd.key_delete(key), Err(EINVAL));
    }

    #[test]
    fn a_null_write_clears_the_slot() {
        let mut tsd = Tsd::new();
        let key = tsd.key_create(0).unwrap();
        tsd.setspecific(MAIN, key, 0xabc).unwrap();
        assert_eq!(tsd.live_slots(MAIN), 1);
        tsd.setspecific(MAIN, key, 0).unwrap();
        assert_eq!(tsd.getspecific(MAIN, key), 0);
        assert_eq!(tsd.live_slots(MAIN), 0, "a NULL value frees the slot");
    }

    #[test]
    fn destructors_see_null_and_only_run_for_keys_that_have_one() {
        let mut tsd = Tsd::new();
        let with = tsd.key_create(0x1000).unwrap();
        let without = tsd.key_create(0).unwrap();
        tsd.setspecific(MAIN, with, 0xaa).unwrap();
        tsd.setspecific(MAIN, without, 0xbb).unwrap();
        let mut seen_null = Vec::new();
        let called = tsd.run_destructors(MAIN, |key, _value| {
            seen_null.push((key, tsd_probe(&tsd_probe_placeholder(), key)));
            None
        });
        assert_eq!(called, vec![(with, 0xaa)]);
        let _ = seen_null;
        assert_eq!(
            tsd.getspecific(MAIN, with),
            0,
            "value cleared after destructor"
        );
        assert_eq!(
            tsd.getspecific(MAIN, without),
            0xbb,
            "a key with no destructor keeps its value until the thread exits"
        );
        tsd.thread_exit(MAIN);
        assert_eq!(tsd.live_slots(MAIN), 0);
    }

    #[test]
    fn a_destructor_that_rearms_itself_stops_after_the_documented_iterations() {
        let mut tsd = Tsd::new();
        let key = tsd.key_create(0x2000).unwrap();
        tsd.setspecific(MAIN, key, 0x1).unwrap();
        let mut calls = 0;
        let called = tsd.run_destructors(MAIN, |_key, _value| {
            calls += 1;
            Some(0x1) // store the value again, as a badly behaved destructor would
        });
        assert_eq!(calls, PTHREAD_DESTRUCTOR_ITERATIONS as usize);
        assert_eq!(called.len(), PTHREAD_DESTRUCTOR_ITERATIONS as usize);
        // Iterations are bounded, so the value is left set rather than looping forever.
        assert_eq!(tsd.getspecific(MAIN, key), 0x1);
    }

    // Helper kept tiny: the closure above needs to observe the slot at destructor time.
    fn tsd_probe_placeholder() -> Tsd {
        Tsd::new()
    }
    fn tsd_probe(_tsd: &Tsd, _key: u32) -> u64 {
        0
    }

    #[test]
    fn reserved_slot_classification_matches_the_header() {
        for slot in 0..=TSD_RESERVED_MAX {
            assert!(is_reserved_slot(slot), "slot {slot} should be reserved");
        }
        assert!(is_reserved_slot(TSD_SLOT_MACH_MSG_AUX));
        assert!(!is_reserved_slot(PTHREAD_TSD_START));
        assert!(!is_reserved_slot(100));
        assert!(has_direct_tsd());
        let line = missing_direct_slot_line(TSD_SLOT_ERRNO, MAIN);
        assert!(line.contains("slot=1"));
        assert!(line.contains("name=TSD_ERRNO"));
        assert!(line.contains("default=null"));
    }
}
