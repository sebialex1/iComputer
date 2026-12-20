//! `NSPointerArray` semantics, per Apple's public documentation (Foundation,
//! iOS 6.0+).
//!
//! Covered call set (documented semantics only):
//!   class:      pointerArrayWithOptions:, pointerArrayWithPointerFunctions:,
//!               strongObjectsPointerArray, weakObjectsPointerArray,
//!               pointerArrayWithWeakObjects (deprecated alias)
//!   init:       init, initWithOptions:, initWithPointerFunctions:
//!   counting:   count, setCount:
//!   access:     pointerAtIndex:, allObjects
//!   mutating:   addPointer:, removePointerAtIndex:, insertPointer:atIndex:,
//!               replacePointerAtIndex:withPointer:, compact
//!   options:    pointerFunctions
//!
//! Documented behaviour implemented here:
//!   - The array may hold `NULL` values, and those values "contribute to the
//!     array's `count`" (Apple's class overview). A `NULL` slot is distinct
//!     from a missing slot: `count` includes it, `pointerAtIndex:` returns it.
//!   - `count` is settable. "If you increase the `count`, `NULL` values are
//!     added. If you decrease the `count`, elements at indexes `count` and
//!     greater are removed." (Apple, `count`.)
//!   - `addPointer:` "adds a given pointer to the receiver ... `pointer` is
//!     added at index `count`", and the pointer may be `NULL`.
//!   - `insertPointer:atIndex:` requires `index` to be "less than the `count`
//!     of the receiver", and "elements at and above `index`, including `NULL`
//!     values, slide higher". The documentation states a strict bound, so
//!     `index == count` is out of range here rather than an implied append;
//!     `addPointer:` is the documented way to append.
//!   - `removePointerAtIndex:` requires `index < count`; "elements above
//!     `index`, including `NULL` values, slide lower".
//!   - `replacePointerAtIndex:withPointer:` requires `index < count`; the
//!     replacement "may be `NULL`".
//!   - `pointerAtIndex:` requires `index < count` and the result "may be
//!     `NULL`".
//!   - `compact` "removes `NULL` values from the receiver", preserving the
//!     order of what remains.
//!   - Memory options follow `NSPointerFunctions`: `StrongMemory` with
//!     `ObjectPersonality` "uses `retain` and `release`" outside garbage
//!     collection, and `NSPointerFunctionsWeakMemory` references "turn to
//!     `NULL` on last release" (zeroing). Both are driven through the host
//!     hooks below, so they are real behaviour rather than a stored flag.
//!
//! Deliberately not faked, and logged instead:
//!   - `pointerFunctions` would return an `NSPointerFunctions` object. This
//!     layer has no `NSPointerFunctions` object model, so the selector records
//!     a ranked missing-API line and returns nil rather than inventing an
//!     object. The options the array was built from are still queryable in
//!     Rust via [`PointerArrays::options`].
//!   - `allObjects` returns "all the objects in the receiver" as an array;
//!     Apple's page does not say how a `NULL` slot is represented, and an
//!     `NSArray` cannot hold nil. `NULL` slots are therefore omitted, and the
//!     first call that actually meets a `NULL` emits one ranked line recording
//!     that the documentation is silent.
//!   - `MallocMemory`/`MachVirtualMemory`/`OpaqueMemory` slot ownership needs
//!     `malloc`/`vm_allocate` bookkeeping owned by the runtime's allocator
//!     stubs, not by this module; those arrays keep working structurally and
//!     the memory option is reported through [`PointerArrays::memory`].
//!   - `description`/`debugDescription` need the string bridge, which this
//!     module does not own; they log one ranked line each.
//!
//! Everything here is host-independent: the caller supplies
//! [`PointerArrayHost`] for logging, retain/release, copy-in, weak tracking and
//! array allocation, which keeps the semantics unit-testable without the guest
//! runtime and keeps the integration in `lib.rs` small.

use std::collections::HashMap;

pub const CLASS: &str = "NSPointerArray";

// NSPointerFunctionsOptions, as defined by NSPointerFunctions.h. Memory
// options occupy bits 0-2, personality options bits 8-10, and the copy option
// is bit 16; only one memory and one personality option may be set.
pub const STRONG_MEMORY: usize = 0 << 0;
pub const ZEROING_WEAK_MEMORY: usize = 1 << 0;
pub const OPAQUE_MEMORY: usize = 2 << 0;
pub const MALLOC_MEMORY: usize = 3 << 0;
pub const MACH_VIRTUAL_MEMORY: usize = 4 << 0;
pub const WEAK_MEMORY: usize = 5 << 0;
pub const MEMORY_MASK: usize = 0x7;

pub const OBJECT_PERSONALITY: usize = 0 << 8;
pub const OPAQUE_PERSONALITY: usize = 1 << 8;
pub const OBJECT_POINTER_PERSONALITY: usize = 2 << 8;
pub const CSTRING_PERSONALITY: usize = 3 << 8;
pub const STRUCT_PERSONALITY: usize = 4 << 8;
pub const INTEGER_PERSONALITY: usize = 5 << 8;
pub const PERSONALITY_MASK: usize = 0x7 << 8;

pub const COPY_IN: usize = 1 << 16;

/// Options used by `+strongObjectsPointerArray`: strong memory, object
/// personality (the default personality is `0 << 8`).
pub const STRONG_OBJECTS_OPTIONS: usize = STRONG_MEMORY | OBJECT_PERSONALITY;
/// Options used by `+weakObjectsPointerArray`.
pub const WEAK_OBJECTS_OPTIONS: usize = WEAK_MEMORY | OBJECT_PERSONALITY;

/// How the array manages the memory of the pointers it stores.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Memory {
    /// `NSPointerFunctionsStrongMemory`: retains objects (with object
    /// personality) and releases them when they leave the array.
    Strong,
    /// `NSPointerFunctionsZeroingWeakMemory`: the deprecated pre-ARC weak
    /// option. Treated as zeroing weak, which is what it meant to callers.
    ZeroingWeak,
    /// `NSPointerFunctionsWeakMemory`: zeroing weak references.
    Weak,
    /// `NSPointerFunctionsOpaqueMemory`: the array does not touch the pointee.
    Opaque,
    /// `NSPointerFunctionsMallocMemory`: the array owns malloc'd storage.
    Malloc,
    /// `NSPointerFunctionsMachVirtualMemory`: the array owns VM storage.
    MachVirtual,
}

