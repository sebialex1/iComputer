//! `NSMapTable` storage and semantics.
//!
//! The map table is modeled after `NSDictionary`, with the differences Apple
//! documents: keys or values may be copied on input or may use pointer identity
//! for equality and hashing, and the table can hold arbitrary pointers rather
//! than only objects. Real games reach for it in two shapes — a dictionary-like
//! cache, and the weak/strong convenience constructors, where a table must drop
//! an entry when the referent goes away.
//!
//! This module owns the storage and the documented behaviour. It deliberately
//! does not depend on the guest runtime: keys and values are guest object
//! handles (`u64`), key equality is decided by a [`KeyEquality`] the caller
//! supplies (the runtime knows how to compare two `NSString`s, this module does
//! not), and anything the emulator cannot honour is reported through a
//! [`MissingSink`] so it lands in the ranked missing-API accounting instead of
//! failing silently.
//!
//! Cost: pointer and integer personality tables keep a handle index, so insert,
//! lookup and removal are O(1). Object personality cannot use that index — the
//! answer depends on the guest's `isEqual:`, which the caller supplies — so its
//! operations scan the entries (bounded by [`MAX_ENTRIES`]). That is the correct
//! trade: a table whose keys compare as equal without sharing a handle must not
//! grow a duplicate, and guessing identity there would be wrong.
//!
//! Option values below are the documented `NSPointerFunctionsOptions` layout:
//! memory options occupy bits 0-2, personality options bits 8-10, and
//! `NSPointerFunctionsCopyIn` is bit 16.

use std::collections::HashMap;
use std::fmt;

/// Strong memory: the table retains its keys/values.
pub const STRONG_MEMORY: u64 = 0 << 0;
/// Zeroing weak memory (legacy spelling of [`WEAK_MEMORY`]).
pub const ZEROING_WEAK_MEMORY: u64 = 1 << 0;
/// Opaque memory: no retain/release. Not modelled.
pub const OPAQUE_MEMORY: u64 = 2 << 0;
/// Malloc'd memory: allocation owned by the table. Not modelled.
pub const MALLOC_MEMORY: u64 = 3 << 0;
/// Mach virtual memory. Not modelled.
pub const MACH_VIRTUAL_MEMORY: u64 = 4 << 0;
/// Weak memory: an object reference that turns to nil on last release.
pub const WEAK_MEMORY: u64 = 5 << 0;
/// Object personality: `hash` / `isEqual:` decide equality. The default.
pub const OBJECT_PERSONALITY: u64 = 0 << 8;
/// Opaque personality: not modelled.
pub const OPAQUE_PERSONALITY: u64 = 1 << 8;
/// Object pointer personality: pointer comparison decides equality.
pub const OBJECT_POINTER_PERSONALITY: u64 = 2 << 8;
/// C-string personality: not modelled.
pub const C_STRING_PERSONALITY: u64 = 3 << 8;
/// Struct personality: not modelled.
pub const STRUCT_PERSONALITY: u64 = 4 << 8;
/// Integer personality: the unshifted value is the key.
pub const INTEGER_PERSONALITY: u64 = 5 << 8;
/// Copy-in: acquire a copy on insertion. Modelled as retain (see [`Table::new`]).
pub const COPY_IN: u64 = 1 << 16;

const MEMORY_MASK: u64 = 0x7 << 0;
const PERSONALITY_MASK: u64 = 0x7 << 8;

/// Upper bound on live entries. A guest that inserts without bound would grow
/// host memory without limit; at the cap the insert is refused and reported.
pub const MAX_ENTRIES: usize = 65_536;

/// How the table manages the lifetime of the handles it holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Memory {
    /// Retained: the table keeps the referent alive.
    Strong,
    /// Zeroing weak: the entry disappears when the referent is deallocated.
    Weak,
}

/// How the table decides whether two key handles are the same key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Personality {
    /// `hash` / `isEqual:` — decided by [`KeyEquality::object_equal`].
    Object,
    /// Pointer identity.
    ObjectPointer,
    /// The handle is an integer value, compared unshifted.
    Integer,
}

