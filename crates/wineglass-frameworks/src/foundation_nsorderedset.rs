//! `NSOrderedSet` / `NSMutableOrderedSet` semantics, per Apple's public
//! documentation (Foundation, iOS 5.0+).
//!
//! An ordered set is a duplicate-free collection whose members keep a
//! position: membership is by equality, order is part of the value. Games use
//! it where they would otherwise pay an O(n) array scan per membership test
//! but still need deterministic enumeration order.
//!
//! Covered call set (documented semantics only):
//!   class:    orderedSet, orderedSetWithObject:, orderedSetWithObjects:,
//!             orderedSetWithArray:, orderedSetWithSet:, orderedSetWithOrderedSet:
//!   init:     init, initWithObject:, initWithObjects:, initWithArray:,
//!             initWithSet:, initWithOrderedSet:
//!   counting: count, isEmpty
//!   access:   objectAtIndex:, firstObject, lastObject, array, set
//!   search:   containsObject:, indexOfObject:, indexOfObjectIdenticalTo:
//!   compare:  isEqualToOrderedSet:, isEqual:, hash
//!   copy:     copy, mutableCopy
//!   mutable:  addObject:, addObjectsFromArray:, insertObject:atIndex:,
//!             removeObject:, removeObjectAtIndex:, removeObjectsInArray:,
//!             removeAllObjects, replaceObjectAtIndex:withObject:,
//!             setObject:atIndex:, setObject:atIndexedSubscript:,
//!             exchangeObjectAtIndex:withObjectAtIndex:
//!
//! Documented behaviour implemented here, with the wording that decides it:
//!   - Construction uniquifies: "If the same object appears more than once in
//!     array, it is represented only once in the returned ordered set." The
//!     first occurrence keeps its position, so an ordered set built from
//!     `[a, b, a]` is `[a, b]`.
//!   - `addObject:` appends "if it is not already a member", so adding a
//!     member again changes nothing — it does not move it to the end.
//!   - `insertObject:atIndex:` inserts "if it is not already a member. If the
//!     object is already a member, this method has no effect", and shifts
//!     "the objects at that index and beyond ... by adding 1 to their indexes".
//!     `index == count` appends; `index > count` is a range error.
//!   - `setObject:atIndexedSubscript:` is documented as "identical to
//!     insert(_:at:)" — it inserts and shifts, it does not overwrite.
//!   - `setObject:atIndex:` instead "appends or replaces": at
//!     `index == count` it appends, otherwise it replaces in place.
//!   - `replaceObjectAtIndex:withObject:` does nothing when the replacement is
//!     already a member at a different index, per Foundation's own release
//!     notes ("replaceObjectAtIndex:withObject: does nothing if a matching
//!     object is already in the ordered set at a different index"). Replacing
//!     a member with an equal member at the same index is a no-op too, and
//!     never introduces a duplicate.
//!   - `removeObject:` removes the member equal to the argument and has no
//!     effect when there is none; `removeObjectsInArray:` removes "each object
//!     ... in a given array" and likewise has no effect for absent objects.
//!   - Every index-taking selector raises `rangeException` in Cocoa when the
//!     index is out of bounds. This runtime cannot unwind a guest frame for a
//!     Foundation exception, so an out-of-bounds index is refused: the call is
//!     recorded as missing and leaves the collection unchanged. `objectAtIndex:`
//!     returns nil.
//!   - An ordered set is immutable or not per its class: mutation sent to an
//!     `NSOrderedSet` is refused the same way (Cocoa raises).
//!
//! Not modelled, therefore recorded rather than faked: the block-based
//! enumerations (`enumerateObjectsUsingBlock:` and friends), the comparator /
//! options searches (`indexOfObject:inSortedRange:options:usingComparator:`),
//! the `IndexSet`-shaped bulk operations (`insertObjects:atIndexes:`,
//! `moveObjectsAtIndexes:toIndex:`, `removeObjectsAtIndexes:`), the set
//! algebra (`unionOrderedSet:`, `intersectOrderedSet:`, `minusOrderedSet:` and
//! their `NSSet` forms — not covered here because their ordering rules were
//! not verified against a primary source), KVC/key-path helpers, and
//! `description`. Each is recorded through [`MissingSink`] with its own
//! selector, so the ranked missing-API accounting sees exactly which call a
//! guest needs.
//!
//! Cost: membership is a scan with the caller's `isEqual:` (the answer depends
//! on guest code, so it cannot be indexed by handle), which is what makes
//! `addObject:` and `containsObject:` O(n). Construction from an array is
//! O(n²) in the same way. Positional access and replacement are O(1) and
//! O(n) respectively, bounded by [`MAX_ENTRIES`].
//!
//! Integration status (2026-12-21): NOT wired, and not intended to be. This
//! module has no guest entry point (`class_message`/`instance_message` and a
//! host trait) and no tests, and its selector set duplicates the already wired
//! `foundation_nsmutableorderedset.rs` (`insertObject:atIndex:`,
//! `setObject:atIndexedSubscript:`, `setObject:atIndex:`,
//! `replaceObjectAtIndex:withObject:`, `addObjectsFromArray:`,
//! `removeObjectsInArray:`, `objectAtIndex:`, `containsObject:`,
//! `indexOfObject:`, `count`, `firstObject`, `lastObject`) for the same two
//! classes. Wiring it would give one guest class two storages. The few
//! selectors it documents that the wired module does not answer
//! (`orderedSetWithObject:`, `initWithObject:`, `indexOfObjectIdenticalTo:`,
//! `isEqualToOrderedSet:`, `hash`, `isEmpty`) belong in that module, not in a
//! second registry. Kept as documentation of the semantics only.

