//! `NSHashTable` storage and semantics.
//!
//! `NSHashTable` is the pointer-collection cousin of `NSMutableSet`: an
//! unordered, duplicate-free collection whose memory and equality rules are
//! configurable per instance. Apple documents the differences from `NSSet` as
//! weak references to members, copy-on-input or pointer identity for equality
//! and hashing, and holding arbitrary pointers rather than only objects. Real
//! games use it for two shapes above all: an observer/delegate registry that
//! must not keep its members alive (`+weakObjects`), and a fast membership set
//! of objects it already owns strong elsewhere.
//!
//! This module owns the storage and the documented behaviour. It deliberately
//! does not depend on the guest runtime: members are guest object handles
//! (`u64`), object-personality equality is decided by a [`KeyEquality`] the
//! caller supplies (the runtime knows how to compare two `NSString`s, this
//! module does not), and anything the emulator cannot honour is reported
//! through a [`MissingSink`] so it lands in the ranked missing-API accounting
//! instead of failing silently.
//!
//! Cost: pointer and integer personality tables keep a handle index, so
//! membership, insert and removal are O(1). Object personality cannot use that
//! index — the answer depends on the guest's `isEqual:`, which the caller
//! supplies — so its operations scan the members (bounded by
//! [`MAX_ENTRIES`]). That is the correct trade: two members that compare equal
//! without sharing a handle must not both be stored, and guessing identity
//! there would be wrong.
//!
//! Option values below are the documented `NSPointerFunctionsOptions` layout:
//! memory options occupy bits 0-2, personality options bits 8-10, and
//! `NSPointerFunctionsCopyIn` is bit 16. The constants match the sibling
//! `foundation_nsmaptable` module so the two pointer collections cannot drift.

use std::collections::HashMap;
use std::fmt;

/// Strong memory: the table retains its members.
pub const STRONG_MEMORY: u64 = 0 << 0;
/// Zeroing weak memory (legacy spelling of [`WEAK_MEMORY`]).
pub const ZEROING_WEAK_MEMORY: u64 = 1 << 0;
/// Opaque memory: no retain/release. Not modelled.
pub const OPAQUE_MEMORY: u64 = 2 << 0;
/// Malloc'd memory: allocation owned by the table. Not modelled.
pub const MALLOC_MEMORY: u64 = 3 << 0;
/// Mach virtual memory. Not modelled.
pub const MACH_VIRTUAL_MEMORY: u64 = 4 << 0;
/// Weak memory: a reference that turns to nil on last release.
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
/// Integer personality: the unshifted value is the member.
pub const INTEGER_PERSONALITY: u64 = 5 << 8;
/// Copy-in: acquire a copy on insertion. Modelled as retain (see [`HashTable::new`]).
pub const COPY_IN: u64 = 1 << 16;

const MEMORY_MASK: u64 = 0x7 << 0;
const PERSONALITY_MASK: u64 = 0x7 << 8;

/// Upper bound on live members. A guest that inserts without bound would grow
/// host memory without limit; at the cap the insert is refused and reported.
pub const MAX_ENTRIES: usize = 65_536;

/// `NSHashTable` selectors that could not be honoured exactly.
pub const CLASS: &str = "NSHashTable";

/// How the table manages the lifetime of the handles it holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Memory {
    /// Retained: the table keeps the member alive.
    Strong,
    /// Zeroing weak: the member disappears when the referent is deallocated.
    Weak,
}

/// How the table decides whether two member handles are the same member.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Personality {
    /// `hash` / `isEqual:` — decided by [`KeyEquality::object_equal`].
    Object,
    /// Pointer identity.
    ObjectPointer,
    /// The handle is an integer value, compared unshifted.
    Integer,
}

/// Compares two member handles under object personality. The runtime's
/// `isEqual:` is what Apple documents; the default handle identity is exactly
/// right for object-pointer personality and for objects that do not override
/// `isEqual:`.
pub trait KeyEquality {
    /// `a` and `b` are the same member under object personality.
    fn object_equal(&self, a: u64, b: u64) -> bool {
        a == b
    }
}

/// Handle identity: the default equality for every personality.
#[derive(Debug, Clone, Copy, Default)]
pub struct Identity;

impl KeyEquality for Identity {}

/// Receiver for behaviour the emulator cannot reproduce. The production
/// implementation forwards to `wineglass_objc::missing::MissingApiLog::record_selector`,
/// which ranks and deduplicates the call.
pub trait MissingSink: Send {
    /// `selector` was requested but is not honoured; the table applied the
    /// documented safe default.
    fn record_selector(&mut self, class: &str, selector: &str);
}

/// Why an insertion was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetError {
    /// [`MAX_ENTRIES`] reached and this member is not already present.
    Full,
}

impl fmt::Display for SetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Full => write!(f, "NSHashTable member limit reached"),
        }
    }
}

impl std::error::Error for SetError {}

/// One `NSHashTable` instance.
pub struct HashTable {
    memory: Memory,
    personality: Personality,
    /// Insertion order. Foundation promises no order; keeping insertion order
    /// makes enumeration reproducible for tests and for a guest that happens
    /// to depend on it.
    members: Vec<u64>,
    /// Member handle -> index in `members`, maintained only when equality is
    /// handle identity (pointer or integer personality). Object personality
    /// needs the caller's `isEqual:` and stays a linear scan.
    index: HashMap<u64, usize>,
    sink: Option<Box<dyn MissingSink>>,
}