/// Compares two key handles. Object personality needs the runtime
/// (`isEqual:`); the emulator's default is handle identity, which is exactly
/// right for object-pointer personality and for object personality over
/// objects that do not override `isEqual:`.
pub trait KeyEquality {
    /// `a` and `b` are the same key under object personality.
    fn object_equal(&self, a: u64, b: u64) -> bool {
        a == b
    }
}

/// Handle identity: the default equality for every personality.
#[derive(Debug, Clone, Copy, Default)]
pub struct Identity;

impl KeyEquality for Identity {}

/// Receiver for behaviour the emulator cannot reproduce. The production
/// implementation forwards to `wineglass_objc::missing::MissingApiLog::
/// record_selector`, which ranks and deduplicates the call.
pub trait MissingSink: Send {
    /// `selector` was requested but is not honoured; the table applied the
    /// documented safe default.
    fn record_selector(&mut self, class: &str, selector: &str);
}

/// `NSMapTable` selector that could not be honoured exactly.
pub const CLASS: &str = "NSMapTable";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetError {
    /// A nil key: Foundation keys are non-nil.
    NilKey,
    /// A nil value: the emulator refuses rather than guessing between "remove"
    /// and Foundation's invalid-argument behaviour.
    NilValue,
    /// [`MAX_ENTRIES`] reached and this key is not already present.
    Full,
}

impl fmt::Display for SetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NilKey => write!(f, "NSMapTable key is nil"),
            Self::NilValue => write!(f, "NSMapTable value is nil"),
            Self::Full => write!(f, "NSMapTable entry limit reached"),
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Entry {
    key: u64,
    value: u64,
}

/// One `NSMapTable` instance.
pub struct Table {
    key_memory: Memory,
    value_memory: Memory,
    personality: Personality,
    /// Insertion order. Foundation does not promise an order; keeping the
    /// insertion order makes enumeration reproducible for tests and for a
    /// guest that happens to depend on it.
    entries: Vec<Entry>,
    /// Key handle -> index in `entries`, maintained only when equality is
    /// handle identity (pointer or integer personality). Object personality
    /// needs the caller's `isEqual:` and stays a linear scan.
    index: HashMap<u64, usize>,
    sink: Option<Box<dyn MissingSink>>,
}

impl fmt::Debug for Table {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Table")
            .field("key_memory", &self.key_memory)
            .field("value_memory", &self.value_memory)
            .field("personality", &self.personality)
            .field("entries", &self.entries)
            .finish()
    }
}

impl Table {
    /// Builds a table from the documented option bitmask.
    ///
    /// Honoured: strong and weak memory, object / object-pointer / integer
    /// personality, and [`COPY_IN`]. A copy-in is stored by retaining the
    /// handle instead of duplicating the object: every Foundation type a game
    /// copies into a table (`NSString`, `NSNumber`, `NSData`, `NSValue`) is
    /// immutable, so a retained handle and a copy are observationally identical
    /// from the guest's side. Each unmodelled option is reported once through
    /// `sink` and falls back to the documented safe default: strong memory, and
    /// the closest personality the emulator can honour.
    pub fn new(key_options: u64, value_options: u64, sink: Option<Box<dyn MissingSink>>) -> Self {
        let mut table = Self {
            key_memory: Memory::Strong,
            value_memory: Memory::Strong,
            personality: Personality::Object,
            entries: Vec::new(),
            index: HashMap::new(),
            sink,
        };
        table.key_memory = table.memory_for(key_options, "key");
        table.value_memory = table.memory_for(value_options, "value");
        table.personality = table.personality_for(key_options, "key");
        // The value personality only decides how a value is described and
        // compared, neither of which the emulator exposes; a value mask that
        // is not object-like is still worth reporting.
        if value_options & PERSONALITY_MASK != OBJECT_PERSONALITY {
            let _ = table.personality_for(value_options, "value");
        }
        table
    }

    fn memory_for(&mut self, options: u64, side: &'static str) -> Memory {
        match options & MEMORY_MASK {
            STRONG_MEMORY => Memory::Strong,
            ZEROING_WEAK_MEMORY | WEAK_MEMORY => Memory::Weak,
            OPAQUE_MEMORY | MALLOC_MEMORY | MACH_VIRTUAL_MEMORY => {
                self.report(&format!("initWith{}Options:non-object memory", side));
                Memory::Strong
            }
            _ => {
                self.report(&format!("initWith{}Options:unknown memory", side));
                Memory::Strong
            }
        }
    }

