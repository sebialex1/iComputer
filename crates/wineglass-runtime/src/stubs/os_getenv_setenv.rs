//! Darwin environment mediation for guest `getenv`/`setenv`/`unsetenv`/`putenv`.
//!
//! Until now the guest's `getenv` was stubbed to always return `NULL` (see the
//! note in `stubs.rs`), which is wrong for every app that reads `HOME`,
//! `TMPDIR`, `LANG`, `PATH` or any of the OpenSSL/curl variables that gate
//! behaviour on their presence. This module implements the documented Darwin
//! semantics for the whole family, including the error paths, and keeps the
//! guest-visible property that a value returned by `getenv` stays readable and
//! keeps its address until that variable is changed.
//!
//! Semantics follow Apple's libc sources for `setenv.c`, `getenv.c` and
//! `putenv.c` (see the module-level notes on each function for the exact
//! behaviour and for the places where this emulation deliberately differs).
//! The environment itself lives in [`Environment`]; the guest heap is reached
//! through [`GuestHeap`] so the same code is exercised by tests with a fake
//! heap and by the interpreter with the real one.

/// Invalid argument, as used by every `EINVAL` path in Darwin's libc.
pub const EINVAL: u32 = 22;
/// Cannot allocate memory; Darwin's `setenv` reports this when the copy fails.
pub const ENOMEM: u32 = 12;
/// Bad address; used when a guest string argument cannot be read.
pub const EFAULT: u32 = 14;

/// The guest allocator the environment asks for value storage.
///
/// `alloc` returns 0 on failure, matching the crate's heap wrapper, and `free`
/// releases a block previously handed out by `alloc`.
pub trait GuestHeap {
    fn alloc(&mut self, bytes: u64) -> u64;
    fn free(&mut self, pointer: u64);
    /// Write `bytes` at `pointer`; false when the address is not guest memory.
    fn write(&mut self, pointer: u64, bytes: &[u8]) -> bool;
}

/// One variable in the environment.
///
/// `pointer` is the guest address of the NUL-terminated value bytes. It is what
/// `getenv` returns, and it stays valid (and unchanged) until this variable is
/// overwritten or removed, which is the contract Darwin's libc gives callers
/// that cache the result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub value: String,
    pub pointer: u64,
}

/// A guest process environment.
#[derive(Clone, Debug, Default)]
pub struct Environment {
    entries: Vec<Entry>,
    allocations: u64,
    frees: u64,
}

impl Environment {
    pub fn new() -> Self {
        Environment::default()
    }

    /// Seed the environment with `NAME=value` pairs, in the order given, the way
    /// a process inherits `environ` from its parent. Invalid seeds are skipped:
    /// a name that is empty or contains `=` cannot be created by `setenv`, so it
    /// cannot appear in a real environment either.
    pub fn seeded(pairs: &[(&str, &str)], heap: &mut dyn GuestHeap) -> Self {
        let mut env = Environment::new();
        for (name, value) in pairs {
            let _ = env.setenv(Some(name), Some(value), true, heap);
        }
        env
    }

    /// Number of value blocks allocated over this environment's lifetime.
    pub fn allocations(&self) -> u64 {
        self.allocations
    }

    /// Number of value blocks released over this environment's lifetime.
    pub fn frees(&self) -> u64 {
        self.frees
    }

    /// Variables in `environ` order.
    pub fn entries(&self) -> impl Iterator<Item = &Entry> {
        self.entries.iter()
    }

    /// Value of `name` as a string, for logging and tests.
    pub fn value_of(&self, name: &str) -> Option<&str> {
        self.find(name)
            .map(|index| self.entries[index].value.as_str())
    }

    /// Address of the value of `name`, which is what the guest's `getenv`
    /// returns.
    pub fn getenv(&self, name: Option<&str>) -> Option<u64> {
        let name = name?;
        self.find(name).map(|index| self.entries[index].pointer)
    }