impl fmt::Debug for HashTable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HashTable")
            .field("memory", &self.memory)
            .field("personality", &self.personality)
            .field("members", &self.members)
            .finish()
    }
}

impl HashTable {
    /// Builds a table from the documented `NSHashTableOptions` bitmask, as
    /// `-initWithOptions:` and `+hashTableWithOptions:` do.
    ///
    /// Honoured: strong and weak memory, object / object-pointer / integer
    /// personality, and [`COPY_IN`]. A copy-in is stored by retaining the
    /// handle instead of duplicating the object: every Foundation type a game
    /// copies into a table (`NSString`, `NSNumber`, `NSData`, `NSValue`) is
    /// immutable, so a retained handle and a copy are observationally identical
    /// from the guest's side. Each unmodelled option is reported once through
    /// `sink` and falls back to the documented safe default: strong memory, and
    /// the closest personality the emulator can honour.
    pub fn new(options: u64, sink: Option<Box<dyn MissingSink>>) -> Self {
        let mut table = Self {
            memory: Memory::Strong,
            personality: Personality::Object,
            members: Vec::new(),
            index: HashMap::new(),
            sink,
        };
        table.memory = table.memory_for(options);
        table.personality = table.personality_for(options);
        table
    }

    /// `-initWithOptions:capacity:` / `+hashTableWithOptions:`. The capacity is
    /// only a growth hint and has no observable effect, so it is accepted and
    /// ignored.
    pub fn with_options(
        options: u64,
        _capacity: usize,
        sink: Option<Box<dyn MissingSink>>,
    ) -> Self {
        Self::new(options, sink)
    }

    /// `+weakObjects`: `weakMemory` with `objectPersonality` and capacity 0.
    pub fn weak_objects() -> Self {
        Self::new(WEAK_MEMORY | OBJECT_PERSONALITY, None)
    }

    /// `+hashTableWithWeakObjects`, the deprecated spelling of
    /// [`Self::weak_objects`].
    pub fn hash_table_with_weak_objects() -> Self {
        Self::new(ZEROING_WEAK_MEMORY | OBJECT_PERSONALITY, None)
    }

    /// `+hashTableWithStrongObjects`, deprecated, retained members.
    pub fn hash_table_with_strong_objects() -> Self {
        Self::new(STRONG_MEMORY | OBJECT_PERSONALITY, None)
    }

    fn memory_for(&mut self, options: u64) -> Memory {
        match options & MEMORY_MASK {
            STRONG_MEMORY => Memory::Strong,
            ZEROING_WEAK_MEMORY | WEAK_MEMORY => Memory::Weak,
            OPAQUE_MEMORY | MALLOC_MEMORY | MACH_VIRTUAL_MEMORY => {
                self.report("initWithOptions:non-object memory");
                Memory::Strong
            }
            _ => {
                self.report("initWithOptions:unknown memory");
                Memory::Strong
            }
        }
    }

    fn personality_for(&mut self, options: u64) -> Personality {
        let personality = match options & PERSONALITY_MASK {
            OBJECT_PERSONALITY => Personality::Object,
            OBJECT_POINTER_PERSONALITY => Personality::ObjectPointer,
            INTEGER_PERSONALITY => Personality::Integer,
            OPAQUE_PERSONALITY | C_STRING_PERSONALITY | STRUCT_PERSONALITY => {
                self.report("initWithOptions:non-object personality");
                Personality::ObjectPointer
            }
            _ => {
                self.report("initWithOptions:unknown personality");
                Personality::ObjectPointer
            }
        };
        if options & COPY_IN != 0 {
            self.report("initWithOptions:copy-in");
        }
        personality
    }

    fn report(&mut self, selector: &str) {
        if let Some(sink) = self.sink.as_mut() {
            sink.record_selector(CLASS, selector);
        }
    }

    /// The memory policy in effect.
    pub fn memory(&self) -> Memory {
        self.memory
    }

    /// The membership policy in effect.
    pub fn personality(&self) -> Personality {
        self.personality
    }

    /// `-pointerFunctions`. The emulator models options rather than a real
    /// `NSPointerFunctions` object, so a guest that asks for it is told the
    /// accessor is not reproduced.
    pub fn pointer_functions(&mut self) -> Option<u64> {
        self.report("pointerFunctions");
        None
    }

    /// `-count`.
    pub fn count(&self) -> usize {
        self.members.len()
    }

    /// Whether the table holds no members.
    pub fn is_empty(&self) -> bool {
        self.members.is_empty()
    }

    fn has_identity_members(&self) -> bool {
        !matches!(self.personality, Personality::Object)
    }

    fn position_with(&self, member: u64, equality: &dyn KeyEquality) -> Option<usize> {
        if self.has_identity_members() {
            return self.index.get(&member).copied();
        }
        self.members
            .iter()
            .position(|stored| equality.object_equal(*stored, member))
    }