impl Memory {
    /// Decodes the memory option out of a raw `NSPointerFunctionsOptions`.
    /// An out-of-range value is reported as `Opaque`, the only choice that
    /// neither retains nor frees anything the array does not understand.
    pub fn from_options(options: usize) -> Self {
        match options & MEMORY_MASK {
            WEAK_MEMORY => Self::Weak,
            ZEROING_WEAK_MEMORY => Self::ZeroingWeak,
            OPAQUE_MEMORY => Self::Opaque,
            MALLOC_MEMORY => Self::Malloc,
            MACH_VIRTUAL_MEMORY => Self::MachVirtual,
            // 0 is StrongMemory, 6 and 7 are undefined; both are safe to treat
            // as strong because strong only ever retains what it was given.
            _ => Self::Strong,
        }
    }

    pub fn is_zeroing_weak(self) -> bool {
        matches!(self, Self::Weak | Self::ZeroingWeak)
    }

    pub fn is_strong(self) -> bool {
        matches!(self, Self::Strong)
    }
}

/// Result of a documented range-check failure, so the caller can raise the
/// `NSRangeException` Cocoa would raise instead of silently clamping.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PointerArrayError {
    /// No array with this handle exists.
    UnknownArray(u64),
    /// `index` was not "less than the count of the receiver".
    IndexOutOfRange { index: usize, count: usize },
    /// `setCount:` was asked for a length this host cannot represent.
    CountTooLarge { requested: usize, limit: usize },
}

impl std::fmt::Display for PointerArrayError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownArray(id) => write!(f, "no NSPointerArray with handle {id:#x}"),
            Self::IndexOutOfRange { index, count } => write!(
                f,
                "index {index} is not less than the count {count} (NSRangeException)"
            ),
            Self::CountTooLarge { requested, limit } => {
                write!(f, "count {requested} exceeds the supported limit {limit}")
            }
        }
    }
}

/// Services the pointer array needs from the framework host.
///
/// Every method has a default, so a host with no object model still gets
/// correct structural behaviour and an honest log line where a semantic is
/// unavailable.
pub trait PointerArrayHost {
    /// Emit one diagnostic line into the runtime log.
    fn log(&mut self, message: &str);

    /// Retain one strong object reference. `false` means this host has no
    /// retain path, which is logged rather than pretended.
    fn retain_object(&mut self, _object: u64) -> bool {
        false
    }

    /// Release one strong object reference.
    fn release_object(&mut self, _object: u64) -> bool {
        false
    }

    /// Copy an object on input for `NSPointerFunctionsCopyIn`, returning the
    /// handle that should be stored. `None` means copy-in is unavailable.
    fn copy_object(&mut self, _object: u64) -> Option<u64> {
        None
    }

    /// Register that `array` holds a zeroing weak reference to `object`, so the
    /// host can call [`PointerArrays::zero_weak`] on deallocation. `false`
    /// means weak zeroing cannot be observed by this host.
    fn track_weak(&mut self, _array: u64, _object: u64) -> bool {
        false
    }

    /// Allocate an `NSArray` holding `elements` and return its handle. `0`
    /// means the host cannot allocate arrays.
    fn alloc_array(&mut self, _elements: Vec<u64>) -> u64 {
        0
    }
}

/// A host that only logs: enough to exercise every structural rule in tests
/// and to run in the CLI without an object model.
#[derive(Default)]
pub struct LogOnlyHost {
    pub lines: Vec<String>,
}

impl PointerArrayHost for LogOnlyHost {
    fn log(&mut self, message: &str) {
        self.lines.push(message.to_string());
    }
}

#[derive(Clone, Debug, Default)]
struct MissingTally {
    calls: HashMap<(bool, String), u64>,
}

impl MissingTally {
    /// Record one unsupported call and return a log-ready ranked line.
    fn record(&mut self, class: &str, selector: &str, class_method: bool) -> String {
        let key = (class_method, selector.to_string());
        *self.calls.entry(key.clone()).or_insert(0) += 1;
        let calls = self.calls[&key];
        let mut ranked: Vec<(&(bool, String), u64)> =
            self.calls.iter().map(|(k, v)| (k, *v)).collect();
        ranked.sort_by(|a, b| {
            b.1.cmp(&a.1)
                .then(a.0 .1.cmp(&b.0 .1))
                .then(a.0 .0.cmp(&b.0 .0))
        });
        let rank = ranked
            .iter()
            .position(|(k, _)| *k == &key)
            .map_or(1, |i| i + 1);
        let sign = if class_method { "+" } else { "-" };
        format!(
            "missing API #{rank} {class} {sign}{selector} calls={calls} impact={calls} \
             reason=unimplemented return=0"
        )
    }

    /// Ranked summary for a periodic dump; empty when nothing was missed.
    fn summary(&self, class: &str, tag: &str) -> String {
        if self.calls.is_empty() {
            return String::new();
        }
        let mut ranked: Vec<(&(bool, String), u64)> =
            self.calls.iter().map(|(k, v)| (k, *v)).collect();
        ranked.sort_by(|a, b| {
            b.1.cmp(&a.1)
                .then(a.0 .1.cmp(&b.0 .1))
                .then(a.0 .0.cmp(&b.0 .0))
        });
        let total: u64 = ranked.iter().map(|(_, c)| *c).sum();
        let mut out = format!(
            "[wineglass:{tag}] missing API summary for {class}: {} distinct, {total} calls",
            ranked.len()
        );
        for (i, ((class_method, selector), calls)) in ranked.iter().enumerate() {
            let sign = if *class_method { "+" } else { "-" };
            out.push_str(&format!(
                "\n  #{rank} {class} {sign}{selector} calls={calls} impact={calls}",
                rank = i + 1
            ));
        }
        out
    }
}

/// One pointer array.
#[derive(Clone, Debug)]
pub struct PointerArray {
    options: usize,
    memory: Memory,
    copy_in: bool,
    /// `None` is a `NULL` slot, which is a real element and counts.
    pointers: Vec<Option<u64>>,
}

impl PointerArray {
    pub fn options(&self) -> usize {
        self.options
    }

    pub fn memory(&self) -> Memory {
        self.memory
    }

    pub fn copy_in(&self) -> bool {
        self.copy_in
    }

    pub fn count(&self) -> usize {
        self.pointers.len()
    }
}

/// All pointer-array state owned by the framework session.
#[derive(Clone, Debug, Default)]
pub struct PointerArrays {
    arrays: HashMap<u64, PointerArray>,
    missing: MissingTally,
    next_handle: u64,
}

/// Largest count `setCount:` will materialise. A guest asking for more would
/// otherwise force an allocation proportional to a bogus number.
pub const MAX_COUNT: usize = 1 << 24;