    /// `setenv(name, value, overwrite)`.
    ///
    /// Darwin's libc rejects a `NULL` or empty name, and (in the default
    /// `__DARWIN_UNIX03` mode every current app is built for) a name containing
    /// `=`, all with `EINVAL` and a `-1` return. A `NULL` value is not checked by
    /// Apple's code and would fault on `strlen`; this emulation refuses it with
    /// `EINVAL` instead of faulting the guest, which is a deliberate divergence
    /// documented in the agent log.
    ///
    /// With `overwrite` false and the variable already set the call succeeds and
    /// changes nothing, matching `__setenv_locked`'s early `return (0)`. With
    /// `overwrite` true the old value block is released and the new value gets a
    /// fresh block, so callers holding the previous pointer see the old contents
    /// only through a now-stale pointer, exactly the aliasing Darwin's `realloc`
    /// path allows.
    pub fn setenv(
        &mut self,
        name: Option<&str>,
        value: Option<&str>,
        overwrite: bool,
        heap: &mut dyn GuestHeap,
    ) -> Result<(), u32> {
        let name = name.ok_or(EINVAL)?;
        let value = value.ok_or(EINVAL)?;
        if name.is_empty() || name.contains('=') {
            return Err(EINVAL);
        }
        if let Some(index) = self.find(name) {
            if !overwrite {
                // Documented: success without touching the existing value.
                return Ok(());
            }
            let pointer = self.store_value(value, heap)?;
            self.release(index, heap);
            self.entries[index].value = value.to_string();
            self.entries[index].pointer = pointer;
            return Ok(());
        }
        let pointer = self.store_value(value, heap)?;
        self.entries.push(Entry {
            name: name.to_string(),
            value: value.to_string(),
            pointer,
        });
        Ok(())
    }

    /// `unsetenv(name)`.
    ///
    /// Darwin rejects a `NULL` or empty name and a name containing `=` with
    /// `EINVAL`. Removing a variable that is not set is a success, and every
    /// matching entry is removed, which is what `__unsetenv_locked`'s loop over
    /// `__findenv_locked` does. Returns the number of entries removed.
    pub fn unsetenv(&mut self, name: Option<&str>, heap: &mut dyn GuestHeap) -> Result<usize, u32> {
        let name = name.ok_or(EINVAL)?;
        if name.is_empty() || name.contains('=') {
            return Err(EINVAL);
        }
        let mut removed = 0;
        while let Some(index) = self.find(name) {
            self.release(index, heap);
            self.entries.remove(index);
            removed += 1;
        }
        Ok(removed)
    }

    /// `putenv(string)`.
    ///
    /// Darwin rejects a `NULL` or empty string and a string with no `=` with
    /// `EINVAL`. The variable name is everything before the first `=`, the value
    /// everything after it (so `A=1=2` sets `A` to `1=2`), and `putenv` always
    /// overwrites.
    ///
    /// Divergence: Darwin's `putenv` under `__DARWIN_UNIX03` stores the caller's
    /// buffer by reference, so later writes to that buffer change the
    /// environment. A guest could rely on that, but tracking arbitrary guest
    /// writes into an aliased buffer is not something this layer can observe, so
    /// the string is copied here. Logged as a known divergence.
    pub fn putenv(&mut self, string: Option<&str>, heap: &mut dyn GuestHeap) -> Result<(), u32> {
        let string = string.ok_or(EINVAL)?;
        if string.is_empty() {
            return Err(EINVAL);
        }
        let (name, value) = string.split_once('=').ok_or(EINVAL)?;
        // `putenv` bypasses `setenv`'s empty-name check in Darwin's libc: the
        // string only has to contain `=`. Preserve that, so `getenv("")` can
        // find an entry that begins with `=`, just as `__findenv_locked` allows.
        self.overwrite_with(name, value, heap)
    }

    fn overwrite_with(
        &mut self,
        name: &str,
        value: &str,
        heap: &mut dyn GuestHeap,
    ) -> Result<(), u32> {
        if let Some(index) = self.find(name) {
            let pointer = self.store_value(value, heap)?;
            self.release(index, heap);
            self.entries[index].value = value.to_string();
            self.entries[index].pointer = pointer;
            return Ok(());
        }
        let pointer = self.store_value(value, heap)?;
        self.entries.push(Entry {
            name: name.to_string(),
            value: value.to_string(),
            pointer,
        });
        Ok(())
    }

    /// Index of the entry `name` resolves to.
    ///
    /// `__findenv_locked` compares only the bytes before the first `=` of the
    /// argument and then requires the entry to continue with `=`, so
    /// `getenv("HOME=/root")` returns the value of `HOME`, not `/root`. That
    /// quirk is reproduced here rather than "fixed", because a guest built
    /// against Darwin's headers can observe it.
    fn find(&self, name: &str) -> Option<usize> {
        let head = name.split_once('=').map_or(name, |(head, _)| head);
        self.entries.iter().position(|entry| entry.name == head)
    }

    /// Copy `value` into a fresh guest block and return its address.
    fn store_value(&mut self, value: &str, heap: &mut dyn GuestHeap) -> Result<u64, u32> {
        let bytes = value.len() as u64 + 1;
        let pointer = heap.alloc(bytes);
        if pointer == 0 {
            return Err(ENOMEM);
        }
        if !heap.write(pointer, value.as_bytes()) {
            heap.free(pointer);
            return Err(EFAULT);
        }
        self.allocations += 1;
        Ok(pointer)
    }