    fn position(&self, member: u64) -> Option<usize> {
        self.position_with(member, &Identity)
    }

    fn reindex(&mut self) {
        self.index.clear();
        if self.has_identity_members() {
            for (i, member) in self.members.iter().enumerate() {
                self.index.insert(*member, i);
            }
        }
    }

    /// Rebuilds the identity index after an operation that shifted positions.
    /// The comparator is accepted so call sites that carry one stay readable;
    /// identity personality compares handles and needs no comparator.
    fn reindex_with(&mut self, _equality: &dyn KeyEquality) {
        self.reindex();
    }

    /// `-containsObject:` with handle identity as the object equality.
    pub fn contains(&self, member: u64) -> bool {
        self.position(member).is_some()
    }

    /// `-containsObject:` with the runtime's `isEqual:` for object
    /// personality. Other personalities ignore the comparator.
    pub fn contains_with(&self, member: u64, equality: &dyn KeyEquality) -> bool {
        self.position_with(member, equality).is_some()
    }

    /// `-member:`. Apple returns the object in the set that is equal to the
    /// argument, not the argument itself, so the stored handle is returned.
    pub fn member(&self, member: u64) -> Option<u64> {
        self.member_with(member, &Identity)
    }

    /// `-member:` with a caller-supplied `isEqual:`.
    pub fn member_with(&self, member: u64, equality: &dyn KeyEquality) -> Option<u64> {
        self.position_with(member, equality)
            .map(|i| self.members[i])
    }

    /// `-anyObject`: one member, or `None` when empty. Foundation does not
    /// specify which one, so the first inserted member is returned to keep the
    /// result reproducible.
    pub fn any_object(&self) -> Option<u64> {
        self.members.first().copied()
    }

    /// `-allObjects`: every member. The order is unspecified; insertion order
    /// is used here.
    pub fn all_objects(&self) -> Vec<u64> {
        self.members.clone()
    }

    /// `-setRepresentation`: the members as a set, which for a duplicate-free
    /// table is the member list again.
    pub fn set_representation(&self) -> Vec<u64> {
        self.members.clone()
    }

    /// `-objectEnumerator`: a snapshot of the members, in enumeration order.
    pub fn object_enumerator(&self) -> std::vec::IntoIter<u64> {
        self.members.clone().into_iter()
    }

    /// `-addObject:`. A duplicate is a no-op, matching set semantics.
    ///
    /// A nil argument (handle 0) is a no-op: Apple's signature takes an
    /// optional object and documents no exception for nil, unlike `NSSet`.
    pub fn add(&mut self, member: u64) -> Result<(), SetError> {
        self.add_with(member, &Identity)
    }

    /// `-addObject:` with a caller-supplied `isEqual:` for object personality.
    pub fn add_with(&mut self, member: u64, equality: &dyn KeyEquality) -> Result<(), SetError> {
        if member == 0 {
            return Ok(());
        }
        if self.position_with(member, equality).is_some() {
            return Ok(());
        }
        if self.members.len() >= MAX_ENTRIES {
            self.report("addObject:member-limit");
            return Err(SetError::Full);
        }
        if self.has_identity_members() {
            self.index.insert(member, self.members.len());
        }
        self.members.push(member);
        Ok(())
    }

    /// `-removeObject:`. A nil argument removes nothing.
    pub fn remove(&mut self, member: u64) -> bool {
        self.remove_with(member, &Identity)
    }

    /// `-removeObject:` with a caller-supplied `isEqual:`.
    pub fn remove_with(&mut self, member: u64, equality: &dyn KeyEquality) -> bool {
        let Some(position) = self.position_with(member, equality) else {
            return false;
        };
        self.members.remove(position);
        self.reindex();
        true
    }

    /// `-removeAllObjects`.
    pub fn remove_all(&mut self) {
        self.members.clear();
        self.index.clear();
    }

    /// `-intersectHashTable:` — removes from the receiver every member that is
    /// not a member of `other`.
    ///
    /// Membership is decided by `other`'s policy, because the question is
    /// whether that table holds the member. Object personality needs the
    /// guest's `isEqual:`, so the comparators are supplied by the caller here
    /// and the plain variant uses handle identity.
    pub fn intersect(&mut self, other: &HashTable) {
        self.intersect_with(other, &Identity, &Identity)
    }

    /// `-intersectHashTable:` with explicit comparators: the receiver's, used
    /// for its own storage, and the other table's, used for membership.
    pub fn intersect_with(
        &mut self,
        other: &HashTable,
        mine: &dyn KeyEquality,
        theirs: &dyn KeyEquality,
    ) {
        self.members
            .retain(|member| other.contains_for(*member, theirs));
        self.reindex_with(mine);
    }

    /// `-minusHashTable:` — removes each member of `other` from the receiver,
    /// if present.
    pub fn minus(&mut self, other: &HashTable) {
        self.minus_with(other, &Identity, &Identity)
    }

    /// `-minusHashTable:` with explicit comparators.
    pub fn minus_with(
        &mut self,
        other: &HashTable,
        mine: &dyn KeyEquality,
        theirs: &dyn KeyEquality,
    ) {
        self.members
            .retain(|member| !other.contains_for(*member, theirs));
        self.reindex_with(mine);
    }