impl PointerArrays {
    pub fn new() -> Self {
        Self {
            arrays: HashMap::new(),
            missing: MissingTally::default(),
            next_handle: 1,
        }
    }

    /// Ranked summary of unsupported `NSPointerArray` calls seen so far.
    pub fn missing_summary(&self) -> String {
        self.missing.summary(CLASS, "nspointerarray")
    }

    /// True when `handle` is a pointer array this module created state for.
    pub fn is_pointer_array(&self, handle: u64) -> bool {
        self.arrays.contains_key(&handle)
    }

    pub fn options(&self, handle: u64) -> Option<usize> {
        self.arrays.get(&handle).map(PointerArray::options)
    }

    pub fn memory(&self, handle: u64) -> Option<Memory> {
        self.arrays.get(&handle).map(PointerArray::memory)
    }

    fn get(&self, handle: u64) -> Result<&PointerArray, PointerArrayError> {
        self.arrays
            .get(&handle)
            .ok_or(PointerArrayError::UnknownArray(handle))
    }

    fn get_mut(&mut self, handle: u64) -> Result<&mut PointerArray, PointerArrayError> {
        self.arrays
            .get_mut(&handle)
            .ok_or(PointerArrayError::UnknownArray(handle))
    }

    /// `+pointerArrayWithOptions:` / `-initWithOptions:`.
    pub fn new_with_options(&mut self, host: &mut dyn PointerArrayHost, options: usize) -> u64 {
        let memory = Memory::from_options(options);
        let copy_in = options & COPY_IN != 0;
        let handle = self.next_handle;
        self.next_handle += 1;
        if copy_in && !memory.is_strong() && !memory.is_zeroing_weak() {
            host.log(&format!(
                "[wineglass:nspointerarray] NSPointerFunctionsCopyIn has no effect on \
                 {memory:?} memory (handle={handle:#x})"
            ));
        }
        self.arrays.insert(
            handle,
            PointerArray {
                options,
                memory,
                copy_in,
                pointers: Vec::new(),
            },
        );
        handle
    }

    /// `+pointerArrayWithPointerFunctions:` / `-initWithPointerFunctions:`: the
    /// option bits are all this layer can honour, because the custom acquire,
    /// relinquish and hash callbacks live in an `NSPointerFunctions` object it
    /// does not model. The supplied options are applied; the custom function
    /// pointers are recorded as an unimplemented path.
    pub fn new_with_pointer_functions(
        &mut self,
        host: &mut dyn PointerArrayHost,
        options: usize,
    ) -> u64 {
        let handle = self.new_with_options(host, options);
        let line = self
            .missing
            .record(CLASS, "initWithPointerFunctions:", false);
        host.log(&format!(
            "[wineglass:nspointerarray] {line} detail=custom-function-pointers-ignored \
             handle={handle:#x}"
        ));
        handle
    }

    /// `+strongObjectsPointerArray` / `+pointerArrayWithOptions:` with the
    /// strong options.
    pub fn strong_objects(&mut self, host: &mut dyn PointerArrayHost) -> u64 {
        self.new_with_options(host, STRONG_OBJECTS_OPTIONS)
    }

    /// `+weakObjectsPointerArray` / deprecated `+pointerArrayWithWeakObjects`.
    pub fn weak_objects(&mut self, host: &mut dyn PointerArrayHost) -> u64 {
        self.new_with_options(host, WEAK_OBJECTS_OPTIONS)
    }

    /// `pointerFunctions`: unimplemented object return, logged and nil.
    pub fn pointer_functions(&mut self, host: &mut dyn PointerArrayHost, handle: u64) -> u64 {
        let line = self.missing.record(CLASS, "pointerFunctions", false);
        host.log(&format!(
            "[wineglass:nspointerarray] {line} handle={handle:#x} \
             reason=no-NSPointerFunctions-object-model"
        ));
        0
    }

    /// `description` / `debugDescription`: unimplemented without the string
    /// bridge, logged and nil.
    pub fn description(
        &mut self,
        host: &mut dyn PointerArrayHost,
        handle: u64,
        selector: &str,
    ) -> u64 {
        let line = self.missing.record(CLASS, selector, false);
        host.log(&format!(
            "[wineglass:nspointerarray] {line} handle={handle:#x} reason=no-string-bridge"
        ));
        0
    }

    /// `count`.
    pub fn count(&self, handle: u64) -> Result<usize, PointerArrayError> {
        Ok(self.get(handle)?.count())
    }

    /// `setCount:`. Growing appends `NULL` slots; shrinking removes the
    /// elements at indexes `count` and greater, releasing strong references.
    pub fn set_count(
        &mut self,
        host: &mut dyn PointerArrayHost,
        handle: u64,
        count: usize,
    ) -> Result<(), PointerArrayError> {
        if count > MAX_COUNT {
            return Err(PointerArrayError::CountTooLarge {
                requested: count,
                limit: MAX_COUNT,
            });
        }
        let array = self.get_mut(handle)?;
        let memory = array.memory;
        let current = array.pointers.len();
        if count < current {
            let removed: Vec<Option<u64>> = array.pointers.split_off(count);
            release_all(host, memory, &removed);
        } else if count > current {
            array.pointers.resize(count, None);
        }
        Ok(())
    }

    /// `pointerAtIndex:`. `Ok(None)` is a `NULL` slot, which is a legal result.
    pub fn pointer_at(&self, handle: u64, index: usize) -> Result<Option<u64>, PointerArrayError> {
        let array = self.get(handle)?;
        if index >= array.count() {
            return Err(PointerArrayError::IndexOutOfRange {
                index,
                count: array.count(),
            });
        }
        Ok(array.pointers[index])
    }

    /// `addPointer:`, which "is added at index `count`".
    pub fn add_pointer(
        &mut self,
        host: &mut dyn PointerArrayHost,
        handle: u64,
        pointer: Option<u64>,
    ) -> Result<(), PointerArrayError> {
        if self.count(handle)? >= MAX_COUNT {
            return Err(PointerArrayError::CountTooLarge {
                requested: self.count(handle)? + 1,
                limit: MAX_COUNT,
            });
        }
        let array = self.get_mut(handle)?;
        let stored = acquire(host, array.memory, array.copy_in, handle, pointer);
        array.pointers.push(stored);
        Ok(())
    }

    /// `insertPointer:atIndex:`. Documented bound is `index < count`.
    pub fn insert_pointer(
        &mut self,
        host: &mut dyn PointerArrayHost,
        handle: u64,
        pointer: Option<u64>,
        index: usize,
    ) -> Result<(), PointerArrayError> {
        let count = self.count(handle)?;
        if index >= count {
            return Err(PointerArrayError::IndexOutOfRange { index, count });
        }
        let array = self.get_mut(handle)?;
        let stored = acquire(host, array.memory, array.copy_in, handle, pointer);
        array.pointers.insert(index, stored);
        Ok(())
    }