    fn release(&mut self, index: usize, heap: &mut dyn GuestHeap) {
        heap.free(self.entries[index].pointer);
        self.frees += 1;
    }
}

/// Encode a value for the guest, including the terminating NUL.
///
/// Guest argument strings are read with `GuestMemory::read_cstring`, which
/// returns `Err` only for unmapped memory (it truncates at the caller's limit
/// instead of failing), so a `NULL` pointer is the one case that has to be
/// checked before reading: Darwin answers `EINVAL` for it, not `EFAULT`.
pub fn encode_value(value: &str) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(value.len() + 1);
    bytes.extend_from_slice(value.as_bytes());
    bytes.push(0);
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    /// Fake guest heap: 16-byte blocks from 0x1000 upward, with an optional cap
    /// on how many allocations may succeed so the `ENOMEM` path is reachable.
    struct FakeHeap {
        next: u64,
        budget: Option<u64>,
        live: HashSet<u64>,
        alloc_calls: u64,
        contents: std::collections::HashMap<u64, Vec<u8>>,
    }

    impl FakeHeap {
        fn new() -> Self {
            FakeHeap {
                next: 0x1000,
                budget: None,
                live: HashSet::new(),
                alloc_calls: 0,
                contents: std::collections::HashMap::new(),
            }
        }

        fn with_budget(budget: u64) -> Self {
            let mut heap = FakeHeap::new();
            heap.budget = Some(budget);
            heap
        }

        fn bytes_at(&self, pointer: u64) -> &[u8] {
            self.contents.get(&pointer).expect("live block")
        }
    }

    impl GuestHeap for FakeHeap {
        fn alloc(&mut self, bytes: u64) -> u64 {
            self.alloc_calls += 1;
            if let Some(budget) = self.budget {
                if self.live.len() as u64 >= budget {
                    return 0;
                }
            }
            let pointer = self.next;
            self.next += 0x10;
            self.live.insert(pointer);
            self.contents.insert(pointer, vec![0; bytes as usize]);
            pointer
        }

        fn free(&mut self, pointer: u64) {
            assert!(self.live.remove(&pointer), "double free of {pointer:#x}");
            self.contents.remove(&pointer);
        }

        fn write(&mut self, pointer: u64, bytes: &[u8]) -> bool {
            match self.contents.get_mut(&pointer) {
                Some(block) => {
                    block[..bytes.len()].copy_from_slice(bytes);
                    true
                }
                None => false,
            }
        }
    }

    #[test]
    fn getenv_of_a_missing_variable_returns_null_and_cannot_fail() {
        // Darwin's getenv only takes the environment lock and returns whatever
        // __findenv_locked found, so it has no errno path at all: the signature
        // here returns Option, and "not found" is None.
        let heap = &mut FakeHeap::new();
        let env = Environment::seeded(&[("HOME", "/var/mobile")], heap);
        assert_eq!(env.getenv(Some("MISSING")), None);
        assert_eq!(env.getenv(None), None);
        assert!(env.getenv(Some("HOME")).is_some());
        assert_eq!(env.allocations(), 1, "one block for one variable");
        assert_eq!(env.frees(), 0);
    }

    #[test]
    fn setenv_rejects_bad_names_and_values_with_einval() {
        let heap = &mut FakeHeap::new();
        let mut env = Environment::new();
        for (name, value) in [
            (None, Some("x")),
            (Some(""), Some("x")),
            (Some("A=B"), Some("x")),
            (Some("OK"), None),
        ] {
            assert_eq!(
                env.setenv(name, value, true, heap),
                Err(EINVAL),
                "setenv({name:?}, {value:?}) must be EINVAL"
            );
        }
        assert_eq!(env.entries().count(), 0, "rejected calls change nothing");
        assert_eq!(env.allocations(), 0);
        assert_eq!(heap.live.len(), 0);
        assert_eq!(EINVAL, 22, "Darwin EINVAL");
    }

    #[test]
    fn setenv_without_overwrite_keeps_the_existing_value() {
        let heap = &mut FakeHeap::new();
        let mut env = Environment::new();
        env.setenv(Some("LANG"), Some("en_US.UTF-8"), true, heap)
            .unwrap();
        let first = env.getenv(Some("LANG")).unwrap();
        assert_eq!(
            env.setenv(Some("LANG"), Some("C"), false, heap),
            Ok(()),
            "no overwrite is a documented success"
        );
        assert_eq!(env.value_of("LANG"), Some("en_US.UTF-8"));
        assert_eq!(env.getenv(Some("LANG")), Some(first));
        assert_eq!(env.allocations(), 1, "no second block for a no-op");
        assert_eq!(env.frees(), 0);
    }

    #[test]
    fn setenv_with_overwrite_replaces_the_value_and_frees_the_old_block() {
        let heap = &mut FakeHeap::new();
        let mut env = Environment::new();
        env.setenv(Some("TMPDIR"), Some("/tmp"), true, heap)
            .unwrap();
        let old = env.getenv(Some("TMPDIR")).unwrap();
        env.setenv(Some("TMPDIR"), Some("/var/tmp"), true, heap)
            .unwrap();
        let new = env.getenv(Some("TMPDIR")).unwrap();
        assert_ne!(old, new, "the value moved to a fresh block");
        assert_eq!(env.value_of("TMPDIR"), Some("/var/tmp"));
        assert_eq!(env.allocations(), 2);
        assert_eq!(env.frees(), 1);
        assert_eq!(heap.bytes_at(new), b"/var/tmp\0");
        assert_eq!(heap.live.len(), 1, "the old block is gone");
    }

    #[test]
    fn empty_value_is_present_and_not_null() {
        // The distinction matters: `getenv("X") != NULL` with an empty string is
        // how apps detect "the variable is set".
        let heap = &mut FakeHeap::new();
        let mut env = Environment::new();
        env.setenv(Some("EMPTY"), Some(""), true, heap).unwrap();
        let pointer = env.getenv(Some("EMPTY")).expect("not NULL");
        assert_eq!(env.value_of("EMPTY"), Some(""));
        assert_eq!(heap.bytes_at(pointer), b"\0");
    }

    #[test]
    fn unsetenv_removes_the_variable_and_reports_success() {
        let heap = &mut FakeHeap::new();
        let mut env = Environment::seeded(&[("A", "1"), ("B", "2")], heap);
        assert_eq!(env.unsetenv(Some("A"), heap), Ok(1));
        assert_eq!(env.getenv(Some("A")), None);
        assert_eq!(env.value_of("B"), Some("2"));
        assert_eq!(env.frees(), 1);
        assert_eq!(env.unsetenv(Some("A"), heap), Ok(0), "already gone");
        assert_eq!(env.unsetenv(Some("NEVER"), heap), Ok(0), "never set");
    }

    #[test]
    fn unsetenv_rejects_bad_names_with_einval() {
        let heap = &mut FakeHeap::new();
        let mut env = Environment::seeded(&[("A", "1")], heap);
        assert_eq!(env.unsetenv(None, heap), Err(EINVAL));
        assert_eq!(env.unsetenv(Some(""), heap), Err(EINVAL));
        assert_eq!(env.unsetenv(Some("A=B"), heap), Err(EINVAL));
        assert_eq!(env.value_of("A"), Some("1"), "rejections change nothing");
        assert_eq!(env.frees(), 0);
    }

    #[test]
    fn putenv_requires_an_assignment_and_splits_on_the_first_equals() {
        let heap = &mut FakeHeap::new();
        let mut env = Environment::new();
        assert_eq!(env.putenv(None, heap), Err(EINVAL));
        assert_eq!(env.putenv(Some(""), heap), Err(EINVAL));
        assert_eq!(env.putenv(Some("NOEQUALS"), heap), Err(EINVAL));
        assert_eq!(env.entries().count(), 0);

        env.putenv(Some("PATH=/usr/bin:/bin"), heap).unwrap();
        assert_eq!(env.value_of("PATH"), Some("/usr/bin:/bin"));
        env.putenv(Some("PATH=/only"), heap).unwrap();
        assert_eq!(env.value_of("PATH"), Some("/only"), "putenv overwrites");
        env.putenv(Some("ODD=a=b"), heap).unwrap();
        assert_eq!(env.value_of("ODD"), Some("a=b"));
    }

    #[test]
    fn getenv_name_matching_stops_at_the_first_equals() {
        // Darwin's __findenv_locked strips the argument at its first '=' and then
        // requires '=' in the entry, so this returns HOME's value rather than the
        // text after the '=' in the query.
        let heap = &mut FakeHeap::new();
        let env = Environment::seeded(&[("HOME", "/var/mobile")], heap);
        assert_eq!(
            env.value_of("HOME=/root"),
            Some("/var/mobile"),
            "argument is truncated at '=', then matched"
        );
        assert_eq!(env.getenv(Some("HOM")), None, "no prefix matching");
        assert_eq!(env.getenv(Some("HOMEX")), None);
    }

    #[test]
    fn allocation_failure_reports_enomem_and_leaves_the_environment_alone() {
        let heap = &mut FakeHeap::with_budget(0);
        let mut env = Environment::new();
        assert_eq!(
            env.setenv(Some("HERO"), Some("value"), true, heap),
            Err(ENOMEM)
        );
        assert_eq!(env.entries().count(), 0, "nothing half-added");
        assert_eq!(env.allocations(), 0);
        assert_eq!(ENOMEM, 12, "Darwin ENOMEM");
    }

    #[test]
    fn overwrite_allocation_failure_keeps_the_old_value() {
        let mut heap = FakeHeap::new();
        let mut env = Environment::new();
        env.setenv(Some("K"), Some("old"), true, &mut heap).unwrap();
        let old = env.getenv(Some("K")).unwrap();
        // Allow exactly the first allocation: the overwrite has to fail.
        heap.budget = Some(1);
        assert_eq!(
            env.setenv(Some("K"), Some("new"), true, &mut heap),
            Err(ENOMEM)
        );
        assert_eq!(env.value_of("K"), Some("old"), "value survived the failure");
        assert_eq!(env.getenv(Some("K")), Some(old));
        assert_eq!(heap.bytes_at(old), b"old\0");
        assert_eq!(env.frees(), 0);
    }

    #[test]
    fn repeated_getenv_calls_do_not_allocate() {
        // A process can call getenv in a loop; Darwin returns a pointer into the
        // environment array and allocates nothing. This is the property that
        // keeps a guest from leaking guest heap on every lookup.
        let heap = &mut FakeHeap::new();
        let env = Environment::seeded(&[("LANG", "en_US.UTF-8"), ("TZ", "UTC")], heap);
        let before = (heap.alloc_calls, env.allocations());
        let mut last = None;
        for _ in 0..1000 {
            last = env.getenv(Some("LANG"));
        }
        assert!(last.is_some());
        assert_eq!(
            (heap.alloc_calls, env.allocations()),
            before,
            "1000 lookups must not allocate"
        );
    }

    #[test]
    fn pointers_stay_stable_across_unrelated_changes() {
        let heap = &mut FakeHeap::new();
        let mut env = Environment::seeded(&[("A", "1"), ("B", "2")], heap);
        let a = env.getenv(Some("A")).unwrap();
        env.setenv(Some("B"), Some("22"), true, heap).unwrap();
        env.setenv(Some("C"), Some("3"), true, heap).unwrap();
        env.unsetenv(Some("C"), heap).unwrap();
        assert_eq!(env.getenv(Some("A")), Some(a), "A did not move");
        assert_eq!(heap.bytes_at(a), b"1\0");
    }

    #[test]
    fn entries_keep_environ_order() {
        let heap = &mut FakeHeap::new();
        let env = Environment::seeded(&[("A", "1"), ("B", "2"), ("C", "3")], heap);
        let names: Vec<&str> = env.entries().map(|entry| entry.name.as_str()).collect();
        assert_eq!(names, ["A", "B", "C"]);
    }

    #[test]
    fn encode_value_appends_exactly_one_terminator() {
        assert_eq!(encode_value("x"), b"x\0");
        assert_eq!(encode_value(""), b"\0");
        assert_eq!(&encode_value("ab")[..], b"ab\0");
    }

    /// The guests this layer runs read `HOME` and `TMPDIR`; make sure a realistic
    /// seed set round-trips through every entry point.
    #[test]
    fn a_realistic_environment_survives_a_full_lifecycle() {
        let heap = &mut FakeHeap::new();
        let mut env = Environment::seeded(
            &[
                ("HOME", "/var/mobile/Containers/Data/Application/0000-1111"),
                (
                    "TMPDIR",
                    "/var/mobile/Containers/Data/Application/0000-1111/tmp/",
                ),
                ("LANG", "en_US.UTF-8"),
            ],
            heap,
        );
        assert_eq!(
            env.value_of("TMPDIR"),
            Some("/var/mobile/Containers/Data/Application/0000-1111/tmp/")
        );
        env.setenv(Some("LANG"), Some("C"), true, heap).unwrap();
        env.unsetenv(Some("HOME"), heap).unwrap();
        assert_eq!(env.getenv(Some("HOME")), None);
        assert_eq!(env.value_of("LANG"), Some("C"));
        assert_eq!(heap.live.len(), 2, "exactly the two remaining values");
    }
}