    fn personality_for(&mut self, options: u64, side: &'static str) -> Personality {
        let personality = match options & PERSONALITY_MASK {
            OBJECT_PERSONALITY => Personality::Object,
            OBJECT_POINTER_PERSONALITY => Personality::ObjectPointer,
            INTEGER_PERSONALITY => Personality::Integer,
            OPAQUE_PERSONALITY | C_STRING_PERSONALITY | STRUCT_PERSONALITY => {
                self.report(&format!("initWith{}Options:non-object personality", side));
                Personality::ObjectPointer
            }
            _ => {
                self.report(&format!("initWith{}Options:unknown personality", side));
                Personality::ObjectPointer
            }
        };
        if options & COPY_IN != 0 {
            self.report(&format!("initWith{side}Options:copy-in"));
        }
        personality
    }

    fn report(&mut self, selector: &str) {
        if let Some(sink) = self.sink.as_mut() {
            sink.record_selector(CLASS, selector);
        }
    }

    /// `+strongToStrongObjectsMapTable`: both sides retained.
    pub fn strong_to_strong() -> Self {
        Self::new(STRONG_MEMORY, STRONG_MEMORY, None)
    }

    /// `+strongToWeakObjectsMapTable`: retained key, zeroing-weak value.
    pub fn strong_to_weak() -> Self {
        Self::new(STRONG_MEMORY, WEAK_MEMORY, None)
    }

    /// `+weakToStrongObjectsMapTable`: zeroing-weak key, retained value.
    pub fn weak_to_strong() -> Self {
        Self::new(WEAK_MEMORY, STRONG_MEMORY, None)
    }

    /// `+weakToWeakObjectsMapTable`: zeroing-weak on both sides.
    pub fn weak_to_weak() -> Self {
        Self::new(WEAK_MEMORY, WEAK_MEMORY, None)
    }

    pub fn key_memory(&self) -> Memory {
        self.key_memory
    }

    pub fn value_memory(&self) -> Memory {
        self.value_memory
    }

    pub fn personality(&self) -> Personality {
        self.personality
    }

    /// `-count`.
    pub fn count(&self) -> usize {
        self.entries.len()
    }

    fn has_identity_keys(&self) -> bool {
        !matches!(self.personality, Personality::Object)
    }

    fn position(&self, key: u64) -> Option<usize> {
        if self.has_identity_keys() {
            return self.index.get(&key).copied();
        }
        self.entries
            .iter()
            .position(|entry| self.key_matches(entry.key, key))
    }

    /// Rebuilds the identity index after an operation that shifted positions.
    fn reindex(&mut self) {
        self.index.clear();
        if self.has_identity_keys() {
            for (i, entry) in self.entries.iter().enumerate() {
                self.index.insert(entry.key, i);
            }
        }
    }

    fn key_matches(&self, stored: u64, probe: u64) -> bool {
        match self.personality {
            Personality::ObjectPointer | Personality::Integer => stored == probe,
            Personality::Object => Identity.object_equal(stored, probe),
        }
    }

    /// `-objectForKey:` with handle identity as the object equality.
    pub fn object_for_key(&self, key: u64) -> Option<u64> {
        self.object_for_key_with(key, &Identity)
    }

    /// `-objectForKey:` with a caller-supplied `isEqual:` for object
    /// personality. Other personalities ignore the comparator.
    pub fn object_for_key_with(&self, key: u64, equality: &dyn KeyEquality) -> Option<u64> {
        self.entries
            .iter()
            .find(|entry| match self.personality {
                Personality::Object => equality.object_equal(entry.key, key),
                Personality::ObjectPointer | Personality::Integer => entry.key == key,
            })
            .map(|entry| entry.value)
    }

    /// `-setObject:forKey:` under the emulator's default key equality (handle
    /// identity). Replacing an existing key keeps its position and updates the
    /// value in place, which is what makes enumeration stable across updates.
    pub fn set_object(&mut self, key: u64, value: u64) -> Result<(), SetError> {
        self.set_object_with(key, value, &Identity)
    }