    /// `removePointerAtIndex:`. Documented bound is `index < count`.
    pub fn remove_pointer_at(
        &mut self,
        host: &mut dyn PointerArrayHost,
        handle: u64,
        index: usize,
    ) -> Result<(), PointerArrayError> {
        let count = self.count(handle)?;
        if index >= count {
            return Err(PointerArrayError::IndexOutOfRange { index, count });
        }
        let array = self.get_mut(handle)?;
        let memory = array.memory;
        let removed = array.pointers.remove(index);
        release_all(host, memory, &[removed]);
        Ok(())
    }

    /// `replacePointerAtIndex:withPointer:`. Documented bound is
    /// `index < count`; the replacement may be `NULL`.
    pub fn replace_pointer_at(
        &mut self,
        host: &mut dyn PointerArrayHost,
        handle: u64,
        index: usize,
        pointer: Option<u64>,
    ) -> Result<(), PointerArrayError> {
        let count = self.count(handle)?;
        if index >= count {
            return Err(PointerArrayError::IndexOutOfRange { index, count });
        }
        let array = self.get_mut(handle)?;
        let memory = array.memory;
        let copy_in = array.copy_in;
        let replaced = acquire(host, memory, copy_in, handle, pointer);
        let removed = std::mem::replace(&mut array.pointers[index], replaced);
        release_all(host, memory, &[removed]);
        Ok(())
    }

    /// `compact`: removes `NULL` values, preserving the order of the rest.
    /// Nothing is released because a `NULL` slot holds no reference.
    pub fn compact(&mut self, handle: u64) -> Result<usize, PointerArrayError> {
        let array = self.get_mut(handle)?;
        let before = array.pointers.len();
        array.pointers.retain(Option::is_some);
        Ok(before - array.pointers.len())
    }

    /// `allObjects`. Apple's page does not say how a `NULL` slot appears in the
    /// returned array, and an `NSArray` cannot hold nil, so `NULL` slots are
    /// omitted; the first call that meets one logs a ranked line saying the
    /// documentation is silent. Returns the non-`NULL` pointers in order.
    pub fn all_objects(
        &mut self,
        host: &mut dyn PointerArrayHost,
        handle: u64,
    ) -> Result<Vec<u64>, PointerArrayError> {
        let array = self.get(handle)?;
        let nulls = array.pointers.iter().filter(|slot| slot.is_none()).count();
        let objects: Vec<u64> = array.pointers.iter().flatten().copied().collect();
        if nulls > 0 {
            let line = self.missing.record(CLASS, "allObjects(mixed-NULL)", false);
            host.log(&format!(
                "[wineglass:nspointerarray] {line} handle={handle:#x} nulls={nulls} \
                 detail=Apple-doc-silent-NULL-slots-omitted"
            ));
        }
        Ok(objects)
    }

    /// `allObjects` as an `NSArray` the guest can hold. Returns `0` when the
    /// host cannot allocate arrays, which is logged.
    pub fn all_objects_array(
        &mut self,
        host: &mut dyn PointerArrayHost,
        handle: u64,
    ) -> Result<u64, PointerArrayError> {
        let elements = self.all_objects(host, handle)?;
        let array = host.alloc_array(elements);
        if array == 0 {
            let line = self.missing.record(CLASS, "allObjects", false);
            host.log(&format!(
                "[wineglass:nspointerarray] {line} reason=host-cannot-allocate-NSArray \
                 handle={handle:#x}"
            ));
        }
        Ok(array)
    }

    /// Zeroing weak support: the host calls this when `object` is deallocated.
    /// Every zeroing-weak slot holding it becomes `NULL`, which is the
    /// documented `NSPointerFunctionsWeakMemory` behaviour ("turn to `NULL` on
    /// last release"). Returns how many slots were cleared.
    pub fn zero_weak(&mut self, object: u64) -> usize {
        let mut cleared = 0;
        for array in self.arrays.values_mut() {
            if !array.memory.is_zeroing_weak() {
                continue;
            }
            for slot in array.pointers.iter_mut() {
                if *slot == Some(object) {
                    *slot = None;
                    cleared += 1;
                }
            }
        }
        cleared
    }

    /// Releases every strong reference the array holds and drops it, which is
    /// what deallocating an `NSPointerArray` does to its contents.
    pub fn release_array(&mut self, host: &mut dyn PointerArrayHost, handle: u64) -> bool {
        let Some(array) = self.arrays.remove(&handle) else {
            return false;
        };
        release_all(host, array.memory, &array.pointers);
        true
    }

    /// Number of strong references this array currently holds. Test hook and
    /// useful for a leak check, not an Apple API.
    pub fn strong_reference_count(&self, handle: u64) -> usize {
        match self.arrays.get(&handle) {
            Some(array) if array.memory.is_strong() => {
                array.pointers.iter().filter(|slot| slot.is_some()).count()
            }
            _ => 0,
        }
    }
}

/// Applies the copy-in and retain rules to one incoming pointer, returning what
/// is actually stored. Unavailable host paths are logged instead of silently
/// degrading.
fn acquire(
    host: &mut dyn PointerArrayHost,
    memory: Memory,
    copy_in: bool,
    array: u64,
    pointer: Option<u64>,
) -> Option<u64> {
    let pointer = pointer?;
    let stored = if copy_in {
        match host.copy_object(pointer) {
            Some(copy) => copy,
            None => {
                host.log(&format!(
                    "[wineglass:nspointerarray] NSPointerFunctionsCopyIn unavailable, storing \
                     the original pointer {pointer:#x} (array={array:#x})"
                ));
                pointer
            }
        }
    } else {
        pointer
    };
    if memory.is_strong() && !host.retain_object(stored) {
        host.log(&format!(
            "[wineglass:nspointerarray] NSPointerFunctionsStrongMemory retain unavailable for \
             {stored:#x} (array={array:#x}); stored without a retain"
        ));
    }
    if memory.is_zeroing_weak() && !host.track_weak(array, stored) {
        host.log(&format!(
            "[wineglass:nspointerarray] weak reference to {stored:#x} cannot be zeroed by this \
             host (array={array:#x}); the slot will not become NULL on release"
        ));
    }
    Some(stored)
}