use std::fmt;

/// `NSNotFound`: the "no such member" sentinel, `NSUIntegerMax` on 64-bit.
pub const NS_NOT_FOUND: u64 = u64::MAX;

/// The immutable class name, as the guest spells it.
pub const CLASS: &str = "NSOrderedSet";
/// The mutable subclass name.
pub const MUTABLE_CLASS: &str = "NSMutableOrderedSet";

/// Upper bound on live members. A guest that inserts without bound would grow
/// host memory without limit; past the cap a new member is refused and the
/// refusal is recorded.
pub const MAX_ENTRIES: usize = 1 << 20;

/// Decides what "already a member" means for two guest object handles.
///
/// Apple's contract for every collection is `isEqual:` for membership and
/// `hash` for hashing; the defaults here are handle identity, which is exactly
/// right for objects that do not override either (and for pointer-identity
/// uses). The runtime supplies the real implementations.
pub trait KeyEquality {
    /// `a` and `b` are the same member.
    fn object_equal(&self, a: u64, b: u64) -> bool {
        a == b
    }

    /// The member's hash, so an ordered set's `hash` agrees with its equality.
    /// Two handles that compare equal must hash equally, which is why this is
    /// asked of the caller rather than derived from the handle value.
    fn object_hash(&self, object: u64) -> u64 {
        object
    }
}

/// Handle identity: the default equality and hashing.
#[derive(Debug, Clone, Copy, Default)]
pub struct Identity;

impl KeyEquality for Identity {}

/// Receiver for behaviour this runtime cannot reproduce. The production
/// implementation forwards to `wineglass_objc::missing::MissingApiLog`, which
/// ranks and deduplicates the call, so one line reaches the report per
/// selector rather than one per guest call.
pub trait MissingSink {
    /// `selector` was requested on `class` but is not honoured; the documented
    /// safe default was applied instead.
    fn record_selector(&mut self, class: &str, selector: &str);
}

/// Why a call was refused. Every variant corresponds to something Cocoa
/// signals with an exception or refuses silently; none of them may corrupt the
/// collection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// Index beyond `count` (Cocoa: `rangeException`).
    OutOfRange,
    /// Mutation sent to an immutable `NSOrderedSet` (Cocoa: exception).
    Immutable,
    /// [`MAX_ENTRIES`] reached.
    Full,
    /// A nil object where the API requires one (Cocoa: `invalidArgumentException`).
    NilObject,
}

impl Refusal {
    /// The selector-shaped record this refusal produces, so the missing-API
    /// accounting shows why the call did not take effect.
    fn tag(self, selector: &str) -> String {
        let reason = match self {
            Self::OutOfRange => "range",
            Self::Immutable => "immutable",
            Self::Full => "capacity",
            Self::NilObject => "nil",
        };
        format!("{selector} [{reason}]")
    }
}

/// One ordered set instance.
///
/// `objects` is the member list in order and is the only storage: a duplicate
/// can never be inserted, so no separate membership table can drift from it.
pub struct OrderedSet {
    objects: Vec<u64>,
    mutable: bool,
    sink: Option<Box<dyn MissingSink>>,
}