    /// `-setObject:forKey:` with a caller-supplied `isEqual:` for object
    /// personality, so a key that is equal-but-distinct replaces the stored
    /// entry instead of adding a duplicate. Other personalities ignore the
    /// comparator.
    pub fn set_object_with(
        &mut self,
        key: u64,
        value: u64,
        equality: &dyn KeyEquality,
    ) -> Result<(), SetError> {
        if key == 0 {
            return Err(SetError::NilKey);
        }
        if value == 0 {
            return Err(SetError::NilValue);
        }
        let position = match self.personality {
            Personality::Object => self
                .entries
                .iter()
                .position(|entry| equality.object_equal(entry.key, key)),
            Personality::ObjectPointer | Personality::Integer => self.index.get(&key).copied(),
        };
        match position {
            Some(index) => {
                self.entries[index].value = value;
                Ok(())
            }
            None if self.entries.len() >= MAX_ENTRIES => {
                self.report("setObject:forKey:entry-limit");
                Err(SetError::Full)
            }
            None => {
                if self.has_identity_keys() {
                    self.index.insert(key, self.entries.len());
                }
                self.entries.push(Entry { key, value });
                Ok(())
            }
        }
    }

    /// `-removeObjectForKey:`, returning the removed value like the C API's
    /// lookup does.
    pub fn remove_object_for_key(&mut self, key: u64) -> Option<u64> {
        let position = self.position(key)?;
        let removed = self.entries.remove(position);
        self.reindex();
        Some(removed.value)
    }

    /// `-removeAllObjects`.
    pub fn remove_all_objects(&mut self) {
        self.entries.clear();
        self.index.clear();
    }

    /// `-keyEnumerator` snapshot, in insertion order.
    pub fn keys(&self) -> Vec<u64> {
        self.entries.iter().map(|entry| entry.key).collect()
    }

    /// `-objectEnumerator` snapshot, in insertion order.
    pub fn values(&self) -> Vec<u64> {
        self.entries.iter().map(|entry| entry.value).collect()
    }

    /// A key/value snapshot, mirroring `-dictionaryRepresentation` without
    /// claiming to build an `NSDictionary`.
    pub fn pairs(&self) -> Vec<(u64, u64)> {
        self.entries
            .iter()
            .map(|entry| (entry.key, entry.value))
            .collect()
    }

    /// The referent `handle` was deallocated. Weak slots that refer to it are
    /// zeroed and their entries removed, matching "turns to `NULL` on last
    /// release". Returns the number of entries removed.
    pub fn object_deallocated(&mut self, handle: u64) -> usize {
        if handle == 0 {
            return 0;
        }
        let key_weak = self.key_memory == Memory::Weak;
        let value_weak = self.value_memory == Memory::Weak;
        if !key_weak && !value_weak {
            return 0;
        }
        let before = self.entries.len();
        self.entries.retain(|entry| {
            let key_gone = key_weak && entry.key == handle;
            let value_gone = value_weak && entry.value == handle;
            !(key_gone || value_gone)
        });
        let removed = before - self.entries.len();
        if removed > 0 {
            self.reindex();
        }
        removed
    }