    /// `-unionHashTable:` — adds each member of `other` that the receiver does
    /// not already hold. Returns the number added.
    ///
    /// The receiver's cap still applies; a refused member is reported and the
    /// rest of the union continues.
    pub fn union(&mut self, other: &HashTable) -> usize {
        self.union_with(other, &Identity)
    }

    /// `-unionHashTable:` with the receiver's comparator.
    pub fn union_with(&mut self, other: &HashTable, mine: &dyn KeyEquality) -> usize {
        let mut added = 0;
        for member in other.members.iter().copied() {
            let before = self.members.len();
            if self.add_with(member, mine).is_ok() && self.members.len() > before {
                added += 1;
            }
        }
        added
    }

    /// `-intersectsHashTable:` — true when at least one receiver member is also
    /// a member of `other`. An empty table on either side cannot intersect.
    pub fn intersects(&self, other: &HashTable) -> bool {
        self.intersects_with(other, &Identity)
    }

    /// `-intersectsHashTable:` with the other table's comparator.
    pub fn intersects_with(&self, other: &HashTable, theirs: &dyn KeyEquality) -> bool {
        self.members
            .iter()
            .any(|member| other.contains_for(*member, theirs))
    }

    /// `-isSubsetOfHashTable:` — true when every receiver member is present in
    /// `other`. An empty receiver is a subset of anything, which is what the
    /// documented "every member is present" rule implies.
    pub fn is_subset_of(&self, other: &HashTable) -> bool {
        self.is_subset_of_with(other, &Identity)
    }

    /// `-isSubsetOfHashTable:` with the other table's comparator.
    pub fn is_subset_of_with(&self, other: &HashTable, theirs: &dyn KeyEquality) -> bool {
        self.members
            .iter()
            .all(|member| other.contains_for(*member, theirs))
    }

    /// `-isEqualToHashTable:`.
    ///
    /// Apple documents the result but not the comparison rule, so this follows
    /// `NSSet`'s documented equality, which `NSHashTable` is modelled after:
    /// equal counts and every member of the receiver present in the other
    /// table.
    pub fn is_equal_to(&self, other: &HashTable) -> bool {
        self.is_equal_to_with(other, &Identity)
    }

    /// `-isEqualToHashTable:` with the other table's comparator.
    pub fn is_equal_to_with(&self, other: &HashTable, theirs: &dyn KeyEquality) -> bool {
        self.members.len() == other.members.len() && self.is_subset_of_with(other, theirs)
    }

    /// `-copy` / `-copyWithZone:`: a shallow copy that keeps the options.
    /// Members are shared, not duplicated, which is what Foundation's immutable
    /// value semantics make observationally identical.
    pub fn copy_table(&self) -> Self {
        Self {
            memory: self.memory,
            personality: self.personality,
            members: self.members.clone(),
            index: self.index.clone(),
            sink: None,
        }
    }

    /// The referent `handle` was deallocated. Zeroing-weak tables drop it;
    /// strong tables keep it, because their retain is the only reference the
    /// guest sees. Returns the number of members removed.
    pub fn object_deallocated(&mut self, handle: u64) -> usize {
        if self.memory == Memory::Strong {
            return 0;
        }
        let before = self.members.len();
        self.members.retain(|member| *member != handle);
        if self.members.len() != before {
            self.reindex();
        }
        before - self.members.len()
    }

    /// Membership as the *other* table understands it, used by the set
    /// functions and comparisons above.
    fn contains_for(&self, member: u64, equality: &dyn KeyEquality) -> bool {
        self.position_with(member, equality).is_some()
    }