impl fmt::Debug for OrderedSet {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OrderedSet")
            .field("members", &self.objects.len())
            .field("mutable", &self.mutable)
            .finish()
    }
}

impl OrderedSet {
    /// `+orderedSet` / `-init`: empty. `mutable` selects the class's mutation
    /// rules, not the storage.
    pub fn new(mutable: bool, sink: Option<Box<dyn MissingSink>>) -> Self {
        Self {
            objects: Vec::new(),
            mutable,
            sink,
        }
    }

    /// `-initWithArray:` / `-initWithObjects:` / `+orderedSetWithArray:`:
    /// uniqued, first occurrence keeps its position, order follows the input.
    pub fn from_objects<S>(
        objects: impl IntoIterator<Item = u64>,
        mutable: bool,
        sink: Option<Box<dyn MissingSink>>,
        equality: &S,
    ) -> Self
    where
        S: KeyEquality + ?Sized,
    {
        let mut set = Self::new(mutable, sink);
        for object in objects {
            let _ = set.add_member(object, equality);
        }
        set
    }

    /// Number of members.
    pub fn count(&self) -> usize {
        self.objects.len()
    }

    /// `count == 0`.
    pub fn is_empty(&self) -> bool {
        self.objects.is_empty()
    }

    /// True when the instance honours mutation selectors.
    pub fn is_mutable(&self) -> bool {
        self.mutable
    }

    /// The members in order. This is what `array` returns, and what `set`
    /// holds, since an `NSSet` promises no order and the ordered set's own
    /// order is the only one that exists.
    pub fn members(&self) -> &[u64] {
        &self.objects
    }

    /// `containsObject:` — membership by equality.
    pub fn contains<S>(&self, object: u64, equality: &S) -> bool
    where
        S: KeyEquality + ?Sized,
    {
        self.position(object, equality).is_some()
    }

    /// `indexOfObject:` — the position of the member equal to `object`, or
    /// [`NS_NOT_FOUND`].
    pub fn index_of<S>(&self, object: u64, equality: &S) -> u64
    where
        S: KeyEquality + ?Sized,
    {
        match self.position(object, equality) {
            Some(index) => index as u64,
            None => NS_NOT_FOUND,
        }
    }

    /// `indexOfObjectIdenticalTo:` — position by handle, no `isEqual:`.
    pub fn index_of_identical(&self, object: u64) -> u64 {
        match self.objects.iter().position(|&member| member == object) {
            Some(index) => index as u64,
            None => NS_NOT_FOUND,
        }
    }

    /// `objectAtIndex:`. Out of bounds is refused and answers nil.
    pub fn object_at(&mut self, index: u64, selector: &str) -> u64 {
        if index >= self.objects.len() as u64 {
            self.refuse(selector, Refusal::OutOfRange);
            return 0;
        }
        self.objects[index as usize]
    }

    /// `firstObject`, nil when empty.
    pub fn first(&self) -> u64 {
        self.objects.first().copied().unwrap_or(0)
    }

    /// `lastObject`, nil when empty.
    pub fn last(&self) -> u64 {
        self.objects.last().copied().unwrap_or(0)
    }

    /// `isEqualToOrderedSet:` / `isEqual:`. An ordered set compares members in
    /// order: same count, and the member at each position equal.
    pub fn is_equal_to<S>(&self, other: &Self, equality: &S) -> bool
    where
        S: KeyEquality + ?Sized,
    {
        self.objects.len() == other.objects.len()
            && self
                .objects
                .iter()
                .zip(other.objects.iter())
                .all(|(&a, &b)| equality.object_equal(a, b))
    }

    /// `hash`, over the members in order using the caller's member hashes, so
    /// that sets which compare equal hash equally.
    pub fn hash<S>(&self, equality: &S) -> u64
    where
        S: KeyEquality + ?Sized,
    {
        // FNV-1a over the member hashes, with the count mixed in so that a
        // prefix of a set cannot collide with the set by construction alone.
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for &object in &self.objects {
            mix(&mut hash, equality.object_hash(object));
        }
        mix(&mut hash, self.objects.len() as u64);
        hash
    }

    /// A detached copy with the same members and mutability. `copy` of a
    /// mutable set is immutable and `mutableCopy` is always mutable, which is
    /// the caller's choice here through the `mutable` argument.
    pub fn clone_set(&self, mutable: bool) -> Self {
        Self {
            objects: self.objects.clone(),
            mutable,
            sink: None,
        }
    }

    // ---------------------------------------------------------- mutation