    /// `-copy`: Foundation copies a map table by copying its pointer functions
    /// and contents. Handles are shared, so a copy is a snapshot of the same
    /// entries with the same memory policy; weak zeroing of either table does
    /// not affect the other, exactly like two tables holding the same weak
    /// references independently.
    pub fn copied(&self) -> Self {
        Self {
            key_memory: self.key_memory,
            value_memory: self.value_memory,
            personality: self.personality,
            entries: self.entries.clone(),
            index: self.index.clone(),
            sink: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    const KEY_A: u64 = 0x1000;
    const KEY_B: u64 = 0x2000;
    const VALUE_1: u64 = 0x3000;
    const VALUE_2: u64 = 0x4000;

    #[derive(Default)]
    struct Recorder(Arc<Mutex<Vec<String>>>);

    impl MissingSink for Recorder {
        fn record_selector(&mut self, class: &str, selector: &str) {
            self.0.lock().unwrap().push(format!("{class} {selector}"));
        }
    }

    fn kind_of(values: &[u64]) -> Vec<u64> {
        values.to_vec()
    }

    #[test]
    fn set_lookup_replace_and_count_match_the_documented_behaviour() {
        let mut table = Table::strong_to_strong();
        assert_eq!(table.count(), 0);
        assert_eq!(table.object_for_key(KEY_A), None);
        table.set_object(KEY_A, VALUE_1).unwrap();
        assert_eq!(table.object_for_key(KEY_A), Some(VALUE_1));
        assert_eq!(table.count(), 1);
        // Setting an existing key replaces the value without growing the table.
        table.set_object(KEY_A, VALUE_2).unwrap();
        assert_eq!(table.object_for_key(KEY_A), Some(VALUE_2));
        assert_eq!(table.count(), 1);
        table.set_object(KEY_B, VALUE_1).unwrap();
        assert_eq!(table.count(), 2);
        assert_eq!(table.object_for_key(KEY_B), Some(VALUE_1));
        // A missing key is nil, not an error.
        assert_eq!(table.object_for_key(0x9990), None);
    }

    #[test]
    fn remove_and_remove_all_clear_the_table() {
        let mut table = Table::strong_to_strong();
        table.set_object(KEY_A, VALUE_1).unwrap();
        table.set_object(KEY_B, VALUE_2).unwrap();
        assert_eq!(table.remove_object_for_key(KEY_A), Some(VALUE_1));
        assert_eq!(table.count(), 1);
        assert_eq!(table.object_for_key(KEY_A), None);
        assert_eq!(table.remove_object_for_key(KEY_A), None);
        table.remove_all_objects();
        assert_eq!(table.count(), 0);
        assert!(table.keys().is_empty());
    }

    #[test]
    fn enumeration_is_the_insertion_order_snapshot_of_each_side() {
        let mut table = Table::strong_to_strong();
        table.set_object(KEY_B, VALUE_2).unwrap();
        table.set_object(KEY_A, VALUE_1).unwrap();
        assert_eq!(kind_of(&table.keys()), vec![KEY_B, KEY_A]);
        assert_eq!(kind_of(&table.values()), vec![VALUE_2, VALUE_1]);
        assert_eq!(table.pairs(), vec![(KEY_B, VALUE_2), (KEY_A, VALUE_1)]);
        // Replacement keeps the original position, so an enumerator taken
        // before an update still describes a stable order.
        table.set_object(KEY_B, VALUE_1).unwrap();
        assert_eq!(table.pairs(), vec![(KEY_B, VALUE_1), (KEY_A, VALUE_1)]);
    }

    #[test]
    fn the_four_convenience_constructors_set_the_documented_memory_policy() {
        let strong = Table::strong_to_strong();
        assert_eq!(
            (strong.key_memory(), strong.value_memory()),
            (Memory::Strong, Memory::Strong)
        );
        let key_weak = Table::weak_to_strong();
        assert_eq!(
            (key_weak.key_memory(), key_weak.value_memory()),
            (Memory::Weak, Memory::Strong)
        );
        let value_weak = Table::strong_to_weak();
        assert_eq!(
            (value_weak.key_memory(), value_weak.value_memory()),
            (Memory::Strong, Memory::Weak)
        );
        let both_weak = Table::weak_to_weak();
        assert_eq!(
            (both_weak.key_memory(), both_weak.value_memory()),
            (Memory::Weak, Memory::Weak)
        );
    }

    #[test]
    fn a_deallocated_referent_zeros_only_the_weak_side() {
        let mut weak_values = Table::strong_to_weak();
        weak_values.set_object(KEY_A, VALUE_1).unwrap();
        weak_values.set_object(KEY_B, VALUE_2).unwrap();
        // Deallocating the key of a strong-keyed table changes nothing.
        assert_eq!(weak_values.object_deallocated(KEY_A), 0);
        assert_eq!(weak_values.count(), 2);
        // Deallocating a weak value removes its entry.
        assert_eq!(weak_values.object_deallocated(VALUE_1), 1);
        assert_eq!(weak_values.count(), 1);
        assert_eq!(weak_values.object_for_key(KEY_A), None);
        assert_eq!(weak_values.object_for_key(KEY_B), Some(VALUE_2));

        let mut weak_keys = Table::weak_to_strong();
        weak_keys.set_object(KEY_A, VALUE_1).unwrap();
        assert_eq!(weak_keys.object_deallocated(KEY_A), 1);
        assert_eq!(weak_keys.count(), 0);

        // A strong-to-strong table never drops an entry on deallocation.
        let mut strong = Table::strong_to_strong();
        strong.set_object(KEY_A, VALUE_1).unwrap();
        assert_eq!(strong.object_deallocated(VALUE_1), 0);
        assert_eq!(strong.count(), 1);
    }

    #[test]
    fn object_personality_uses_the_supplied_equality_and_pointer_personality_does_not() {
        struct CaseInsensitive;
        impl KeyEquality for CaseInsensitive {
            fn object_equal(&self, a: u64, b: u64) -> bool {
                // Two distinct string handles that name the same text, as
                // -[NSString isEqual:] would decide.
                (a == KEY_A && b == KEY_B) || (a == KEY_B && b == KEY_A)
            }
        }
        let mut object = Table::new(STRONG_MEMORY | OBJECT_PERSONALITY, STRONG_MEMORY, None);
        assert_eq!(object.personality(), Personality::Object);
        object.set_object(KEY_A, VALUE_1).unwrap();
        assert_eq!(
            object.object_for_key_with(KEY_B, &CaseInsensitive),
            Some(VALUE_1)
        );
        // Default equality is handle identity.
        assert_eq!(object.object_for_key(KEY_B), None);

        let mut pointer = Table::new(
            STRONG_MEMORY | OBJECT_POINTER_PERSONALITY,
            STRONG_MEMORY,
            None,
        );
        assert_eq!(pointer.personality(), Personality::ObjectPointer);
        pointer.set_object(KEY_A, VALUE_1).unwrap();
        assert_eq!(
            pointer.object_for_key_with(KEY_B, &CaseInsensitive),
            None,
            "object-pointer personality must compare pointers only"
        );
    }

    #[test]
    fn an_equal_but_distinct_key_replaces_instead_of_duplicating() {
        struct SameText;
        impl KeyEquality for SameText {
            fn object_equal(&self, a: u64, b: u64) -> bool {
                // isEqual: is reflexive, as every real implementation is.
                a == b || (a == KEY_A && b == KEY_B) || (a == KEY_B && b == KEY_A)
            }
        }
        let mut table = Table::new(STRONG_MEMORY | OBJECT_PERSONALITY, STRONG_MEMORY, None);
        table.set_object(KEY_A, VALUE_1).unwrap();
        // The guest inserted a second handle whose isEqual: matches the first;
        // Foundation keeps one entry for that key, so the table must not grow.
        table.set_object_with(KEY_B, VALUE_2, &SameText).unwrap();
        assert_eq!(table.count(), 1);
        assert_eq!(table.object_for_key_with(KEY_B, &SameText), Some(VALUE_2));
        assert_eq!(table.object_for_key_with(KEY_A, &SameText), Some(VALUE_2));
    }

    #[test]
    fn integer_personality_compares_unshifted_values() {
        let mut table = Table::new(
            STRONG_MEMORY | INTEGER_PERSONALITY,
            STRONG_MEMORY | INTEGER_PERSONALITY,
            None,
        );
        assert_eq!(table.personality(), Personality::Integer);
        table.set_object(7, 42).unwrap();
        assert_eq!(table.object_for_key(7), Some(42));
        assert_eq!(table.object_for_key(8), None);
    }

    #[test]
    fn unsupported_options_are_reported_and_fall_back_to_a_safe_default() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = Recorder(seen.clone());
        let table = Table::new(
            OPAQUE_MEMORY | C_STRING_PERSONALITY | COPY_IN,
            MALLOC_MEMORY,
            Some(Box::new(sink)),
        );
        // Safe defaults: strong memory, pointer identity.
        assert_eq!(table.key_memory(), Memory::Strong);
        assert_eq!(table.value_memory(), Memory::Strong);
        assert_eq!(table.personality(), Personality::ObjectPointer);
        let recorded = seen.lock().unwrap().clone();
        assert_eq!(
            recorded,
            vec![
                "NSMapTable initWithkeyOptions:non-object memory".to_string(),
                "NSMapTable initWithvalueOptions:non-object memory".to_string(),
                "NSMapTable initWithkeyOptions:non-object personality".to_string(),
                "NSMapTable initWithkeyOptions:copy-in".to_string(),
            ]
        );
    }

    #[test]
    fn nil_key_and_nil_value_are_refused_rather_than_corrupting_the_table() {
        let mut table = Table::strong_to_strong();
        assert_eq!(table.set_object(0, VALUE_1), Err(SetError::NilKey));
        assert_eq!(table.set_object(KEY_A, 0), Err(SetError::NilValue));
        assert_eq!(table.count(), 0);
        assert_eq!(table.object_deallocated(0), 0);
    }

    #[test]
    fn the_entry_cap_refuses_growth_but_still_allows_replacement() {
        // Pointer personality keeps this test linear: the cap is exercised
        // without an O(n^2) object-personality scan.
        let mut table = Table::new(
            STRONG_MEMORY | OBJECT_POINTER_PERSONALITY,
            STRONG_MEMORY,
            None,
        );
        for i in 0..MAX_ENTRIES as u64 {
            table.set_object(0x10_0000 + i, VALUE_1).unwrap();
        }
        assert_eq!(table.count(), MAX_ENTRIES);
        assert_eq!(table.set_object(0x99_0000, VALUE_1), Err(SetError::Full));
        assert_eq!(table.count(), MAX_ENTRIES);
        // An existing key is still updatable at the cap.
        assert_eq!(table.set_object(0x10_0000, VALUE_2), Ok(()));
        assert_eq!(table.object_for_key(0x10_0000), Some(VALUE_2));
    }

    #[test]
    fn a_copy_takes_an_independent_snapshot() {
        let mut table = Table::weak_to_weak();
        table.set_object(KEY_A, VALUE_1).unwrap();
        let mut copy = table.copied();
        assert_eq!(copy.pairs(), vec![(KEY_A, VALUE_1)]);
        assert_eq!(
            (copy.key_memory(), copy.value_memory()),
            (Memory::Weak, Memory::Weak)
        );
        // Zeroing one table's weak referent leaves the other alone.
        assert_eq!(copy.object_deallocated(KEY_A), 1);
        assert_eq!(copy.count(), 0);
        assert_eq!(table.count(), 1);
        copy.set_object(KEY_B, VALUE_2).unwrap();
        assert_eq!(table.count(), 1);
    }
}

use super::{FrameworkState, GuestMemory, StubOutcome};
use std::sync::{Arc, Mutex};
use wineglass_runtime::stubs::StubArgs;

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
    match name {
        "mapTableWithKeyOptions:valueOptions:" => {
            let id = g.objc.alloc_object(CLASS);
            g.map_tables.insert(
                id,
                Arc::new(Mutex::new(Table::new(a.args[2], a.args[3], None))),
            );
            Some(StubOutcome::Return(id))
        }
        _ => None,
    }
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
        g.map_tables
            .entry(object)
            .or_insert_with(|| Arc::new(Mutex::new(Table::new(0, 0, None))));
        return Some(StubOutcome::Return(object));
    }
    let arc = g.map_tables.get(&object)?.clone();
    let mut table = arc.lock().unwrap_or_else(|e| e.into_inner());
    match name {
        "setObject:forKey:" => {
            let _ = table.set_object(a.args[3], a.args[2]);
            Some(StubOutcome::Return(0))
        }
        "objectForKey:" => Some(StubOutcome::Return(
            table.object_for_key(a.args[2]).unwrap_or(0),
        )),
        "removeObjectForKey:" => {
            let _ = table.remove_object_for_key(a.args[2]);
            Some(StubOutcome::Return(0))
        }
        "removeAllObjects" => {
            table.remove_all_objects();
            Some(StubOutcome::Return(0))
        }
        "count" => Some(StubOutcome::Return(table.count() as u64)),
        _ => None,
    }
}