    /// `-encodeWithCoder:` / `-initWithCoder:` and the legacy C function API
    /// (`NSHashInsert`, `NSHashInsertIfAbsent`, ...) are outside this module's
    /// covered call set; the dispatcher reports them through the same sink.
    pub fn report_unsupported(&mut self, selector: &str) {
        self.report(selector);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    const A: u64 = 0x1000;
    const B: u64 = 0x2000;
    const C: u64 = 0x3000;

    #[derive(Default)]
    struct Recorder {
        entries: Arc<Mutex<Vec<String>>>,
    }

    impl MissingSink for Recorder {
        fn record_selector(&mut self, class: &str, selector: &str) {
            self.entries
                .lock()
                .unwrap()
                .push(format!("{class}:{selector}"));
        }
    }

    fn recording_table(options: u64) -> (HashTable, Arc<Mutex<Vec<String>>>) {
        let entries = Arc::new(Mutex::new(Vec::new()));
        let sink = Recorder {
            entries: entries.clone(),
        };
        (HashTable::new(options, Some(Box::new(sink))), entries)
    }

    /// `isEqual:` stand-in: two handles are the same member when their low
    /// nibble matches, which lets a test model a guest type whose equality is
    /// coarser than pointer identity.
    struct LowNibble;

    impl KeyEquality for LowNibble {
        fn object_equal(&self, a: u64, b: u64) -> bool {
            a & 0xf == b & 0xf
        }
    }

    #[test]
    fn construction_honours_documented_options_and_reports_the_rest() {
        let plain = HashTable::new(STRONG_MEMORY | OBJECT_PERSONALITY, None);
        assert_eq!(plain.memory(), Memory::Strong);
        assert_eq!(plain.personality(), Personality::Object);
        assert_eq!(plain.count(), 0);
        assert!(plain.is_empty());

        // +weakObjects is documented as weakMemory + objectPersonality.
        let weak = HashTable::weak_objects();
        assert_eq!(weak.memory(), Memory::Weak);
        assert_eq!(weak.personality(), Personality::Object);
        // The deprecated spur equals +weakObjects.
        let legacy = HashTable::hash_table_with_weak_objects();
        assert_eq!(legacy.memory(), Memory::Weak);
        assert_eq!(legacy.personality(), Personality::Object);

        let pointer = HashTable::new(OBJECT_POINTER_PERSONALITY, None);
        assert_eq!(pointer.personality(), Personality::ObjectPointer);
        let integer = HashTable::new(INTEGER_PERSONALITY, None);
        assert_eq!(integer.personality(), Personality::Integer);

        // Unmodelled options fall back safely and are reported.
        let (mut opaque, log) = recording_table(OPAQUE_MEMORY | STRUCT_PERSONALITY | COPY_IN);
        assert_eq!(opaque.memory(), Memory::Strong);
        assert_eq!(opaque.personality(), Personality::ObjectPointer);
        opaque.pointer_functions();
        let recorded = log.lock().unwrap().clone();
        assert_eq!(
            recorded,
            vec![
                "NSHashTable:initWithOptions:non-object memory",
                "NSHashTable:initWithOptions:non-object personality",
                "NSHashTable:initWithOptions:copy-in",
                "NSHashTable:pointerFunctions",
            ]
        );

        // Capacity is only a hint: it changes nothing observable.
        let sized = HashTable::with_options(STRONG_MEMORY, 1024, None);
        assert_eq!(sized.count(), 0);
    }

    #[test]
    fn membership_family_matches_set_semantics() {
        let mut table = HashTable::new(OBJECT_PERSONALITY, None);
        assert_eq!(table.any_object(), None);
        assert!(table.all_objects().is_empty());
        assert!(!table.contains(A));

        table.add(A).unwrap();
        table.add(B).unwrap();
        table.add(A).unwrap(); // duplicate is a no-op
        assert_eq!(table.count(), 2);
        assert!(table.contains(A));
        assert!(table.contains(B));
        assert!(!table.contains(C));
        // -member: returns the stored object, not the probe.
        assert_eq!(table.member(B), Some(B));
        assert_eq!(table.member(C), None);
        assert_eq!(table.any_object(), Some(A));
        assert_eq!(table.all_objects(), vec![A, B]);
        assert_eq!(table.set_representation(), vec![A, B]);

        // nil never enters a table and never matches.
        table.add(0).unwrap();
        assert_eq!(table.count(), 2);
        assert!(!table.contains(0));
        assert_eq!(table.member(0), None);

        assert!(table.remove(A));
        assert!(!table.remove(A));
        assert_eq!(table.count(), 1);
        table.remove_all();
        assert!(table.is_empty());
        assert_eq!(table.any_object(), None);
    }

    #[test]
    fn pointer_personality_keeps_equal_but_distinct_members() {
        // Apple: with pointer equality two isEqual: strings are both entered.
        let mut table = HashTable::new(OBJECT_POINTER_PERSONALITY, None);
        let first = 0x1001;
        let second = 0x2001; // equal under LowNibble, distinct pointer
        table.add(first).unwrap();
        table.add(second).unwrap();
        assert_eq!(table.count(), 2);
        // Object personality over the same coarser equality folds them.
        let mut folded = HashTable::new(OBJECT_PERSONALITY, None);
        folded.add_with(first, &LowNibble).unwrap();
        folded.add_with(second, &LowNibble).unwrap();
        assert_eq!(folded.count(), 1);
        // -member: returns the stored handle under object personality.
        assert_eq!(folded.member_with(second, &LowNibble), Some(first));
        assert!(folded.contains_with(second, &LowNibble));
        assert!(!folded.contains(second));
    }

    #[test]
    fn enumerator_snapshots_members_in_insertion_order() {
        let mut table = HashTable::new(STRONG_MEMORY, None);
        for member in [C, A, B] {
            table.add(member).unwrap();
        }
        let seen: Vec<u64> = table.object_enumerator().collect();
        assert_eq!(seen, vec![C, A, B]);
    }

    #[test]
    fn set_functions_union_minus_intersect_follow_documentation() {
        let mut receiver = HashTable::new(STRONG_MEMORY, None);
        receiver.add(A).unwrap();
        receiver.add(B).unwrap();
        let mut other = HashTable::new(STRONG_MEMORY, None);
        other.add(B).unwrap();
        other.add(C).unwrap();

        // -unionHashTable: adds each element of other if not present.
        let mut union = receiver.copy_table();
        assert_eq!(union.union(&other), 1);
        assert_eq!(union.all_objects(), vec![A, B, C]);
        assert_eq!(union.count(), 3);

        // -minusHashTable: removes each element of other, if present.
        let mut minus = receiver.copy_table();
        minus.minus(&other);
        assert_eq!(minus.all_objects(), vec![A]);

        // -intersectHashTable: keeps only members that are in other.
        let mut intersect = receiver.copy_table();
        intersect.intersect(&other);
        assert_eq!(intersect.all_objects(), vec![B]);

        // Union into a table that already holds everything changes nothing.
        let mut same = receiver.copy_table();
        assert_eq!(same.union(&receiver.copy_table()), 0);
        assert_eq!(same.count(), 2);
    }

    #[test]
    fn comparisons_follow_set_equality_rules() {
        let mut small = HashTable::new(STRONG_MEMORY, None);
        small.add(A).unwrap();
        let mut big = HashTable::new(STRONG_MEMORY, None);
        big.add(A).unwrap();
        big.add(B).unwrap();

        assert!(small.is_subset_of(&big));
        assert!(!big.is_subset_of(&small));
        // An empty table is a subset of anything and intersects nothing.
        let empty = HashTable::new(STRONG_MEMORY, None);
        assert!(empty.is_subset_of(&big));
        assert!(!empty.intersects(&big));
        assert!(!big.intersects(&empty));

        assert!(small.intersects(&big));
        let mut disjoint = HashTable::new(STRONG_MEMORY, None);
        disjoint.add(C).unwrap();
        assert!(!disjoint.intersects(&big));

        // Equality: same count and every member present.
        assert!(small.is_equal_to(&small.copy_table()));
        assert!(!small.is_equal_to(&big));
        let mut same_contents = HashTable::new(STRONG_MEMORY, None);
        same_contents.add(A).unwrap();
        assert!(small.is_equal_to(&same_contents));
    }

    #[test]
    fn weak_tables_zero_on_dealloc_and_strong_tables_do_not() {
        let mut weak = HashTable::weak_objects();
        weak.add(A).unwrap();
        weak.add(B).unwrap();
        assert_eq!(weak.object_deallocated(A), 1);
        assert_eq!(weak.count(), 1);
        assert_eq!(weak.member(A), None);
        assert_eq!(weak.member(B), Some(B));
        // A handle the table never held removes nothing.
        assert_eq!(weak.object_deallocated(C), 0);

        let mut strong = HashTable::new(STRONG_MEMORY, None);
        strong.add(A).unwrap();
        assert_eq!(strong.object_deallocated(A), 0);
        assert!(strong.contains(A));

        // Two weak tables holding the same referent zero independently.
        let mut other = HashTable::weak_objects();
        other.add(A).unwrap();
        assert_eq!(weak.object_deallocated(A), 0); // already gone from `weak`
        assert_eq!(other.object_deallocated(A), 1);
    }

    #[test]
    fn copy_is_independent_and_keeps_options() {
        let mut original = HashTable::new(WEAK_MEMORY | OBJECT_POINTER_PERSONALITY, None);
        original.add(A).unwrap();
        original.add(B).unwrap();
        let mut copy = original.copy_table();
        assert_eq!(copy.memory(), Memory::Weak);
        assert_eq!(copy.personality(), Personality::ObjectPointer);
        assert_eq!(copy.count(), 2);
        // Mutating the copy leaves the original alone.
        copy.remove(A);
        copy.add(C).unwrap();
        assert_eq!(copy.all_objects(), vec![B, C]);
        assert_eq!(original.all_objects(), vec![A, B]);
        // The copy keeps working as a weak table.
        assert_eq!(copy.object_deallocated(C), 1);
        assert_eq!(copy.count(), 1);
    }

    #[test]
    fn member_limit_refuses_new_members_but_accepts_duplicates() {
        let (mut table, log) = recording_table(OBJECT_POINTER_PERSONALITY);
        for i in 0..MAX_ENTRIES as u64 {
            table.add(i + 1).unwrap();
        }
        assert_eq!(table.count(), MAX_ENTRIES);
        // A member the table already holds is not a new insert.
        assert_eq!(table.add(1), Ok(()));
        assert_eq!(table.add(MAX_ENTRIES as u64 + 1), Err(SetError::Full));
        assert_eq!(table.count(), MAX_ENTRIES);
        assert!(log
            .lock()
            .unwrap()
            .iter()
            .any(|entry| entry == "NSHashTable:addObject:member-limit"));
        // Freeing a slot admits a new member again.
        table.remove(1);
        assert!(table.add(1).is_ok());
    }

    #[test]
    fn game_observer_registry_pattern() {
        // The shape real games use: a weak table of observers, unioned with a
        // second batch of new observers, with dead observers dropping out.
        let mut observers = HashTable::weak_objects();
        observers.add(A).unwrap();
        observers.add(B).unwrap();
        let mut batch = HashTable::new(WEAK_MEMORY, None);
        batch.add(B).unwrap();
        batch.add(C).unwrap();
        assert_eq!(observers.union(&batch), 1);
        assert_eq!(observers.count(), 3);
        // B deallocates: it disappears from both tables it is weak in.
        assert_eq!(observers.object_deallocated(B), 1);
        assert_eq!(batch.object_deallocated(B), 1);
        assert_eq!(observers.all_objects(), vec![A, C]);
        // Enumerating while the table changed is a fresh snapshot.
        let snapshot: Vec<u64> = observers.object_enumerator().collect();
        assert_eq!(snapshot, vec![A, C]);
    }

    /// Deterministic xorshift so the differential runs are reproducible.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        fn below(&mut self, bound: u64) -> u64 {
            self.next() % bound
        }
    }

    #[test]
    fn identity_personality_matches_a_std_hashset_model() {
        // Differential test: pointer personality is handle identity, so the
        // documented set algebra must agree exactly with a std HashSet model
        // over random members drawn from a small pool (so collisions occur).
        use std::collections::HashSet;
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        for round in 0..200 {
            let mut table = HashTable::new(OBJECT_POINTER_PERSONALITY, None);
            let mut model: HashSet<u64> = HashSet::new();
            let mut other = HashTable::new(OBJECT_POINTER_PERSONALITY, None);
            let mut other_model: HashSet<u64> = HashSet::new();
            for _ in 0..rng.below(12) {
                let member = rng.below(8) + 1;
                table.add(member).unwrap();
                model.insert(member);
            }
            for _ in 0..rng.below(12) {
                let member = rng.below(8) + 1;
                other.add(member).unwrap();
                other_model.insert(member);
            }
            assert_eq!(table.count(), model.len(), "round {round} count");
            for probe in 1..=8u64 {
                assert_eq!(
                    table.contains(probe),
                    model.contains(&probe),
                    "round {round}"
                );
            }

            let mut union = table.copy_table();
            union.union(&other);
            let union_model: HashSet<u64> = model.union(&other_model).copied().collect();
            assert_eq!(
                union.all_objects().len(),
                union_model.len(),
                "round {round} union"
            );
            assert!(union_model.iter().all(|m| union.contains(*m)));

            let mut minus = table.copy_table();
            minus.minus(&other);
            let minus_model: HashSet<u64> = model.difference(&other_model).copied().collect();
            assert_eq!(
                minus.all_objects().len(),
                minus_model.len(),
                "round {round} minus"
            );
            assert!(minus_model.iter().all(|m| minus.contains(*m)));

            let mut intersect = table.copy_table();
            intersect.intersect(&other);
            let intersect_model: HashSet<u64> = model.intersection(&other_model).copied().collect();
            assert_eq!(
                intersect.all_objects().len(),
                intersect_model.len(),
                "round {round} intersect"
            );
            assert!(intersect_model.iter().all(|m| intersect.contains(*m)));

            assert_eq!(table.is_subset_of(&other), model.is_subset(&other_model));
            assert_eq!(table.intersects(&other), !model.is_disjoint(&other_model));
            assert_eq!(table.is_equal_to(&other), model == other_model);
        }
    }

    #[test]
    fn object_personality_matches_a_comparator_keyed_model() {
        // Differential test for the coarser `isEqual:` case: every handle with
        // the same low nibble is one member, and the table must behave like a
        // set keyed by that nibble.
        use std::collections::HashSet;
        let mut rng = Rng(0xdead_beef_cafe_f00d);
        for round in 0..200 {
            let mut table = HashTable::new(OBJECT_PERSONALITY, None);
            let mut model: HashSet<u64> = HashSet::new();
            for _ in 0..rng.below(16) {
                let member = (rng.below(4) << 8) | (rng.below(6) + 1);
                table.add_with(member, &LowNibble).unwrap();
                model.insert(member & 0xf);
            }
            assert_eq!(table.count(), model.len(), "round {round} count");
            for probe in 1..=6u64 {
                let live = (rng.below(4) << 8) | probe;
                assert_eq!(
                    table.contains_with(live, &LowNibble),
                    model.contains(&probe),
                    "round {round} probe {probe}"
                );
                // -member: returns the stored handle, which must carry the
                // probe's nibble.
                if let Some(stored) = table.member_with(live, &LowNibble) {
                    assert_eq!(stored & 0xf, probe, "round {round} stored handle");
                }
            }
            let probe = (rng.below(4) << 8) | (rng.below(6) + 1);
            let removed = table.remove_with(probe, &LowNibble);
            assert_eq!(
                removed,
                model.remove(&(probe & 0xf)),
                "round {round} remove"
            );
            assert_eq!(table.count(), model.len());
        }
    }

    #[test]
    fn identity_index_cost_versus_object_scan_is_measured() {
        // Documents the trade-off in this module's header: identity personality
        // is O(1) per operation, object personality scans. Both must stay
        // bounded; the printed numbers are the evidence.
        use std::time::Instant;
        const N: u64 = 4_000;
        let start = Instant::now();
        let mut pointer = HashTable::new(OBJECT_POINTER_PERSONALITY, None);
        for member in 1..=N {
            pointer.add(member).unwrap();
        }
        for member in 1..=N {
            assert!(pointer.contains(member));
        }
        let pointer_time = start.elapsed();

        let start = Instant::now();
        let mut object = HashTable::new(OBJECT_PERSONALITY, None);
        for member in 1..=N {
            object.add(member).unwrap();
        }
        for member in 1..=N {
            assert!(object.contains(member));
        }
        let object_time = start.elapsed();

        eprintln!(
            "[nshashtable] N={N} insert+lookup pointer={}ms object={}ms ratio={:.1}x",
            pointer_time.as_millis(),
            object_time.as_millis(),
            object_time.as_secs_f64() / pointer_time.as_secs_f64().max(1e-9)
        );
        assert_eq!(pointer.count(), N as usize);
        assert_eq!(object.count(), N as usize);
        assert!(pointer_time < std::time::Duration::from_secs(5));
        assert!(object_time < std::time::Duration::from_secs(30));
    }

    #[test]
    fn unsupported_paths_are_reported_with_the_selector_name() {
        let (mut table, log) = recording_table(STRONG_MEMORY);
        table.report_unsupported("NSHashInsertIfAbsent");
        table.report_unsupported("encodeWithCoder:");
        let recorded = log.lock().unwrap().clone();
        assert_eq!(
            recorded,
            vec![
                "NSHashTable:NSHashInsertIfAbsent",
                "NSHashTable:encodeWithCoder:",
            ]
        );
        // Reporting does not change the table.
        assert_eq!(table.count(), 0);
    }
}