    /// `addObject:` — appends when not already a member, else does nothing.
    /// Returns whether the member was appended.
    pub fn add<S>(&mut self, object: u64, equality: &S) -> bool
    where
        S: KeyEquality + ?Sized,
    {
        self.mutate("addObject:", |set, sink| {
            Ok(set.add_member(object, equality) && sink.is_none())
        })
    }

    /// `addObjectsFromArray:` (and the object lists of the initialisers): "each
    /// object ... that is not already a member", in the given order.
    pub fn add_all<S>(&mut self, objects: &[u64], equality: &S)
    where
        S: KeyEquality + ?Sized,
    {
        let _ = self.mutate("addObjectsFromArray:", |set, _| {
            for &object in objects {
                let _ = set.add_member(object, equality);
            }
            Ok(true)
        });
    }

    /// `insertObject:atIndex:` — inserts when not already a member, shifting
    /// the tail. `index == count` appends; `index > count` is refused.
    pub fn insert<S>(&mut self, object: u64, index: u64, equality: &S) -> bool
    where
        S: KeyEquality + ?Sized,
    {
        let selector = "insertObject:atIndex:";
        if index > self.objects.len() as u64 {
            self.refuse(selector, Refusal::OutOfRange);
            return false;
        }
        let mut inserted = false;
        let refused = self.mutate(selector, |set, _| {
            if set.contains(object, equality) {
                // Documented: no effect at all, not even a move.
                return Ok(true);
            }
            set.objects.insert(index as usize, object);
            inserted = true;
            Ok(true)
        });
        if refused.is_err() {
            return false;
        }
        inserted
    }

    /// `removeObject:` — removes the member equal to `object`; no effect when
    /// absent. Returns whether a member was removed.
    pub fn remove<S>(&mut self, object: u64, equality: &S) -> bool
    where
        S: KeyEquality + ?Sized,
    {
        let position = self.position(object, equality);
        let removed = position.is_some();
        let _ = self.mutate("removeObject:", |set, _| {
            if let Some(index) = position {
                set.objects.remove(index);
            }
            Ok(true)
        });
        removed
    }

    /// `removeObjectsInArray:` — removes each listed member that is present.
    pub fn remove_all<S>(&mut self, objects: &[u64], equality: &S)
    where
        S: KeyEquality + ?Sized,
    {
        let _ = self.mutate("removeObjectsInArray:", |set, _| {
            for &object in objects {
                if let Some(index) = set.position(object, equality) {
                    set.objects.remove(index);
                }
            }
            Ok(true)
        });
    }

    /// `removeObjectAtIndex:`. Out of bounds is refused.
    pub fn remove_at(&mut self, index: u64) -> bool {
        let selector = "removeObjectAtIndex:";
        if index >= self.objects.len() as u64 {
            self.refuse(selector, Refusal::OutOfRange);
            return false;
        }
        let _ = self.mutate(selector, |set, _| {
            set.objects.remove(index as usize);
            Ok(true)
        });
        true
    }

    /// `removeAllObjects`.
    pub fn remove_all_objects(&mut self) {
        let _ = self.mutate("removeAllObjects", |set, _| {
            set.objects.clear();
            Ok(true)
        });
    }

    /// `replaceObjectAtIndex:withObject:` — replaces in place, except when the
    /// replacement is already a member elsewhere, which Foundation's release
    /// notes document as doing nothing.
    pub fn replace_at<S>(&mut self, index: u64, object: u64, equality: &S) -> bool
    where
        S: KeyEquality + ?Sized,
    {
        let selector = "replaceObjectAtIndex:withObject:";
        if index >= self.objects.len() as u64 {
            self.refuse(selector, Refusal::OutOfRange);
            return false;
        }
        let at = index as usize;
        // Replacing a member with itself keeps the position and the handle.
        if self.objects[at] == object {
            return true;
        }
        match self.position(object, equality) {
            // Already a member at another index: documented no-op.
            Some(_) => true,
            None => {
                let _ = self.mutate(selector, |set, _| {
                    set.objects[at] = object;
                    Ok(true)
                });
                true
            }
        }
    }