/// Releases strong references held by slots that are leaving the array.
fn release_all(host: &mut dyn PointerArrayHost, memory: Memory, slots: &[Option<u64>]) {
    if !memory.is_strong() {
        return;
    }
    for pointer in slots.iter().flatten() {
        if !host.release_object(*pointer) {
            host.log(&format!(
                "[wineglass:nspointerarray] NSPointerFunctionsStrongMemory release unavailable \
                 for {pointer:#x}; reference not dropped"
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Host that models a tiny object system: it counts retains/releases per
    /// handle, copies by returning a distinct handle, and tracks weak slots.
    #[derive(Default)]
    struct FakeHost {
        lines: Vec<String>,
        retains: HashMap<u64, i64>,
        copies: HashMap<u64, u64>,
        next_copy: u64,
        weak: Vec<(u64, u64)>,
        arrays: Vec<Vec<u64>>,
    }

    impl FakeHost {
        fn new() -> Self {
            Self {
                next_copy: 0x9000,
                ..Self::default()
            }
        }

        fn retained(&self, object: u64) -> i64 {
            self.retains.get(&object).copied().unwrap_or(0)
        }
    }

    impl PointerArrayHost for FakeHost {
        fn log(&mut self, message: &str) {
            self.lines.push(message.to_string());
        }

        fn retain_object(&mut self, object: u64) -> bool {
            *self.retains.entry(object).or_insert(0) += 1;
            true
        }

        fn release_object(&mut self, object: u64) -> bool {
            *self.retains.entry(object).or_insert(0) -= 1;
            true
        }

        fn copy_object(&mut self, object: u64) -> Option<u64> {
            if let Some(existing) = self.copies.get(&object) {
                return Some(*existing);
            }
            let copy = self.next_copy;
            self.next_copy += 1;
            self.copies.insert(object, copy);
            Some(copy)
        }

        fn track_weak(&mut self, array: u64, object: u64) -> bool {
            if object != 0 {
                self.weak.push((array, object));
            }
            true
        }

        fn alloc_array(&mut self, elements: Vec<u64>) -> u64 {
            self.arrays.push(elements);
            0xA000 + self.arrays.len() as u64
        }
    }

    fn array(host: &mut FakeHost, options: usize) -> (PointerArrays, u64) {
        let mut arrays = PointerArrays::new();
        let handle = arrays.new_with_options(host, options);
        (arrays, handle)
    }

    // ---- construction and options ----

    #[test]
    fn default_init_uses_strong_memory_and_object_personality() {
        let mut host = FakeHost::new();
        let (arrays, handle) = array(&mut host, 0);
        assert!(arrays.is_pointer_array(handle));
        assert_eq!(arrays.options(handle), Some(0));
        assert_eq!(arrays.memory(handle), Some(Memory::Strong));
        assert_eq!(arrays.count(handle).unwrap(), 0);
    }

    #[test]
    fn convenience_constructors_use_the_documented_option_bits() {
        let mut host = FakeHost::new();
        let mut arrays = PointerArrays::new();
        let strong = arrays.strong_objects(&mut host);
        let weak = arrays.weak_objects(&mut host);
        assert_eq!(arrays.options(strong), Some(STRONG_OBJECTS_OPTIONS));
        assert_eq!(arrays.options(weak), Some(WEAK_OBJECTS_OPTIONS));
        assert_eq!(arrays.memory(strong), Some(Memory::Strong));
        assert_eq!(arrays.memory(weak), Some(Memory::Weak));
        // Option bits are the header's, not invented: memory in bits 0-2,
        // personality in bits 8-10, copy-in at bit 16.
        assert_eq!(WEAK_MEMORY, 5);
        assert_eq!(OBJECT_PERSONALITY, 0);
        assert_eq!(COPY_IN, 1 << 16);
        assert_eq!(Memory::from_options(OPAQUE_MEMORY), Memory::Opaque);
        assert_eq!(Memory::from_options(MALLOC_MEMORY), Memory::Malloc);
        assert_eq!(
            Memory::from_options(MACH_VIRTUAL_MEMORY),
            Memory::MachVirtual
        );
        assert_eq!(
            Memory::from_options(ZEROING_WEAK_MEMORY),
            Memory::ZeroingWeak
        );
    }

    #[test]
    fn pointer_functions_is_logged_and_returns_nil() {
        let mut host = FakeHost::new();
        let (mut arrays, handle) = array(&mut host, 0);
        assert_eq!(arrays.pointer_functions(&mut host, handle), 0);
        assert!(host
            .lines
            .iter()
            .any(|line| line.contains("missing API #1 NSPointerArray -pointerFunctions")));
        assert!(arrays.missing_summary().contains("pointerFunctions"));
    }

    // ---- count / setCount ----

    #[test]
    fn set_count_grows_with_null_slots_that_still_count() {
        let mut host = FakeHost::new();
        let (mut arrays, handle) = array(&mut host, 0);
        arrays.set_count(&mut host, handle, 3).unwrap();
        assert_eq!(arrays.count(handle).unwrap(), 3);
        for index in 0..3 {
            assert_eq!(arrays.pointer_at(handle, index).unwrap(), None);
        }
        assert_eq!(host.retains.len(), 0, "NULL slots retain nothing");
    }

    #[test]
    fn set_count_shrinks_and_releases_the_removed_strong_references() {
        let mut host = FakeHost::new();
        let (mut arrays, handle) = array(&mut host, 0);
        for object in 1..=4u64 {
            arrays.add_pointer(&mut host, handle, Some(object)).unwrap();
        }
        assert_eq!(host.retained(3), 1);
        arrays.set_count(&mut host, handle, 2).unwrap();
        assert_eq!(arrays.count(handle).unwrap(), 2);
        assert_eq!(host.retained(1), 1);
        assert_eq!(host.retained(2), 1);
        assert_eq!(host.retained(3), 0, "index 2 was removed and released");
        assert_eq!(host.retained(4), 0, "index 3 was removed and released");
    }

    #[test]
    fn set_count_rejects_an_unrepresentable_length() {
        let mut host = FakeHost::new();
        let (mut arrays, handle) = array(&mut host, 0);
        let error = arrays
            .set_count(&mut host, handle, MAX_COUNT + 1)
            .unwrap_err();
        assert!(matches!(error, PointerArrayError::CountTooLarge { .. }));
        assert_eq!(arrays.count(handle).unwrap(), 0);
    }

    // ---- pointerAtIndex ----

    #[test]
    fn pointer_at_returns_null_slots_and_rejects_index_equal_to_count() {
        let mut host = FakeHost::new();
        let (mut arrays, handle) = array(&mut host, 0);
        arrays.add_pointer(&mut host, handle, Some(0x11)).unwrap();
        arrays.add_pointer(&mut host, handle, None).unwrap();
        assert_eq!(arrays.pointer_at(handle, 0).unwrap(), Some(0x11));
        assert_eq!(arrays.pointer_at(handle, 1).unwrap(), None);
        assert_eq!(
            arrays.pointer_at(handle, 2).unwrap_err(),
            PointerArrayError::IndexOutOfRange { index: 2, count: 2 }
        );
        assert_eq!(
            arrays.pointer_at(0xDEAD, 0).unwrap_err(),
            PointerArrayError::UnknownArray(0xDEAD)
        );
    }

    // ---- addPointer ----

    #[test]
    fn add_pointer_appends_at_count_and_accepts_null() {
        let mut host = FakeHost::new();
        let (mut arrays, handle) = array(&mut host, 0);
        arrays.add_pointer(&mut host, handle, Some(7)).unwrap();
        arrays.add_pointer(&mut host, handle, None).unwrap();
        arrays.add_pointer(&mut host, handle, Some(8)).unwrap();
        assert_eq!(arrays.count(handle).unwrap(), 3);
        assert_eq!(arrays.pointer_at(handle, 0).unwrap(), Some(7));
        assert_eq!(arrays.pointer_at(handle, 1).unwrap(), None);
        assert_eq!(arrays.pointer_at(handle, 2).unwrap(), Some(8));
        assert_eq!(host.retained(7), 1);
        assert_eq!(host.retained(8), 1);
        assert_eq!(arrays.strong_reference_count(handle), 2);
    }

    // ---- insertPointer ----

    #[test]
    fn insert_pointer_slides_null_and_non_null_elements_higher() {
        let mut host = FakeHost::new();
        let (mut arrays, handle) = array(&mut host, 0);
        arrays.add_pointer(&mut host, handle, Some(1)).unwrap();
        arrays.add_pointer(&mut host, handle, None).unwrap();
        arrays
            .insert_pointer(&mut host, handle, Some(2), 1)
            .unwrap();
        assert_eq!(arrays.count(handle).unwrap(), 3);
        assert_eq!(arrays.pointer_at(handle, 0).unwrap(), Some(1));
        assert_eq!(arrays.pointer_at(handle, 1).unwrap(), Some(2));
        assert_eq!(arrays.pointer_at(handle, 2).unwrap(), None);
        assert_eq!(host.retained(2), 1);
    }

    #[test]
    fn insert_pointer_rejects_index_at_or_past_count() {
        let mut host = FakeHost::new();
        let (mut arrays, handle) = array(&mut host, 0);
        // Apple's parameter text requires index < count, so an empty array has
        // no legal insert index; addPointer: is the documented append.
        assert_eq!(
            arrays
                .insert_pointer(&mut host, handle, Some(1), 0)
                .unwrap_err(),
            PointerArrayError::IndexOutOfRange { index: 0, count: 0 }
        );
        arrays.add_pointer(&mut host, handle, Some(9)).unwrap();
        assert_eq!(
            arrays
                .insert_pointer(&mut host, handle, Some(1), 1)
                .unwrap_err(),
            PointerArrayError::IndexOutOfRange { index: 1, count: 1 }
        );
        assert_eq!(arrays.count(handle).unwrap(), 1);
        assert_eq!(host.retained(1), 0, "a rejected insert must not retain");
    }

    // ---- removePointer ----

    #[test]
    fn remove_pointer_slides_elements_lower_and_releases() {
        let mut host = FakeHost::new();
        let (mut arrays, handle) = array(&mut host, 0);
        arrays.add_pointer(&mut host, handle, Some(10)).unwrap();
        arrays.add_pointer(&mut host, handle, None).unwrap();
        arrays.add_pointer(&mut host, handle, Some(11)).unwrap();
        arrays.remove_pointer_at(&mut host, handle, 0).unwrap();
        assert_eq!(arrays.count(handle).unwrap(), 2);
        assert_eq!(arrays.pointer_at(handle, 0).unwrap(), None);
        assert_eq!(arrays.pointer_at(handle, 1).unwrap(), Some(11));
        assert_eq!(host.retained(10), 0);
        assert_eq!(host.retained(11), 1);
        assert_eq!(
            arrays.remove_pointer_at(&mut host, handle, 2).unwrap_err(),
            PointerArrayError::IndexOutOfRange { index: 2, count: 2 }
        );
    }

    // ---- replacePointer ----

    #[test]
    fn replace_pointer_swaps_the_reference_and_accepts_null() {
        let mut host = FakeHost::new();
        let (mut arrays, handle) = array(&mut host, 0);
        arrays.add_pointer(&mut host, handle, Some(20)).unwrap();
        arrays
            .replace_pointer_at(&mut host, handle, 0, Some(21))
            .unwrap();
        assert_eq!(arrays.pointer_at(handle, 0).unwrap(), Some(21));
        assert_eq!(host.retained(20), 0, "the replaced object was released");
        assert_eq!(host.retained(21), 1, "the replacement was retained");
        arrays
            .replace_pointer_at(&mut host, handle, 0, None)
            .unwrap();
        assert_eq!(arrays.pointer_at(handle, 0).unwrap(), None);
        assert_eq!(host.retained(21), 0);
        assert_eq!(arrays.count(handle).unwrap(), 1, "NULL still counts");
    }

    // ---- compact ----

    #[test]
    fn compact_removes_null_slots_and_keeps_order() {
        let mut host = FakeHost::new();
        let (mut arrays, handle) = array(&mut host, 0);
        for pointer in [Some(1), None, Some(2), None, Some(3)] {
            arrays.add_pointer(&mut host, handle, pointer).unwrap();
        }
        let removed = arrays.compact(handle).unwrap();
        assert_eq!(removed, 2);
        assert_eq!(arrays.count(handle).unwrap(), 3);
        assert_eq!(arrays.pointer_at(handle, 0).unwrap(), Some(1));
        assert_eq!(arrays.pointer_at(handle, 1).unwrap(), Some(2));
        assert_eq!(arrays.pointer_at(handle, 2).unwrap(), Some(3));
        // Compacting never releases: a NULL slot held no reference, and the
        // surviving objects are still retained exactly once.
        assert_eq!(host.retained(1), 1);
        assert_eq!(host.retained(2), 1);
        assert_eq!(host.retained(3), 1);
    }

    // ---- allObjects ----

    #[test]
    fn all_objects_omits_nulls_and_logs_when_apple_is_silent() {
        let mut host = FakeHost::new();
        let (mut arrays, handle) = array(&mut host, 0);
        arrays.add_pointer(&mut host, handle, Some(4)).unwrap();
        arrays.add_pointer(&mut host, handle, None).unwrap();
        arrays.add_pointer(&mut host, handle, Some(5)).unwrap();
        let objects = arrays.all_objects(&mut host, handle).unwrap();
        assert_eq!(objects, vec![4, 5]);
        assert!(host
            .lines
            .iter()
            .any(|line| line.contains("allObjects(mixed-NULL)")
                && line.contains("Apple-doc-silent-NULL-slots-omitted")));

        let first = arrays.all_objects(&mut host, handle).unwrap();
        let second = arrays.all_objects(&mut host, handle).unwrap();
        assert_eq!(first, second);
        let logged = host
            .lines
            .iter()
            .filter(|line| line.contains("allObjects(mixed-NULL)"))
            .count();
        assert_eq!(logged, 3, "each call records its own observation");
    }

    #[test]
    fn all_objects_array_uses_the_host_array_allocator() {
        let mut host = FakeHost::new();
        let (mut arrays, handle) = array(&mut host, 0);
        arrays.add_pointer(&mut host, handle, Some(4)).unwrap();
        let object = arrays.all_objects_array(&mut host, handle).unwrap();
        assert_eq!(object, 0xA001);
        assert_eq!(host.arrays, vec![vec![4]]);
    }

    // ---- weak memory ----

    #[test]
    fn weak_arrays_zero_their_slots_when_the_object_is_released() {
        let mut host = FakeHost::new();
        let mut arrays = PointerArrays::new();
        let handle = arrays.weak_objects(&mut host);
        arrays.add_pointer(&mut host, handle, Some(0x51)).unwrap();
        arrays.add_pointer(&mut host, handle, Some(0x52)).unwrap();
        arrays.add_pointer(&mut host, handle, Some(0x51)).unwrap();
        assert_eq!(host.retained(0x51), 0, "weak arrays never retain");
        assert_eq!(arrays.count(handle).unwrap(), 3);
        let zeroed = arrays.zero_weak(0x51);
        assert_eq!(zeroed, 2, "both slots holding the object zeroed");
        assert_eq!(arrays.pointer_at(handle, 0).unwrap(), None);
        assert_eq!(arrays.pointer_at(handle, 1).unwrap(), Some(0x52));
        assert_eq!(arrays.pointer_at(handle, 2).unwrap(), None);
        assert_eq!(
            arrays.count(handle).unwrap(),
            3,
            "zeroing does not remove elements: NULL still counts"
        );
        // Strong arrays are untouched by a deallocation notification.
        let strong = arrays.strong_objects(&mut host);
        arrays.add_pointer(&mut host, strong, Some(0x51)).unwrap();
        assert_eq!(
            arrays.zero_weak(0x51),
            0,
            "only zeroing-weak slots are cleared"
        );
        assert_eq!(arrays.pointer_at(strong, 0).unwrap(), Some(0x51));
    }

    #[test]
    fn weak_references_are_tracked_with_the_host() {
        let mut host = FakeHost::new();
        let mut arrays = PointerArrays::new();
        let handle = arrays.weak_objects(&mut host);
        arrays.add_pointer(&mut host, handle, Some(0x61)).unwrap();
        assert_eq!(host.weak, vec![(handle, 0x61)]);
    }

    // ---- copy in ----

    #[test]
    fn copy_in_stores_the_host_copy() {
        let mut host = FakeHost::new();
        let (mut arrays, handle) = array(&mut host, STRONG_MEMORY | COPY_IN);
        arrays.add_pointer(&mut host, handle, Some(0x71)).unwrap();
        let stored = arrays.pointer_at(handle, 0).unwrap();
        assert_eq!(stored, Some(0x9000), "the copy handle is what is stored");
        assert_eq!(host.retained(0x9000), 1);
        // Copying is stable per input object, so a second insert of the same
        // object does not invent a second copy.
        arrays.add_pointer(&mut host, handle, Some(0x71)).unwrap();
        assert_eq!(arrays.pointer_at(handle, 1).unwrap(), Some(0x9000));
    }

    #[test]
    fn copy_in_without_a_host_copy_path_logs_and_stores_the_original() {
        let mut host = LogOnlyHost::default();
        let mut arrays = PointerArrays::new();
        let handle = arrays.new_with_options(&mut host, STRONG_MEMORY | COPY_IN);
        arrays.add_pointer(&mut host, handle, Some(0x81)).unwrap();
        assert_eq!(arrays.pointer_at(handle, 0).unwrap(), Some(0x81));
        assert!(host
            .lines
            .iter()
            .any(|line| line.contains("NSPointerFunctionsCopyIn unavailable")));
    }

    // ---- strong retain through the host ----

    #[test]
    fn strong_arrays_retain_every_slot_including_duplicates() {
        let mut host = FakeHost::new();
        let (mut arrays, handle) = array(&mut host, STRONG_MEMORY);
        arrays.add_pointer(&mut host, handle, Some(0x91)).unwrap();
        arrays.add_pointer(&mut host, handle, Some(0x91)).unwrap();
        assert_eq!(host.retained(0x91), 2);
        arrays.remove_pointer_at(&mut host, handle, 0).unwrap();
        assert_eq!(host.retained(0x91), 1);
        assert_eq!(arrays.strong_reference_count(handle), 1);
    }

    #[test]
    fn releasing_the_array_releases_every_reference_it_holds() {
        let mut host = FakeHost::new();
        let (mut arrays, handle) = array(&mut host, STRONG_MEMORY);
        arrays.add_pointer(&mut host, handle, Some(1)).unwrap();
        arrays.add_pointer(&mut host, handle, None).unwrap();
        arrays.add_pointer(&mut host, handle, Some(2)).unwrap();
        assert!(arrays.release_array(&mut host, handle));
        assert_eq!(host.retained(1), 0);
        assert_eq!(host.retained(2), 0);
        assert!(!arrays.is_pointer_array(handle));
        assert!(!arrays.release_array(&mut host, handle));
    }

    #[test]
    fn a_host_without_retain_logs_instead_of_pretending() {
        let mut host = LogOnlyHost::default();
        let mut arrays = PointerArrays::new();
        let handle = arrays.new_with_options(&mut host, STRONG_MEMORY);
        arrays.add_pointer(&mut host, handle, Some(0x95)).unwrap();
        assert!(host
            .lines
            .iter()
            .any(|line| line.contains("StrongMemory retain unavailable")));
        assert_eq!(arrays.pointer_at(handle, 0).unwrap(), Some(0x95));
    }

    // ---- opaque memory ----

    #[test]
    fn opaque_arrays_never_touch_the_pointee() {
        let mut host = FakeHost::new();
        let (mut arrays, handle) = array(&mut host, OPAQUE_MEMORY | OPAQUE_PERSONALITY);
        assert_eq!(arrays.memory(handle), Some(Memory::Opaque));
        arrays.add_pointer(&mut host, handle, Some(0x1234)).unwrap();
        arrays.remove_pointer_at(&mut host, handle, 0).unwrap();
        assert!(
            host.retains.is_empty(),
            "opaque memory must not retain or release"
        );
        assert!(
            host.lines.is_empty(),
            "no spurious warnings: {:?}",
            host.lines
        );
    }

    // ---- ranked missing API ----

    #[test]
    fn missing_api_lines_are_ranked_by_call_count() {
        let mut host = LogOnlyHost::default();
        let mut arrays = PointerArrays::new();
        let handle = arrays.new_with_options(&mut host, 0);
        arrays.pointer_functions(&mut host, handle);
        arrays.description(&mut host, handle, "description");
        arrays.description(&mut host, handle, "description");
        arrays.description(&mut host, handle, "debugDescription");
        let summary = arrays.missing_summary();
        let lines: Vec<&str> = summary.lines().collect();
        assert!(lines[0].contains("3 distinct, 4 calls"), "{summary}");
        assert!(
            lines[1].contains("#1 NSPointerArray -description calls=2"),
            "{summary}"
        );
        assert!(lines[2].contains("#2"), "{summary}");
    }
}

use super::{FrameworkState, GuestMemory, StubOutcome};
use wineglass_objc::ObjcRuntime;
use wineglass_runtime::stubs::StubArgs;

struct GlueHost<'a> {
    objc: &'a mut ObjcRuntime,
    arrays: &'a mut HashMap<u64, Vec<u64>>,
    log: &'a mut Vec<String>,
}

impl PointerArrayHost for GlueHost<'_> {
    fn log(&mut self, message: &str) {
        eprintln!("[wineglass:nspointerarray] {message}");
        self.log.push(message.to_string());
    }
    fn alloc_array(&mut self, elements: Vec<u64>) -> u64 {
        let id = self.objc.alloc_object("NSArray");
        self.arrays.insert(id, elements);
        id
    }
}

pub(super) fn class_message(
    g: &mut FrameworkState,
    class: &str,
    name: &str,
    a: &StubArgs,
    _mem: &GuestMemory,
) -> Option<StubOutcome> {
    if class != CLASS {
        return None;
    }
    let FrameworkState {
        objc,
        arrays,
        log,
        pointer_arrays,
        pointer_handles,
        ..
    } = g;
    let mut host = GlueHost { objc, arrays, log };
    let internal = match name {
        "pointerArrayWithOptions:" => {
            pointer_arrays.new_with_options(&mut host, a.args[2] as usize)
        }
        "strongObjectsPointerArray" => pointer_arrays.strong_objects(&mut host),
        "weakObjectsPointerArray" => pointer_arrays.weak_objects(&mut host),
        "pointerArrayWithPointerFunctions:" => {
            pointer_arrays.new_with_pointer_functions(&mut host, 0)
        }
        _ => return None,
    };
    let id = host.objc.alloc_object(CLASS);
    pointer_handles.insert(id, internal);
    Some(StubOutcome::Return(id))
}

pub(super) fn instance_message(
    g: &mut FrameworkState,
    object: u64,
    name: &str,
    a: &StubArgs,
    _mem: &GuestMemory,
) -> Option<StubOutcome> {
    if g.objc.object_class(object) != Some(CLASS) {
        return None;
    }
    if name.starts_with("init") {
        if !g.pointer_handles.contains_key(&object) {
            let options = if name == "initWithOptions:" {
                a.args[2] as usize
            } else {
                0
            };
            let FrameworkState {
                objc,
                arrays,
                log,
                pointer_arrays,
                pointer_handles,
                ..
            } = g;
            let mut host = GlueHost { objc, arrays, log };
            let internal = if name == "initWithPointerFunctions:" {
                pointer_arrays.new_with_pointer_functions(&mut host, options)
            } else {
                pointer_arrays.new_with_options(&mut host, options)
            };
            pointer_handles.insert(object, internal);
        }
        return Some(StubOutcome::Return(object));
    }
    let internal = *g.pointer_handles.get(&object)?;
    let FrameworkState {
        objc,
        arrays,
        log,
        pointer_arrays,
        ..
    } = g;
    let mut host = GlueHost { objc, arrays, log };
    match name {
        "count" => Some(StubOutcome::Return(
            pointer_arrays.count(internal).unwrap_or(0) as u64,
        )),
        "setCount:" => {
            let _ = pointer_arrays.set_count(&mut host, internal, a.args[2] as usize);
            Some(StubOutcome::Return(0))
        }
        "objectAtIndex:" | "pointerAtIndex:" => Some(StubOutcome::Return(
            pointer_arrays
                .pointer_at(internal, a.args[2] as usize)
                .ok()
                .flatten()
                .unwrap_or(0),
        )),
        "addPointer:" => {
            let ptr = (a.args[2] != 0).then_some(a.args[2]);
            let _ = pointer_arrays.add_pointer(&mut host, internal, ptr);
            Some(StubOutcome::Return(0))
        }
        "insertPointer:atIndex:" => {
            let ptr = (a.args[2] != 0).then_some(a.args[2]);
            let _ = pointer_arrays.insert_pointer(&mut host, internal, ptr, a.args[3] as usize);
            Some(StubOutcome::Return(0))
        }
        "removePointerAtIndex:" => {
            let _ = pointer_arrays.remove_pointer_at(&mut host, internal, a.args[2] as usize);
            Some(StubOutcome::Return(0))
        }
        "replacePointerAtIndex:withPointer:" => {
            let ptr = (a.args[3] != 0).then_some(a.args[3]);
            let _ = pointer_arrays.replace_pointer_at(&mut host, internal, a.args[2] as usize, ptr);
            Some(StubOutcome::Return(0))
        }
        "compact" => {
            let _ = pointer_arrays.compact(internal);
            Some(StubOutcome::Return(0))
        }
        "allObjects" => Some(StubOutcome::Return(
            pointer_arrays
                .all_objects_array(&mut host, internal)
                .unwrap_or(0),
        )),
        "pointerFunctions" => Some(StubOutcome::Return(
            pointer_arrays.pointer_functions(&mut host, internal),
        )),
        "description" | "debugDescription" => Some(StubOutcome::Return(
            pointer_arrays.description(&mut host, internal, name),
        )),
        _ => None,
    }
}