use super::{FrameworkState, GuestMemory, StubOutcome};
use std::sync::{Arc, Mutex};
use wineglass_runtime::stubs::StubArgs;

fn nsarray(g: &mut FrameworkState, items: Vec<u64>) -> u64 {
    let id = g.objc.alloc_object("NSArray");
    g.arrays.insert(id, items);
    id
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
    let table = match name {
        "hashTableWithOptions:" => HashTable::new(a.args[2], None),
        "weakObjects" => HashTable::weak_objects(),
        "hashTableWithWeakObjects" => HashTable::hash_table_with_weak_objects(),
        "hashTableWithStrongObjects" => HashTable::hash_table_with_strong_objects(),
        _ => return None,
    };
    let id = g.objc.alloc_object(CLASS);
    g.hash_tables.insert(id, Arc::new(Mutex::new(table)));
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
        g.hash_tables
            .entry(object)
            .or_insert_with(|| Arc::new(Mutex::new(HashTable::new(0, None))));
        return Some(StubOutcome::Return(object));
    }
    let arc = g.hash_tables.get(&object)?.clone();
    if matches!(name, "copy" | "copyWithZone:") {
        let copied = arc.lock().unwrap_or_else(|e| e.into_inner()).copy_table();
        let id = g.objc.alloc_object(CLASS);
        g.hash_tables.insert(id, Arc::new(Mutex::new(copied)));
        return Some(StubOutcome::Return(id));
    }
    let other_arc = match name {
        "unionHashTable:"
        | "minusHashTable:"
        | "intersectHashTable:"
        | "intersectsHashTable:"
        | "isSubsetOfHashTable:"
        | "isEqualToHashTable:" => Some(g.hash_tables.get(&a.args[2])?.clone()),
        _ => None,
    };
    let mut table = arc.lock().unwrap_or_else(|e| e.into_inner());
    match name {
        "count" => Some(StubOutcome::Return(table.count() as u64)),
        "containsObject:" | "member:" => Some(StubOutcome::Return(if name == "member:" {
            table.member(a.args[2]).unwrap_or(0)
        } else {
            u64::from(table.contains(a.args[2]))
        })),
        "anyObject" => Some(StubOutcome::Return(table.any_object().unwrap_or(0))),
        "allObjects" => {
            let items = table.all_objects();
            drop(table);
            Some(StubOutcome::Return(nsarray(g, items)))
        }
        "setRepresentation" => {
            let items = table.set_representation();
            drop(table);
            Some(StubOutcome::Return(nsarray(g, items)))
        }
        "addObject:" => {
            let _ = table.add(a.args[2]);
            Some(StubOutcome::Return(0))
        }
        "removeObject:" => {
            let _ = table.remove(a.args[2]);
            Some(StubOutcome::Return(0))
        }
        "removeAllObjects" => {
            table.remove_all();
            Some(StubOutcome::Return(0))
        }
        "unionHashTable:" | "minusHashTable:" | "intersectHashTable:" => {
            let other_arc = other_arc?;
            if Arc::ptr_eq(&arc, &other_arc) {
                if name == "minusHashTable:" {
                    table.remove_all();
                }
                return Some(StubOutcome::Return(0));
            }
            let other = other_arc.lock().unwrap_or_else(|e| e.into_inner());
            match name {
                "unionHashTable:" => {
                    table.union(&other);
                }
                "minusHashTable:" => {
                    table.minus(&other);
                }
                _ => {
                    table.intersect(&other);
                }
            }
            Some(StubOutcome::Return(0))
        }
        "intersectsHashTable:" | "isSubsetOfHashTable:" | "isEqualToHashTable:" => {
            let other_arc = other_arc?;
            if Arc::ptr_eq(&arc, &other_arc) {
                return Some(StubOutcome::Return(1));
            }
            let other = other_arc.lock().unwrap_or_else(|e| e.into_inner());
            let result = match name {
                "intersectsHashTable:" => table.intersects(&other),
                "isSubsetOfHashTable:" => table.is_subset_of(&other),
                _ => table.is_equal_to(&other),
            };
            Some(StubOutcome::Return(u64::from(result)))
        }
        _ => None,
    }
}