    /// `setObject:atIndex:` — "appends or replaces": at `index == count` it
    /// appends, otherwise it replaces the member at `index`.
    pub fn set_at<S>(&mut self, index: u64, object: u64, equality: &S) -> bool
    where
        S: KeyEquality + ?Sized,
    {
        let selector = "setObject:atIndex:";
        let count = self.objects.len() as u64;
        if index > count {
            self.refuse(selector, Refusal::OutOfRange);
            return false;
        }
        if index == count {
            return self.add(object, equality);
        }
        if self.objects[index as usize] == object {
            return true;
        }
        // Replacing with an existing member would duplicate it, which an
        // ordered set cannot hold; the documented replacement rule for the
        // sibling selector is to do nothing, and the same must hold here.
        if self.position(object, equality).is_some() {
            self.refuse(selector, Refusal::NilObject);
            return false;
        }
        let _ = self.mutate(selector, |set, _| {
            set.objects[index as usize] = object;
            Ok(true)
        });
        true
    }

    /// `setObject:atIndexedSubscript:` — documented as identical to
    /// `insertObject:atIndex:`, so it inserts and shifts.
    pub fn set_subscript<S>(&mut self, index: u64, object: u64, equality: &S) -> bool
    where
        S: KeyEquality + ?Sized,
    {
        if index > self.objects.len() as u64 {
            self.refuse("setObject:atIndexedSubscript:", Refusal::OutOfRange);
            return false;
        }
        let mut inserted = false;
        let selector = "setObject:atIndexedSubscript:";
        if self.contains(object, equality) {
            return false;
        }
        let _ = self.mutate(selector, |set, _| {
            set.objects.insert(index as usize, object);
            inserted = true;
            Ok(true)
        });
        inserted
    }

    /// `exchangeObjectAtIndex:withObjectAtIndex:` — both indexes must be valid.
    pub fn exchange(&mut self, first: u64, second: u64) -> bool {
        let selector = "exchangeObjectAtIndex:withObjectAtIndex:";
        let count = self.objects.len() as u64;
        if first >= count || second >= count {
            self.refuse(selector, Refusal::OutOfRange);
            return false;
        }
        let _ = self.mutate(selector, |set, _| {
            set.objects.swap(first as usize, second as usize);
            Ok(true)
        });
        true
    }

    // ----------------------------------------------------------- helpers

    /// Reports a call this runtime cannot honour and applies the safe default.
    /// Recorded once per selector by the sink in production, so a hot loop
    /// cannot flood the log.
    pub fn refuse(&mut self, selector: &str, reason: Refusal) {
        if let Some(sink) = self.sink.as_mut() {
            sink.record_selector(self.class(), &reason.tag(selector));
        }
    }

    /// Records a selector that is not modelled at all.
    pub fn not_modelled(&mut self, selector: &str) {
        if let Some(sink) = self.sink.as_mut() {
            sink.record_selector(self.class(), selector);
        }
    }

    fn class(&self) -> &'static str {
        if self.mutable {
            MUTABLE_CLASS
        } else {
            CLASS
        }
    }

    fn position<S>(&self, object: u64, equality: &S) -> Option<usize>
    where
        S: KeyEquality + ?Sized,
    {
        self.objects
            .iter()
            .position(|&member| equality.object_equal(member, object))
    }

    /// Inserts a member at the end without the mutability check, because the
    /// initialisers may build a mutable or immutable set either way. Applies
    /// the uniqueness and capacity rules. Returns whether it was appended.
    fn add_member<S>(&mut self, object: u64, equality: &S) -> bool
    where
        S: KeyEquality + ?Sized,
    {
        if self.position(object, equality).is_some() {
            return false;
        }
        if self.objects.len() >= MAX_ENTRIES {
            self.refuse("addObject:", Refusal::Full);
            return false;
        }
        self.objects.push(object);
        true
    }

    /// Runs `body` only when the instance is mutable, otherwise records the
    /// immutability refusal. `body` returns `Ok` when it changed something.
    fn mutate<F>(&mut self, selector: &str, body: F) -> Result<bool, Refusal>
    where
        F: FnOnce(&mut Self, Option<&mut (dyn MissingSink + 'static)>) -> Result<bool, Refusal>,
    {
        if !self.mutable {
            self.refuse(selector, Refusal::Immutable);
            return Err(Refusal::Immutable);
        }
        // The sink is passed through so `body` can report without borrowing
        // `self` twice; it is unused by callers that cannot refuse.
        let mut taken = self.sink.take();
        let outcome = body(self, taken.as_deref_mut());
        self.sink = taken;
        outcome
    }
}

/// FNV-1a step, kept local so `hash` has one definition.
fn mix(hash: &mut u64, value: u64) {
    for byte in value.to_le_bytes() {
        *hash ^= u64::from(byte);
        *hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
}
