//! `NSIndexSet` / `NSMutableIndexSet` semantics, per Apple's public
//! documentation (Foundation, iOS 2.0+ for the immutable set and iOS 2.0+ for
//! the mutable subclass).
//!
//! Covered call set (documented semantics only):
//!   class:    indexSet, indexSetWithIndex:, indexSetWithIndexesInRange:
//!   init:     init, initWithIndex:, initWithIndexesInRange:
//!   counting: count, isEmpty, firstIndex, lastIndex,
//!             countOfIndexesInRange:
//!   searching: indexGreaterThanIndex:, indexLessThanIndex:,
//!             indexGreaterThanOrEqualToIndex:, indexLessThanOrEqualToIndex:
//!   membership: containsIndex:, containsIndexes:, containsIndexesInRange:,
//!             intersectsIndexesInRange:
//!   extraction: getIndexes:maxCount:inIndexRange:
//!   equality: isEqualToIndexSet:, isEqual:, hash
//!   copying:  copy, copyWithZone:, mutableCopy, mutableCopyWithZone:
//!   mutable:  addIndex:, addIndexes:, addIndexesInRange:, removeIndex:,
//!             removeIndexes:, removeIndexesInRange:, removeAllIndexes,
//!             shiftIndexesStartingAtIndex:by:
//!
//! Documented behaviour implemented here:
//!   - Indexes live in `0 .. NSNotFound` (Apple: "Indexes must be in the range
//!     `0 .. NSNotFound - 1`"), i.e. every value below `NSUIntegerMax`.
//!   - An empty set reports `firstIndex`/`lastIndex` == `NSNotFound`, and the
//!     four neighbour searches report `NSNotFound` when no index qualifies.
//!   - `indexSetWithIndexesInRange:` with a zero-length range is an empty set;
//!     a range that would touch `NSNotFound` or overflow is rejected (`nil`),
//!     matching GNUstep's documented `nil` for a range containing `NSNotFound`.
//!   - `containsIndexesInRange:` answers NO for a zero-length range, which is
//!     what swift-corelibs-foundation does and what the "contains the indexes
//!     in `indexRange`" reading of the documentation implies.
//!   - `getIndexes:maxCount:inIndexRange:` copies indexes in ascending order,
//!     only those inside the requested range, and rewrites that range "to
//!     start after the last index value copied" (GNUstep wording; Apple says
//!     the same: "On output, the range of indexes not copied to indexBuffer").
//!   - `copy` of a mutable set is immutable and `mutableCopy` is always
//!     mutable; copies are independent of the original.
//!   - `isEqual:`/`hash` agree: equal sets hash equally. The concrete hash
//!     value is not an API guarantee (Apple does not document one), so only
//!     the equal-sets-equal-hashes contract is honoured.
//!   - A mutating selector sent to an immutable `NSIndexSet` is not part of
//!     that class's API (Cocoa raises); here it is a logged no-op so a guest
//!     keeps running instead of dying inside the runtime.
//!
//! Not modelled, therefore logged rather than faked: every block-based call
//! (`enumerateIndexesUsingBlock:`, `enumerateRangesUsingBlock:`, their
//! `WithOptions:` variants, and the four `...PassingTest:` searches) because
//! this runtime has no general guest-block invocation for Foundation, and
//! `description`/`debugDescription` because this module has no string bridge.
//! Each logs one ranked missing-API line.
//!
//! The `wg_core_only` cfg is set only by the standalone harness in the agent
//! log; it compiles the host-independent core without the crate glue.

#![allow(unexpected_cfgs)]

use std::collections::BTreeMap;

/// `NSNotFound`: the "no such index" sentinel, `NSUIntegerMax` on 64-bit.
pub(super) const NS_NOT_FOUND: u64 = u64::MAX;

/// Upper bound honoured by `getIndexes:maxCount:inIndexRange:`. A guest asking
/// for more copies gets a logged clamp instead of an unbounded allocation; the
/// buffer the guest supplied is never written past this many words.
const MAX_GET_INDEXES: u64 = 1 << 20;

/// A set of indexes stored as sorted, disjoint, non-adjacent half-open ranges
/// `[start, end)`. Normalising on every mutation keeps `count`, the neighbour
/// searches and equality all O(log n) or O(n) over ranges instead of indexes,
/// which matters because `addIndexesInRange:` can describe billions of indexes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct RangeSet {
    ranges: Vec<(u64, u64)>,
}

impl RangeSet {
    pub(super) fn count(&self) -> u64 {
        self.ranges
            .iter()
            .fold(0u64, |acc, &(a, b)| acc.saturating_add(b - a))
    }

    pub(super) fn first(&self) -> Option<u64> {
        self.ranges.first().map(|r| r.0)
    }

    pub(super) fn last(&self) -> Option<u64> {
        self.ranges.last().map(|r| r.1 - 1)
    }

    pub(super) fn contains(&self, index: u64) -> bool {
        let after = self.ranges.partition_point(|r| r.0 <= index);
        after > 0 && self.ranges[after - 1].1 > index
    }

    /// Smallest index >= `index`.
    pub(super) fn next_ge(&self, index: u64) -> Option<u64> {
        let at = self.ranges.partition_point(|r| r.1 <= index);
        let &(a, _) = self.ranges.get(at)?;
        Some(a.max(index))
    }

    /// Smallest index > `index`.
    pub(super) fn next_gt(&self, index: u64) -> Option<u64> {
        index.checked_add(1).and_then(|next| self.next_ge(next))
    }

    /// Largest index <= `index`.
    pub(super) fn prev_le(&self, index: u64) -> Option<u64> {
        let at = self.ranges.partition_point(|r| r.0 <= index);
        let &(_, b) = self.ranges.get(at.checked_sub(1)?)?;
        Some((b - 1).min(index))
    }

    /// Largest index < `index`.
    pub(super) fn prev_lt(&self, index: u64) -> Option<u64> {
        index.checked_sub(1).and_then(|prev| self.prev_le(prev))
    }

    /// How many stored indexes fall inside `[start, end)`.
    pub(super) fn count_in(&self, start: u64, end: u64) -> u64 {
        if start >= end {
            return 0;
        }
        let mut total = 0u64;
        let mut i = self.ranges.partition_point(|r| r.1 <= start);
        while let Some(&(a, b)) = self.ranges.get(i) {
            if a >= end {
                break;
            }
            total = total.saturating_add(b.min(end) - a.max(start));
            i += 1;
        }
        total
    }

    /// Does any stored index fall inside `[start, end)`?
    pub(super) fn intersects(&self, start: u64, end: u64) -> bool {
        if start >= end {
            return false;
        }
        let i = self.ranges.partition_point(|r| r.1 <= start);
        matches!(self.ranges.get(i), Some(&(a, _)) if a < end)
    }

    /// Are all indexes of `[start, end)` stored? Empty ranges are never
    /// "contained" (swift-corelibs-foundation answers NO there).
    pub(super) fn contains_range(&self, start: u64, end: u64) -> bool {
        if start >= end {
            return false;
        }
        let i = self.ranges.partition_point(|r| r.1 <= start);
        matches!(self.ranges.get(i), Some(&(a, b)) if a <= start && b >= end)
    }

    /// Is every index of `other` stored here? (An empty set is always a subset.)
    pub(super) fn is_superset(&self, other: &RangeSet) -> bool {
        other.ranges.iter().all(|&(a, b)| self.contains_range(a, b))
    }

    pub(super) fn add_range(&mut self, start: u64, end: u64) {
        if start >= end {
            return;
        }
        let mut merged_start = start;
        let mut merged_end = end;
        // First range that touches or follows the new start (adjacency merges).
        let i = self.ranges.partition_point(|r| r.1 < start);
        let mut j = i;
        while j < self.ranges.len() && self.ranges[j].0 <= merged_end {
            merged_start = merged_start.min(self.ranges[j].0);
            merged_end = merged_end.max(self.ranges[j].1);
            j += 1;
        }
        if i == j {
            // No overlap/adjacency: insert in sorted position.
            self.ranges.insert(i, (merged_start, merged_end));
        } else {
            self.ranges.splice(i..j, [(merged_start, merged_end)]);
        }
    }

    pub(super) fn add_index(&mut self, index: u64) {
        self.add_range(index, index + 1);
    }

    pub(super) fn remove_range(&mut self, start: u64, end: u64) {
        if start >= end || self.ranges.is_empty() {
            return;
        }
        let mut out = Vec::with_capacity(self.ranges.len() + 1);
        for &(a, b) in &self.ranges {
            if b <= start || a >= end {
                out.push((a, b));
                continue;
            }
            if a < start {
                out.push((a, start));
            }
            if b > end {
                out.push((end, b));
            }
        }
        self.ranges = out;
    }

    pub(super) fn remove_index(&mut self, index: u64) {
        self.remove_range(index, index + 1);
    }

    pub(super) fn clear(&mut self) {
        self.ranges.clear();
    }

    /// Ascending indexes inside `[start, end)`, at most `limit` of them.
    /// Returns the copied indexes plus the last one copied, if any. Never
    /// materialises a range larger than `limit`, so a 4-billion-index range
    /// costs only the requested words.
    fn take_in_range(&self, start: u64, end: u64, limit: u64) -> (Vec<u64>, Option<u64>) {
        let mut out = Vec::new();
        if limit == 0 || start >= end {
            return (out, None);
        }
        let mut i = self.ranges.partition_point(|r| r.1 <= start);
        while let Some(&(a, b)) = self.ranges.get(i) {
            if a >= end {
                break;
            }
            let from = a.max(start);
            let to = b.min(end);
            let mut v = from;
            while v < to {
                if out.len() as u64 >= limit {
                    let last = out.last().copied();
                    return (out, last);
                }
                out.push(v);
                v += 1;
            }
            i += 1;
        }
        let last = out.last().copied();
        (out, last)
    }

    /// Stable structural hash: equal sets always hash equally because the
    /// representation is normalised and unique per set.
    fn hash_into(&self, mut h: u64) -> u64 {
        for &(a, b) in &self.ranges {
            h = fnv1a(h, a);
            h = fnv1a(h, b);
        }
        h
    }
}

fn fnv1a(mut h: u64, value: u64) -> u64 {
    for byte in value.to_le_bytes() {
        h ^= u64::from(byte);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// Public Foundation index-set classes handled here.
pub(super) fn is_index_set_class(class: &str) -> bool {
    class == "NSIndexSet" || class == "NSMutableIndexSet"
}

/// Apple: an index must be below `NSNotFound`.
fn valid_index(index: u64) -> bool {
    index != NS_NOT_FOUND
}

/// Exclusive end of an `NSRange`, or `None` when the range is not representable
/// (it would include or pass `NSNotFound`). A zero-length range is always
/// representable and denotes the empty set, per `indexSetWithIndexesInRange:`.
fn range_end(location: u64, length: u64) -> Option<u64> {
    if length == 0 {
        return Some(location);
    }
    let end = location.checked_add(length)?;
    // Last index is `end - 1`, which must stay below NSNotFound.
    (end <= NS_NOT_FOUND).then_some(end)
}

/// Guest memory access needed by `getIndexes:maxCount:inIndexRange:`. Kept as
/// a trait so the semantics are testable without the runtime's `GuestMemory`.
pub(super) trait GuestIo {
    fn read_u64(&self, address: u64) -> Option<u64>;
    /// Write `words` as little-endian 64-bit values at `address`.
    fn write_words(&mut self, address: u64, words: &[u64]) -> bool;
}

// ---- missing-API accounting ------------------------------------------------

/// Paths this module consciously declines. Ranked by weight x calls, the same
/// shape the other Foundation agents use, so the merged log sorts sensibly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Unsupported {
    /// A block-based enumeration/search: this runtime cannot invoke a guest
    /// block from Foundation.
    BlockEnumeration,
    /// A mutating selector sent to an immutable `NSIndexSet`.
    ImmutableMutation,
    /// A set operand that is not an index set this module allocated.
    UnknownObjectArgument,
    /// A range or index outside Foundation's documented domain.
    InvalidRange,
    /// `description`/`debugDescription`: no string bridge in this module.
    StringBridge,
}

impl Unsupported {
    fn weight(self) -> u64 {
        match self {
            Self::BlockEnumeration => 5,
            Self::ImmutableMutation => 4,
            Self::UnknownObjectArgument => 3,
            Self::InvalidRange => 2,
            Self::StringBridge => 1,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::BlockEnumeration => "block-enumeration-unavailable",
            Self::ImmutableMutation => "immutable-index-set-mutation",
            Self::UnknownObjectArgument => "non-index-set-argument",
            Self::InvalidRange => "range-outside-nsnotfound-domain",
            Self::StringBridge => "string-bridge-unavailable",
        }
    }
}

#[derive(Debug, Default, Clone)]
struct MissingEntry {
    calls: u64,
    selectors: Vec<String>,
}

/// One ranked missing-API record, ready to log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct MissingNote {
    pub rank: usize,
    pub impact: u64,
    pub calls: u64,
    pub reason: &'static str,
}

#[derive(Debug, Clone, Default)]
pub(super) struct Accounting {
    missing: BTreeMap<u8, MissingEntry>,
}

impl Accounting {
    /// Record one unhonoured call. Logs on the first sighting of a selector and
    /// then every 256 calls, so a looping guest cannot flood the device log
    /// while the impact keeps growing.
    fn note(&mut self, kind: Unsupported, selector: &str) -> Option<MissingNote> {
        let entry = self.missing.entry(kind.weight() as u8).or_default();
        entry.calls += 1;
        let impact = kind.weight() * entry.calls;
        let calls = entry.calls;
        let first = !entry.selectors.iter().any(|s| s == selector);
        if first {
            entry.selectors.push(selector.to_string());
        } else if calls % 256 != 0 {
            return None;
        }
        let rank = self.ranked().iter().position(|(k, _)| *k == kind)? + 1;
        Some(MissingNote {
            rank,
            impact,
            calls,
            reason: kind.label(),
        })
    }

    /// Highest impact first (weight x calls), then weight and label, so the
    /// order is deterministic.
    pub(super) fn ranked(&self) -> Vec<(Unsupported, u64)> {
        let mut v: Vec<(Unsupported, u64)> = self
            .missing
            .iter()
            .filter_map(|(w, e)| {
                let kind = [
                    Unsupported::BlockEnumeration,
                    Unsupported::ImmutableMutation,
                    Unsupported::UnknownObjectArgument,
                    Unsupported::InvalidRange,
                    Unsupported::StringBridge,
                ]
                .into_iter()
                .find(|k| k.weight() as u8 == *w)?;
                (e.calls > 0).then_some((kind, kind.weight() * e.calls))
            })
            .collect();
        v.sort_by(|a, b| {
            b.1.cmp(&a.1)
                .then(b.0.weight().cmp(&a.0.weight()))
                .then(a.0.label().cmp(b.0.label()))
        });
        v
    }
}

// ---- object store ----------------------------------------------------------

#[derive(Debug, Clone)]
struct Entry {
    ranges: RangeSet,
    mutable: bool,
}

/// Every live index set, keyed by its ObjC object id. `FrameworkState` owns one
/// of these; the guest sees ordinary `NSIndexSet` objects.
#[derive(Debug, Clone, Default)]
pub(super) struct IndexSets {
    objects: BTreeMap<u64, Entry>,
    missing: Accounting,
}

impl IndexSets {
    fn note(&mut self, kind: Unsupported, class: &str, selector: &str) {
        if let Some(n) = self.missing.note(kind, selector) {
            eprintln!(
                "[wineglass:nsindexset] missing-api rank=#{} [sel] {selector} class={class} \
                 impact={} calls={} reason={}",
                n.rank, n.impact, n.calls, n.reason
            );
        }
    }

    /// Ranked missing-API view, for tests and for a session summary.
    pub(super) fn missing_ranked(&self) -> Vec<(Unsupported, u64)> {
        self.missing.ranked()
    }

    fn insert_empty(&mut self, object: u64, mutable: bool) {
        self.objects.insert(
            object,
            Entry {
                ranges: RangeSet::default(),
                mutable,
            },
        );
    }

    /// Look up an object, creating an empty entry for an object this module did
    /// not allocate itself (a plain `alloc` answered by lib.rs, then `init`).
    fn entry(&mut self, object: u64, mutable: bool) -> &mut Entry {
        self.objects.entry(object).or_insert_with(|| Entry {
            ranges: RangeSet::default(),
            mutable,
        })
    }

    fn ranges(&self, object: u64) -> Option<&RangeSet> {
        self.objects.get(&object).map(|e| &e.ranges)
    }

    /// Class methods. Returns the new object id, `Some(0)` for a rejected call
    /// (Apple returns `nil`), or `None` when this is not our selector/class.
    pub(super) fn class_message(
        &mut self,
        alloc: &mut dyn FnMut(&str) -> u64,
        class: &str,
        selector: &str,
        args: &[u64; 8],
    ) -> Option<u64> {
        if !is_index_set_class(class) {
            return None;
        }
        // `+indexSet` et al. are declared on NSIndexSet and return `instancetype`,
        // so a message to NSMutableIndexSet yields a mutable set.
        let mutable = class == "NSMutableIndexSet";
        match selector {
            "indexSet" => {
                let id = alloc(class);
                self.insert_empty(id, mutable);
                Some(id)
            }
            "indexSetWithIndex:" => {
                let index = args[2];
                if !valid_index(index) {
                    self.note(Unsupported::InvalidRange, class, selector);
                    return Some(0);
                }
                let id = alloc(class);
                self.insert_empty(id, mutable);
                self.entry(id, mutable).ranges.add_index(index);
                Some(id)
            }
            "indexSetWithIndexesInRange:" => {
                let (location, length) = (args[2], args[3]);
                let Some(end) = range_end(location, length) else {
                    self.note(Unsupported::InvalidRange, class, selector);
                    return Some(0);
                };
                let id = alloc(class);
                self.insert_empty(id, mutable);
                self.entry(id, mutable).ranges.add_range(location, end);
                Some(id)
            }
            _ => None,
        }
    }

    /// Instance methods. `Some(value)` is the selector's return value, `None`
    /// means "not this module's selector".
    pub(super) fn instance_message(
        &mut self,
        io: &mut dyn GuestIo,
        alloc: &mut dyn FnMut(&str) -> u64,
        class: &str,
        receiver: u64,
        selector: &str,
        args: &[u64; 8],
    ) -> Option<u64> {
        if !is_index_set_class(class) {
            return None;
        }
        let class_mutable = class == "NSMutableIndexSet";
        match selector {
            "init" => {
                self.entry(receiver, class_mutable);
                Some(receiver)
            }
            "initWithIndex:" => {
                let index = args[2];
                let entry = self.entry(receiver, class_mutable);
                if valid_index(index) {
                    entry.ranges.add_index(index);
                } else {
                    self.note(Unsupported::InvalidRange, class, selector);
                }
                Some(receiver)
            }
            "initWithIndexesInRange:" => {
                let (location, length) = (args[2], args[3]);
                let entry = self.entry(receiver, class_mutable);
                match range_end(location, length) {
                    Some(end) => entry.ranges.add_range(location, end),
                    None => self.note(Unsupported::InvalidRange, class, selector),
                }
                Some(receiver)
            }
            "count" => Some(self.count_of(receiver)),
            "isEmpty" => Some(u64::from(self.count_of(receiver) == 0)),
            "firstIndex" => Some(self.first(receiver)),
            "lastIndex" => Some(self.last(receiver)),
            "indexGreaterThanIndex:" => Some(self.next_gt(receiver, args[2])),
            "indexLessThanIndex:" => Some(self.prev_lt(receiver, args[2])),
            "indexGreaterThanOrEqualToIndex:" => Some(self.next_ge(receiver, args[2])),
            "indexLessThanOrEqualToIndex:" => Some(self.prev_le(receiver, args[2])),
            "containsIndex:" => Some(u64::from(
                self.ranges(receiver).is_some_and(|r| r.contains(args[2])),
            )),
            "containsIndexesInRange:" => Some(u64::from(
                self.contains_range(receiver, args[2], args[3], class, selector),
            )),
            "intersectsIndexesInRange:" => Some(u64::from(
                self.intersects_range(receiver, args[2], args[3], class, selector),
            )),
            "countOfIndexesInRange:" => {
                Some(self.count_in(receiver, args[2], args[3], class, selector))
            }
            "containsIndexes:" => Some(u64::from(
                self.contains_indexes(receiver, args[2], class, selector),
            )),
            "isEqualToIndexSet:" => Some(u64::from(
                self.equals_object(receiver, args[2], class, selector),
            )),
            "isEqual:" => Some(u64::from(self.equals_is_equal(receiver, args[2]))),
            "hash" => Some(self.hash_of(receiver)),
            "getIndexes:maxCount:inIndexRange:" => {
                Some(self.get_indexes(io, receiver, args, class, selector))
            }
            "copy" | "copyWithZone:" => Some(self.copy_object(alloc, receiver, false)),
            "mutableCopy" | "mutableCopyWithZone:" => Some(self.copy_object(alloc, receiver, true)),
            "addIndex:" => Some(self.mutate_index(class, receiver, args[2], selector, true)),
            "removeIndex:" => Some(self.mutate_index(class, receiver, args[2], selector, false)),
            "addIndexesInRange:" => {
                Some(self.mutate_range(class, receiver, args[2], args[3], selector, true))
            }
            "removeIndexesInRange:" => {
                Some(self.mutate_range(class, receiver, args[2], args[3], selector, false))
            }
            "addIndexes:" => Some(self.mutate_set(class, receiver, args[2], selector, true)),
            "removeIndexes:" => Some(self.mutate_set(class, receiver, args[2], selector, false)),
            "removeAllIndexes" => {
                if !self.require_mutable(class, receiver, selector) {
                    return Some(0);
                }
                if let Some(entry) = self.objects.get_mut(&receiver) {
                    entry.ranges.clear();
                }
                Some(0)
            }
            "shiftIndexesStartingAtIndex:by:" => {
                Some(self.shift(class, receiver, args[2], args[3], selector))
            }
            // Block-based families and the string-returning descriptions: no
            // general guest-block invoke and no string bridge here.
            "enumerateIndexesUsingBlock:"
            | "enumerateRangesUsingBlock:"
            | "enumerateIndexesWithOptions:usingBlock:"
            | "enumerateRangesWithOptions:usingBlock:"
            | "enumerateRangesInRange:options:usingBlock:"
            | "indexPassingTest:"
            | "indexesPassingTest:"
            | "indexWithOptions:passingTest:"
            | "indexesWithOptions:passingTest:" => {
                self.note(Unsupported::BlockEnumeration, class, selector);
                Some(0)
            }
            "description" | "debugDescription" => {
                self.note(Unsupported::StringBridge, class, selector);
                Some(0)
            }
            _ => None,
        }
    }

    fn count_of(&self, receiver: u64) -> u64 {
        self.ranges(receiver).map_or(0, RangeSet::count)
    }

    fn first(&self, receiver: u64) -> u64 {
        self.ranges(receiver)
            .and_then(RangeSet::first)
            .unwrap_or(NS_NOT_FOUND)
    }

    fn last(&self, receiver: u64) -> u64 {
        self.ranges(receiver)
            .and_then(RangeSet::last)
            .unwrap_or(NS_NOT_FOUND)
    }

    fn next_gt(&self, receiver: u64, index: u64) -> u64 {
        self.ranges(receiver)
            .and_then(|r| r.next_gt(index))
            .unwrap_or(NS_NOT_FOUND)
    }

    fn next_ge(&self, receiver: u64, index: u64) -> u64 {
        self.ranges(receiver)
            .and_then(|r| r.next_ge(index))
            .unwrap_or(NS_NOT_FOUND)
    }

    fn prev_lt(&self, receiver: u64, index: u64) -> u64 {
        self.ranges(receiver)
            .and_then(|r| r.prev_lt(index))
            .unwrap_or(NS_NOT_FOUND)
    }

    fn prev_le(&self, receiver: u64, index: u64) -> u64 {
        self.ranges(receiver)
            .and_then(|r| r.prev_le(index))
            .unwrap_or(NS_NOT_FOUND)
    }

    fn contains_range(
        &mut self,
        receiver: u64,
        location: u64,
        length: u64,
        class: &str,
        selector: &str,
    ) -> bool {
        // A zero-length range is never "contained" (corelibs answers NO).
        if length == 0 {
            return false;
        }
        let Some(end) = range_end(location, length) else {
            self.note(Unsupported::InvalidRange, class, selector);
            return false;
        };
        self.ranges(receiver)
            .is_some_and(|r| r.contains_range(location, end))
    }

    fn intersects_range(
        &mut self,
        receiver: u64,
        location: u64,
        length: u64,
        class: &str,
        selector: &str,
    ) -> bool {
        if length == 0 {
            return false;
        }
        let Some(end) = range_end(location, length) else {
            self.note(Unsupported::InvalidRange, class, selector);
            return false;
        };
        self.ranges(receiver)
            .is_some_and(|r| r.intersects(location, end))
    }

    fn count_in(
        &mut self,
        receiver: u64,
        location: u64,
        length: u64,
        class: &str,
        selector: &str,
    ) -> u64 {
        if length == 0 {
            return 0;
        }
        let Some(end) = range_end(location, length) else {
            self.note(Unsupported::InvalidRange, class, selector);
            return 0;
        };
        self.ranges(receiver)
            .map_or(0, |r| r.count_in(location, end))
    }

    fn contains_indexes(&mut self, receiver: u64, other: u64, class: &str, selector: &str) -> bool {
        let Some(other_ranges) = self.objects.get(&other).map(|e| e.ranges.clone()) else {
            // Apple would trap on a non-index-set argument; NO is the safe
            // answer and the log says the operand was not ours.
            self.note(Unsupported::UnknownObjectArgument, class, selector);
            return false;
        };
        self.ranges(receiver)
            .is_some_and(|r| r.is_superset(&other_ranges))
    }

    fn equals_object(&mut self, receiver: u64, other: u64, class: &str, selector: &str) -> bool {
        let Some(other_ranges) = self.objects.get(&other).map(|e| e.ranges.clone()) else {
            self.note(Unsupported::UnknownObjectArgument, class, selector);
            return false;
        };
        self.ranges(receiver) == Some(&other_ranges)
    }

    /// `isEqual:` accepts any object, so an operand we do not own simply is not
    /// equal; that is the correct answer for every non-index-set and needs no
    /// log line.
    fn equals_is_equal(&self, receiver: u64, other: u64) -> bool {
        match (self.objects.get(&receiver), self.objects.get(&other)) {
            (Some(a), Some(b)) => a.ranges == b.ranges,
            _ => false,
        }
    }

    fn hash_of(&self, receiver: u64) -> u64 {
        const BASIS: u64 = 0xcbf2_9ce4_8422_2325;
        self.ranges(receiver).map_or(BASIS, |r| r.hash_into(BASIS))
    }

    fn copy_object(
        &mut self,
        alloc: &mut dyn FnMut(&str) -> u64,
        receiver: u64,
        mutable: bool,
    ) -> u64 {
        let ranges = self.ranges(receiver).cloned().unwrap_or_default();
        let class = if mutable {
            "NSMutableIndexSet"
        } else {
            "NSIndexSet"
        };
        let id = alloc(class);
        self.objects.insert(id, Entry { ranges, mutable });
        id
    }

    fn get_indexes(
        &mut self,
        io: &mut dyn GuestIo,
        receiver: u64,
        args: &[u64; 8],
        class: &str,
        selector: &str,
    ) -> u64 {
        let buffer = args[2];
        let requested = args[3];
        let range_ptr = args[4];
        // `nil` range means "all indexes in the set".
        let (start, end) = if range_ptr == 0 {
            (0, NS_NOT_FOUND)
        } else {
            let (Some(location), Some(length)) = (
                io.read_u64(range_ptr),
                io.read_u64(range_ptr.saturating_add(8)),
            ) else {
                eprintln!(
                    "[wineglass:nsindexset] unreadable inIndexRange pointer range=0x{range_ptr:x}"
                );
                return 0;
            };
            if length == 0 {
                return 0;
            }
            let Some(end) = range_end(location, length) else {
                self.note(Unsupported::InvalidRange, class, selector);
                return 0;
            };
            (location, end)
        };
        if requested == 0 || buffer == 0 || start >= end {
            return 0;
        }
        let limit = requested.min(MAX_GET_INDEXES);
        if requested > MAX_GET_INDEXES {
            eprintln!(
                "[wineglass:nsindexset] get-indexes clamped requested={requested} limit={MAX_GET_INDEXES}"
            );
        }
        let (values, last) = match self.ranges(receiver) {
            Some(r) => r.take_in_range(start, end, limit),
            None => (Vec::new(), None),
        };
        if values.is_empty() {
            return 0;
        }
        if !io.write_words(buffer, &values) {
            eprintln!(
                "[wineglass:nsindexset] guest write failed buffer=0x{buffer:x} count={}",
                values.len()
            );
            return 0;
        }
        if range_ptr != 0 {
            let last = last.unwrap_or(start);
            let next = last.saturating_add(1);
            let remaining = end.saturating_sub(next);
            let _ = io.write_words(range_ptr, &[next, remaining]);
        }
        values.len() as u64
    }

    fn require_mutable(&mut self, class: &str, receiver: u64, selector: &str) -> bool {
        // Prefer the object's own mutability; the runtime class is a fallback
        // for an object this module has not created yet.
        let mutable = match self.objects.get(&receiver) {
            Some(entry) => entry.mutable,
            None => class == "NSMutableIndexSet",
        };
        if !mutable {
            self.note(Unsupported::ImmutableMutation, class, selector);
            return false;
        }
        true
    }

    fn mutate_index(
        &mut self,
        class: &str,
        receiver: u64,
        index: u64,
        selector: &str,
        add: bool,
    ) -> u64 {
        if !self.require_mutable(class, receiver, selector) {
            return 0;
        }
        if !valid_index(index) {
            self.note(Unsupported::InvalidRange, class, selector);
            return 0;
        }
        if let Some(entry) = self.objects.get_mut(&receiver) {
            if add {
                entry.ranges.add_index(index);
            } else {
                entry.ranges.remove_index(index);
            }
        }
        0
    }

    fn mutate_range(
        &mut self,
        class: &str,
        receiver: u64,
        location: u64,
        length: u64,
        selector: &str,
        add: bool,
    ) -> u64 {
        if !self.require_mutable(class, receiver, selector) {
            return 0;
        }
        if length == 0 {
            // Documented: a zero-length range adds/removes nothing.
            return 0;
        }
        let Some(end) = range_end(location, length) else {
            self.note(Unsupported::InvalidRange, class, selector);
            return 0;
        };
        if let Some(entry) = self.objects.get_mut(&receiver) {
            if add {
                entry.ranges.add_range(location, end);
            } else {
                entry.ranges.remove_range(location, end);
            }
        }
        0
    }

    fn mutate_set(
        &mut self,
        class: &str,
        receiver: u64,
        other: u64,
        selector: &str,
        add: bool,
    ) -> u64 {
        if !self.require_mutable(class, receiver, selector) {
            return 0;
        }
        let Some(other_ranges) = self.objects.get(&other).map(|e| e.ranges.clone()) else {
            self.note(Unsupported::UnknownObjectArgument, class, selector);
            return 0;
        };
        if let Some(entry) = self.objects.get_mut(&receiver) {
            for &(a, b) in &other_ranges.ranges {
                if add {
                    entry.ranges.add_range(a, b);
                } else {
                    entry.ranges.remove_range(a, b);
                }
            }
        }
        0
    }

    /// `shiftIndexesStartingAtIndex:by:` — `delta` is an `NSInteger`, so the
    /// register is reinterpreted as signed. Apple raises when a shifted index
    /// would leave `0 .. NSNotFound`, so the whole shift is rejected atomically
    /// (no partial mutation) and logged.
    fn shift(
        &mut self,
        class: &str,
        receiver: u64,
        start: u64,
        delta_bits: u64,
        selector: &str,
    ) -> u64 {
        if !self.require_mutable(class, receiver, selector) {
            return 0;
        }
        let delta = delta_bits as i64;
        if delta == 0 || start == NS_NOT_FOUND {
            return 0;
        }
        let Some(current) = self.ranges(receiver).cloned() else {
            return 0;
        };
        let limit = i128::from(NS_NOT_FOUND);
        let mut shifted: Vec<(u64, u64)> = Vec::new();
        for &(a, b) in &current.ranges {
            if b <= start {
                continue; // entirely below the shift point
            }
            let from = a.max(start);
            let to = b;
            let new_from = i128::from(from) + i128::from(delta);
            let new_to = i128::from(to) + i128::from(delta);
            if new_from < 0 || new_to > limit || new_from >= new_to {
                self.note(Unsupported::InvalidRange, class, selector);
                return 0;
            }
            shifted.push((new_from as u64, new_to as u64));
        }
        // Build the result from the untouched prefix, then re-normalise.
        let mut ranges = RangeSet::default();
        for &(a, b) in &current.ranges {
            if a >= start {
                break;
            }
            ranges.add_range(a, b.min(start));
        }
        for (a, b) in shifted {
            ranges.add_range(a, b);
        }
        if let Some(entry) = self.objects.get_mut(&receiver) {
            entry.ranges = ranges;
        }
        0
    }
}

#[cfg(not(wg_core_only))]
mod host {
    use super::GuestIo;
    use super::*;
    use crate::{FrameworkState, GuestMemory, StubOutcome};
    use wineglass_runtime::stubs::StubArgs;

    /// Thin adapter so the core sees only the two memory operations it needs.
    struct StubIo<'a>(&'a mut GuestMemory);

    impl GuestIo for StubIo<'_> {
        fn read_u64(&self, address: u64) -> Option<u64> {
            if address == 0 {
                return None;
            }
            self.0.read_u64(address).ok()
        }

        fn write_words(&mut self, address: u64, words: &[u64]) -> bool {
            if address == 0 || words.is_empty() {
                return false;
            }
            let mut bytes = Vec::with_capacity(words.len() * 8);
            for word in words {
                bytes.extend_from_slice(&word.to_le_bytes());
            }
            self.0.write_bytes(address, &bytes).is_ok()
        }
    }

    /// Class-method selectors for `NSIndexSet` / `NSMutableIndexSet`.
    pub fn class_message(
        g: &mut FrameworkState,
        class: &str,
        selector: &str,
        a: &StubArgs,
    ) -> Option<StubOutcome> {
        if !is_index_set_class(class) {
            return None;
        }
        // `alloc` is answered generically by lib.rs; only the factories and
        // initialisers need this module's storage.
        if !matches!(
            selector,
            "indexSet" | "indexSetWithIndex:" | "indexSetWithIndexesInRange:"
        ) {
            return None;
        }
        let FrameworkState {
            nsindexset, objc, ..
        } = g;
        let id = nsindexset.class_message(
            &mut |name| objc.alloc_object(name),
            class,
            selector,
            &a.args,
        )?;
        Some(StubOutcome::Return(id))
    }

    /// Instance selectors for `NSIndexSet` / `NSMutableIndexSet`.
    pub fn instance_message(
        g: &mut FrameworkState,
        object: u64,
        name: &str,
        a: &StubArgs,
        mem: &mut GuestMemory,
    ) -> Option<StubOutcome> {
        let class = g
            .objc
            .object_class(object)
            .unwrap_or("NSIndexSet")
            .to_string();
        if !is_index_set_class(&class) {
            return None;
        }
        let FrameworkState {
            nsindexset, objc, ..
        } = g;
        let mut io = StubIo(mem);
        let value = nsindexset.instance_message(
            &mut io,
            &mut |cls| objc.alloc_object(cls),
            &class,
            object,
            name,
            &a.args,
        )?;
        Some(StubOutcome::Return(value))
    }
}

#[cfg(not(wg_core_only))]
pub(super) use host::{class_message, instance_message};

#[cfg(test)]
mod tests {
    use super::*;

    /// Minimal guest memory: word-addressed, sparse, little-endian.
    #[derive(Default)]
    struct FakeIo {
        words: BTreeMap<u64, u64>,
        writes: u64,
    }

    impl GuestIo for FakeIo {
        fn read_u64(&self, address: u64) -> Option<u64> {
            self.words.get(&address).copied()
        }

        fn write_words(&mut self, address: u64, words: &[u64]) -> bool {
            if address == 0 {
                return false;
            }
            for (i, word) in words.iter().enumerate() {
                self.words.insert(address + (i as u64) * 8, *word);
            }
            self.writes += 1;
            true
        }
    }

    struct Alloc {
        next: u64,
        classes: Vec<(u64, String)>,
    }

    impl Alloc {
        fn new() -> Self {
            Self {
                next: 0x1000,
                classes: Vec::new(),
            }
        }

        fn alloc(&mut self, class: &str) -> u64 {
            let id = self.next;
            self.next += 0x100;
            self.classes.push((id, class.to_string()));
            id
        }

        fn class_of(&self, id: u64) -> Option<&str> {
            self.classes
                .iter()
                .find(|(i, _)| *i == id)
                .map(|(_, c)| c.as_str())
        }
    }

    fn args(values: &[u64]) -> [u64; 8] {
        let mut out = [0u64; 8];
        for (i, v) in values.iter().enumerate() {
            out[i] = *v;
        }
        out
    }

    /// Call an instance selector, allocating into a scratch registry.
    fn call(
        sets: &mut IndexSets,
        alloc: &mut Alloc,
        io: &mut FakeIo,
        class: &str,
        receiver: u64,
        selector: &str,
        values: &[u64],
    ) -> u64 {
        let a = args(values);
        let value = sets
            .instance_message(io, &mut |c| alloc.alloc(c), class, receiver, selector, &a)
            .unwrap_or_else(|| panic!("selector {selector} not handled"));
        value
    }

    /// A mutable set built through the public object path, used as the base
    /// for most tests because it can be filled in any order.
    fn make_set(
        sets: &mut IndexSets,
        alloc: &mut Alloc,
        io: &mut FakeIo,
        ranges: &[(u64, u64)],
    ) -> u64 {
        let class = "NSMutableIndexSet";
        let a = args(&[0, 0]);
        let id = sets
            .class_message(&mut |c| alloc.alloc(c), class, "indexSet", &a)
            .expect("indexSet handled");
        for &(location, length) in ranges {
            call(
                sets,
                alloc,
                io,
                class,
                id,
                "addIndexesInRange:",
                &[0, 0, location, length],
            );
        }
        id
    }

    #[test]
    fn factories_and_initialisers_follow_documented_semantics() {
        let mut sets = IndexSets::default();
        let mut alloc = Alloc::new();
        let mut io = FakeIo::default();

        // +indexSet: empty, immutable text class.
        let ready = args(&[0, 0]);
        let empty = sets
            .class_message(&mut |c| alloc.alloc(c), "NSIndexSet", "indexSet", &ready)
            .unwrap();
        assert_eq!(alloc.class_of(empty), Some("NSIndexSet"));
        assert_eq!(
            call(
                &mut sets,
                &mut alloc,
                &mut io,
                "NSIndexSet",
                empty,
                "count",
                &[0, 0]
            ),
            0
        );
        assert_eq!(
            call(
                &mut sets,
                &mut alloc,
                &mut io,
                "NSIndexSet",
                empty,
                "isEmpty",
                &[0, 0]
            ),
            1
        );
        assert_eq!(
            call(
                &mut sets,
                &mut alloc,
                &mut io,
                "NSIndexSet",
                empty,
                "firstIndex",
                &[0, 0]
            ),
            NS_NOT_FOUND
        );

        // +indexSetWithIndex: one index.
        let one = sets
            .class_message(
                &mut |c| alloc.alloc(c),
                "NSIndexSet",
                "indexSetWithIndex:",
                &args(&[0, 0, 7]),
            )
            .unwrap();
        assert_eq!(
            call(
                &mut sets,
                &mut alloc,
                &mut io,
                "NSIndexSet",
                one,
                "count",
                &[0, 0]
            ),
            1
        );
        assert_eq!(
            call(
                &mut sets,
                &mut alloc,
                &mut io,
                "NSIndexSet",
                one,
                "containsIndex:",
                &[0, 0, 7]
            ),
            1
        );

        // Documented: a zero-length range is an empty index set.
        let zero = sets
            .class_message(
                &mut |c| alloc.alloc(c),
                "NSIndexSet",
                "indexSetWithIndexesInRange:",
                &args(&[0, 0, 42, 0]),
            )
            .unwrap();
        assert_ne!(zero, 0);
        assert_eq!(
            call(
                &mut sets,
                &mut alloc,
                &mut io,
                "NSIndexSet",
                zero,
                "count",
                &[0, 0]
            ),
            0
        );

        // firstIndex == location and count == length for a non-empty range.
        let block = sets
            .class_message(
                &mut |c| alloc.alloc(c),
                "NSIndexSet",
                "indexSetWithIndexesInRange:",
                &args(&[0, 0, 3, 4]),
            )
            .unwrap();
        assert_eq!(
            call(
                &mut sets,
                &mut alloc,
                &mut io,
                "NSIndexSet",
                block,
                "firstIndex",
                &[0, 0]
            ),
            3
        );
        assert_eq!(
            call(
                &mut sets,
                &mut alloc,
                &mut io,
                "NSIndexSet",
                block,
                "count",
                &[0, 0]
            ),
            4
        );

        // A range touching NSNotFound is not representable: documented nil.
        let bad = sets
            .class_message(
                &mut |c| alloc.alloc(c),
                "NSIndexSet",
                "indexSetWithIndexesInRange:",
                &args(&[0, 0, NS_NOT_FOUND - 1, 2]),
            )
            .unwrap();
        assert_eq!(bad, 0);
        // ...and an overflowing range too (location + length wraps).
        let overflow = sets
            .class_message(
                &mut |c| alloc.alloc(c),
                "NSIndexSet",
                "indexSetWithIndexesInRange:",
                &args(&[0, 0, NS_NOT_FOUND, 4]),
            )
            .unwrap();
        assert_eq!(overflow, 0);

        // A message to NSMutableIndexSet yields a mutable instance, because the
        // factories are declared on NSIndexSet and return instancetype.
        let mutable = sets
            .class_message(
                &mut |c| alloc.alloc(c),
                "NSMutableIndexSet",
                "indexSet",
                &ready,
            )
            .unwrap();
        assert_eq!(alloc.class_of(mutable), Some("NSMutableIndexSet"));
        call(
            &mut sets,
            &mut alloc,
            &mut io,
            "NSMutableIndexSet",
            mutable,
            "addIndex:",
            &[0, 0, 5],
        );
        assert_eq!(
            call(
                &mut sets,
                &mut alloc,
                &mut io,
                "NSMutableIndexSet",
                mutable,
                "count",
                &[0, 0]
            ),
            1
        );

        // -init / -initWithIndex: / -initWithIndexesInRange:
        let raw = 0x9000;
        assert_eq!(
            call(
                &mut sets,
                &mut alloc,
                &mut io,
                "NSIndexSet",
                raw,
                "initWithIndex:",
                &[0, 0, 11]
            ),
            raw
        );
        assert_eq!(
            call(
                &mut sets,
                &mut alloc,
                &mut io,
                "NSIndexSet",
                raw,
                "count",
                &[0, 0]
            ),
            1
        );
        let raw2 = 0x9100;
        call(
            &mut sets,
            &mut alloc,
            &mut io,
            "NSIndexSet",
            raw2,
            "initWithIndexesInRange:",
            &[0, 0, 4, 3],
        );
        assert_eq!(
            call(
                &mut sets,
                &mut alloc,
                &mut io,
                "NSIndexSet",
                raw2,
                "count",
                &[0, 0]
            ),
            3
        );
        let raw3 = 0x9200;
        assert_eq!(
            call(
                &mut sets,
                &mut alloc,
                &mut io,
                "NSIndexSet",
                raw3,
                "init",
                &[0, 0]
            ),
            raw3
        );
        assert_eq!(
            call(
                &mut sets,
                &mut alloc,
                &mut io,
                "NSIndexSet",
                raw3,
                "count",
                &[0, 0]
            ),
            0
        );
    }

    #[test]
    fn counting_and_neighbour_searches_match_documented_bounds() {
        let mut sets = IndexSets::default();
        let mut alloc = Alloc::new();
        let mut io = FakeIo::default();
        let set = make_set(&mut sets, &mut alloc, &mut io, &[(2, 3), (10, 1)]);
        let class = "NSMutableIndexSet";

        // {2,3,4,10}
        assert_eq!(
            call(&mut sets, &mut alloc, &mut io, class, set, "count", &[0, 0]),
            4
        );
        assert_eq!(
            call(
                &mut sets,
                &mut alloc,
                &mut io,
                class,
                set,
                "isEmpty",
                &[0, 0]
            ),
            0
        );
        assert_eq!(
            call(
                &mut sets,
                &mut alloc,
                &mut io,
                class,
                set,
                "firstIndex",
                &[0, 0]
            ),
            2
        );
        assert_eq!(
            call(
                &mut sets,
                &mut alloc,
                &mut io,
                class,
                set,
                "lastIndex",
                &[0, 0]
            ),
            10
        );

        // indexGreaterThanIndex:
        assert_eq!(
            call(
                &mut sets,
                &mut alloc,
                &mut io,
                class,
                set,
                "indexGreaterThanIndex:",
                &[0, 0, 2]
            ),
            3
        );
        assert_eq!(
            call(
                &mut sets,
                &mut alloc,
                &mut io,
                class,
                set,
                "indexGreaterThanIndex:",
                &[0, 0, 4]
            ),
            10
        );
        assert_eq!(
            call(
                &mut sets,
                &mut alloc,
                &mut io,
                class,
                set,
                "indexGreaterThanIndex:",
                &[0, 0, 10]
            ),
            NS_NOT_FOUND
        );
        // indexGreaterThanOrEqualToIndex:
        assert_eq!(
            call(
                &mut sets,
                &mut alloc,
                &mut io,
                class,
                set,
                "indexGreaterThanOrEqualToIndex:",
                &[0, 0, 3]
            ),
            3
        );
        assert_eq!(
            call(
                &mut sets,
                &mut alloc,
                &mut io,
                class,
                set,
                "indexGreaterThanOrEqualToIndex:",
                &[0, 0, 5]
            ),
            10
        );
        // indexLessThanIndex:
        assert_eq!(
            call(
                &mut sets,
                &mut alloc,
                &mut io,
                class,
                set,
                "indexLessThanIndex:",
                &[0, 0, 10]
            ),
            4
        );
        assert_eq!(
            call(
                &mut sets,
                &mut alloc,
                &mut io,
                class,
                set,
                "indexLessThanIndex:",
                &[0, 0, 0]
            ),
            NS_NOT_FOUND
        );
        // indexLessThanOrEqualToIndex:
        assert_eq!(
            call(
                &mut sets,
                &mut alloc,
                &mut io,
                class,
                set,
                "indexLessThanOrEqualToIndex:",
                &[0, 0, 9]
            ),
            4
        );
        assert_eq!(
            call(
                &mut sets,
                &mut alloc,
                &mut io,
                class,
                set,
                "indexLessThanOrEqualToIndex:",
                &[0, 0, 10]
            ),
            10
        );
        // A single-index set and the NSNotFound sentinel at the top end.
        assert_eq!(
            call(
                &mut sets,
                &mut alloc,
                &mut io,
                class,
                set,
                "indexGreaterThanIndex:",
                &[0, 0, NS_NOT_FOUND]
            ),
            NS_NOT_FOUND
        );
    }

    #[test]
    fn membership_family_matches_documented_semantics() {
        let mut sets = IndexSets::default();
        let mut alloc = Alloc::new();
        let mut io = FakeIo::default();
        let set = make_set(&mut sets, &mut alloc, &mut io, &[(2, 3), (10, 1)]);
        let class = "NSMutableIndexSet";

        assert_eq!(
            call(
                &mut sets,
                &mut alloc,
                &mut io,
                class,
                set,
                "containsIndex:",
                &[0, 0, 4]
            ),
            1
        );
        assert_eq!(
            call(
                &mut sets,
                &mut alloc,
                &mut io,
                class,
                set,
                "containsIndex:",
                &[0, 0, 5]
            ),
            0
        );
        // Full range inside one stored run, and a straddling range.
        assert_eq!(
            call(
                &mut sets,
                &mut alloc,
                &mut io,
                class,
                set,
                "containsIndexesInRange:",
                &[0, 0, 2, 3]
            ),
            1
        );
        assert_eq!(
            call(
                &mut sets,
                &mut alloc,
                &mut io,
                class,
                set,
                "containsIndexesInRange:",
                &[0, 0, 2, 4]
            ),
            0
        );
        // Documented/corelibs: a zero-length range is not contained.
        assert_eq!(
            call(
                &mut sets,
                &mut alloc,
                &mut io,
                class,
                set,
                "containsIndexesInRange:",
                &[0, 0, 2, 0]
            ),
            0
        );
        assert_eq!(
            call(
                &mut sets,
                &mut alloc,
                &mut io,
                class,
                set,
                "intersectsIndexesInRange:",
                &[0, 0, 4, 2]
            ),
            1
        );
        assert_eq!(
            call(
                &mut sets,
                &mut alloc,
                &mut io,
                class,
                set,
                "intersectsIndexesInRange:",
                &[0, 0, 5, 5]
            ),
            0
        );
        assert_eq!(
            call(
                &mut sets,
                &mut alloc,
                &mut io,
                class,
                set,
                "intersectsIndexesInRange:",
                &[0, 0, 5, 0]
            ),
            0
        );
        assert_eq!(
            call(
                &mut sets,
                &mut alloc,
                &mut io,
                class,
                set,
                "countOfIndexesInRange:",
                &[0, 0, 0, 5]
            ),
            3
        );
        assert_eq!(
            call(
                &mut sets,
                &mut alloc,
                &mut io,
                class,
                set,
                "countOfIndexesInRange:",
                &[0, 0, 3, 8]
            ),
            3,
            "range [3,11) holds 3, 4 and 10"
        );

        // containsIndexes: over another set object.
        let subset = make_set(&mut sets, &mut alloc, &mut io, &[(2, 3)]);
        assert_eq!(
            call(
                &mut sets,
                &mut alloc,
                &mut io,
                class,
                set,
                "containsIndexes:",
                &[0, 0, subset]
            ),
            1
        );
        assert_eq!(
            call(
                &mut sets,
                &mut alloc,
                &mut io,
                class,
                subset,
                "containsIndexes:",
                &[0, 0, set]
            ),
            0
        );
        // An operand this module never allocated is a logged NO, never a trap.
        let before = sets.missing_ranked().len();
        assert_eq!(
            call(
                &mut sets,
                &mut alloc,
                &mut io,
                class,
                set,
                "containsIndexes:",
                &[0, 0, 0xdead]
            ),
            0
        );
        assert_eq!(sets.missing_ranked().len(), before + 1);
        // Overflowing range: documented domain violated, so NO and one log.
        assert_eq!(
            call(
                &mut sets,
                &mut alloc,
                &mut io,
                class,
                set,
                "countOfIndexesInRange:",
                &[0, 0, NS_NOT_FOUND, 2]
            ),
            0
        );
    }

    #[test]
    fn get_indexes_respects_buffer_limit_range_and_writeback() {
        let mut sets = IndexSets::default();
        let mut alloc = Alloc::new();
        let mut io = FakeIo::default();
        let set = make_set(&mut sets, &mut alloc, &mut io, &[(2, 3), (10, 1)]);
        let class = "NSMutableIndexSet";

        // Buffer of 2 with no range pointer: copies the two lowest indexes.
        let copied = call(
            &mut sets,
            &mut alloc,
            &mut io,
            class,
            set,
            "getIndexes:maxCount:inIndexRange:",
            &[0, 0, 0x8000, 2, 0],
        );
        assert_eq!(copied, 2);
        assert_eq!(io.read_u64(0x8000), Some(2));
        assert_eq!(io.read_u64(0x8008), Some(3));

        // Buffer big enough for everything: 4 indexes, no overrun.
        let copied = call(
            &mut sets,
            &mut alloc,
            &mut io,
            class,
            set,
            "getIndexes:maxCount:inIndexRange:",
            &[0, 0, 0x8100, 16, 0],
        );
        assert_eq!(copied, 4);
        assert_eq!(io.read_u64(0x8100), Some(2));
        assert_eq!(io.read_u64(0x8118), Some(10));
        assert_eq!(io.read_u64(0x8120), None);

        // With an inIndexRange: location 3 length 5 -> only 3 and 4 qualify
        // (10 is past the range); the range is rewritten to start after the
        // last index copied.
        io.write_words(0x8200, &[3, 5]);
        let copied = call(
            &mut sets,
            &mut alloc,
            &mut io,
            class,
            set,
            "getIndexes:maxCount:inIndexRange:",
            &[0, 0, 0x8300, 16, 0x8200],
        );
        assert_eq!(copied, 2);
        assert_eq!(io.read_u64(0x8300), Some(3));
        assert_eq!(io.read_u64(0x8308), Some(4));
        assert_eq!(
            io.read_u64(0x8310),
            None,
            "10 is outside the requested range"
        );
        assert_eq!(io.read_u64(0x8200), Some(5), "range starts after last copy");
        assert_eq!(io.read_u64(0x8208), Some(3), "indexes 5..8 were not copied");

        // Zero-length inIndexRange copies nothing.
        io.write_words(0x8400, &[0, 0]);
        let copied = call(
            &mut sets,
            &mut alloc,
            &mut io,
            class,
            set,
            "getIndexes:maxCount:inIndexRange:",
            &[0, 0, 0x8500, 8, 0x8400],
        );
        assert_eq!(copied, 0);
        assert_eq!(io.read_u64(0x8500), None);

        // maxCount 0 copies nothing but is still a handled call.
        let copied = call(
            &mut sets,
            &mut alloc,
            &mut io,
            class,
            set,
            "getIndexes:maxCount:inIndexRange:",
            &[0, 0, 0x8600, 0, 0],
        );
        assert_eq!(copied, 0);

        // A four-billion-index range must not be materialised: only the
        // requested words are produced.
        let huge = make_set(&mut sets, &mut alloc, &mut io, &[(0, 4_000_000_000)]);
        let copied = call(
            &mut sets,
            &mut alloc,
            &mut io,
            class,
            huge,
            "getIndexes:maxCount:inIndexRange:",
            &[0, 0, 0x8700, 4, 0],
        );
        assert_eq!(copied, 4);
        assert_eq!(io.read_u64(0x8718), Some(3));
        assert_eq!(
            call(
                &mut sets,
                &mut alloc,
                &mut io,
                class,
                huge,
                "count",
                &[0, 0]
            ),
            4_000_000_000
        );
    }

    #[test]
    fn equality_hash_and_is_equal_agree() {
        let mut sets = IndexSets::default();
        let mut alloc = Alloc::new();
        let mut io = FakeIo::default();
        // Same contents, built through different mutation orders.
        let a = make_set(&mut sets, &mut alloc, &mut io, &[(2, 3)]);
        let b = make_set(&mut sets, &mut alloc, &mut io, &[]);
        for index in [4, 2, 3] {
            call(
                &mut sets,
                &mut alloc,
                &mut io,
                "NSMutableIndexSet",
                b,
                "addIndex:",
                &[0, 0, index],
            );
        }
        let d = make_set(&mut sets, &mut alloc, &mut io, &[(2, 2), (4, 1)]);
        let class = "NSMutableIndexSet";

        assert_eq!(
            call(
                &mut sets,
                &mut alloc,
                &mut io,
                class,
                a,
                "isEqualToIndexSet:",
                &[0, 0, b]
            ),
            1
        );
        assert_eq!(
            call(
                &mut sets,
                &mut alloc,
                &mut io,
                class,
                a,
                "isEqual:",
                &[0, 0, d]
            ),
            1
        );
        assert_eq!(
            call(&mut sets, &mut alloc, &mut io, class, a, "hash", &[0, 0]),
            call(&mut sets, &mut alloc, &mut io, class, b, "hash", &[0, 0]),
            "equal sets must hash equally"
        );
        // Different contents: unequal, and hash should differ in practice.
        call(
            &mut sets,
            &mut alloc,
            &mut io,
            class,
            b,
            "addIndex:",
            &[0, 0, 99],
        );
        assert_eq!(
            call(
                &mut sets,
                &mut alloc,
                &mut io,
                class,
                a,
                "isEqualToIndexSet:",
                &[0, 0, b]
            ),
            0
        );
        assert_eq!(
            call(
                &mut sets,
                &mut alloc,
                &mut io,
                class,
                a,
                "isEqual:",
                &[0, 0, b]
            ),
            0
        );
        assert_ne!(
            call(&mut sets, &mut alloc, &mut io, class, a, "hash", &[0, 0]),
            call(&mut sets, &mut alloc, &mut io, class, b, "hash", &[0, 0])
        );
        // isEqual: against something that is not an index set is simply NO.
        assert_eq!(
            call(
                &mut sets,
                &mut alloc,
                &mut io,
                class,
                a,
                "isEqual:",
                &[0, 0, 0x123]
            ),
            0
        );
    }

    #[test]
    fn copy_and_mutable_copy_are_independent_and_correctly_typed() {
        let mut sets = IndexSets::default();
        let mut alloc = Alloc::new();
        let mut io = FakeIo::default();
        let mutable = make_set(&mut sets, &mut alloc, &mut io, &[(1, 2)]);

        let copied = call(
            &mut sets,
            &mut alloc,
            &mut io,
            "NSMutableIndexSet",
            mutable,
            "copy",
            &[0, 0],
        );
        assert_eq!(
            alloc.class_of(copied),
            Some("NSIndexSet"),
            "copy of mutable is immutable"
        );
        let mutable_copy = call(
            &mut sets,
            &mut alloc,
            &mut io,
            "NSMutableIndexSet",
            mutable,
            "mutableCopy",
            &[0, 0],
        );
        assert_eq!(alloc.class_of(mutable_copy), Some("NSMutableIndexSet"));

        // Copies carry the same contents...
        assert_eq!(
            call(
                &mut sets,
                &mut alloc,
                &mut io,
                "NSIndexSet",
                copied,
                "count",
                &[0, 0]
            ),
            2
        );
        // ...and are independent of later mutation of the original.
        call(
            &mut sets,
            &mut alloc,
            &mut io,
            "NSMutableIndexSet",
            mutable,
            "addIndex:",
            &[0, 0, 40],
        );
        assert_eq!(
            call(
                &mut sets,
                &mut alloc,
                &mut io,
                "NSIndexSet",
                copied,
                "count",
                &[0, 0]
            ),
            2
        );
        assert_eq!(
            call(
                &mut sets,
                &mut alloc,
                &mut io,
                "NSIndexSet",
                copied,
                "containsIndex:",
                &[0, 0, 40]
            ),
            0
        );
        // A copied immutable set rejects mutation with a logged line.
        let before = sets.missing_ranked().len();
        assert_eq!(
            call(
                &mut sets,
                &mut alloc,
                &mut io,
                "NSIndexSet",
                copied,
                "addIndex:",
                &[0, 0, 7]
            ),
            0
        );
        assert_eq!(
            call(
                &mut sets,
                &mut alloc,
                &mut io,
                "NSIndexSet",
                copied,
                "count",
                &[0, 0]
            ),
            2,
            "immutable set unchanged"
        );
        assert_eq!(sets.missing_ranked().len(), before + 1);
        // copyWithZone:/mutableCopyWithZone: carry the zone argument and work.
        let zoned = call(
            &mut sets,
            &mut alloc,
            &mut io,
            "NSMutableIndexSet",
            mutable,
            "mutableCopyWithZone:",
            &[0, 0, 0],
        );
        assert_eq!(alloc.class_of(zoned), Some("NSMutableIndexSet"));
        assert_eq!(
            call(
                &mut sets,
                &mut alloc,
                &mut io,
                "NSMutableIndexSet",
                zoned,
                "count",
                &[0, 0]
            ),
            3
        );
    }

    #[test]
    fn mutable_add_remove_families_normalise_ranges() {
        let mut sets = IndexSets::default();
        let mut alloc = Alloc::new();
        let mut io = FakeIo::default();
        let set = make_set(&mut sets, &mut alloc, &mut io, &[]);
        let class = "NSMutableIndexSet";

        // addIndex: merges adjacent single indexes into one run.
        for index in [5, 6, 7, 9] {
            call(
                &mut sets,
                &mut alloc,
                &mut io,
                class,
                set,
                "addIndex:",
                &[0, 0, index],
            );
        }
        assert_eq!(
            call(&mut sets, &mut alloc, &mut io, class, set, "count", &[0, 0]),
            4
        );
        // addIndexesInRange: bridging 8 closes the gap into one run 5..=9.
        call(
            &mut sets,
            &mut alloc,
            &mut io,
            class,
            set,
            "addIndexesInRange:",
            &[0, 0, 8, 1],
        );
        assert_eq!(
            call(&mut sets, &mut alloc, &mut io, class, set, "count", &[0, 0]),
            5
        );
        assert_eq!(
            call(
                &mut sets,
                &mut alloc,
                &mut io,
                class,
                set,
                "firstIndex",
                &[0, 0]
            ),
            5
        );
        assert_eq!(
            call(
                &mut sets,
                &mut alloc,
                &mut io,
                class,
                set,
                "lastIndex",
                &[0, 0]
            ),
            9
        );

        // removeIndex: splits a run.
        call(
            &mut sets,
            &mut alloc,
            &mut io,
            class,
            set,
            "removeIndex:",
            &[0, 0, 7],
        );
        assert_eq!(
            call(&mut sets, &mut alloc, &mut io, class, set, "count", &[0, 0]),
            4
        );
        assert_eq!(
            call(
                &mut sets,
                &mut alloc,
                &mut io,
                class,
                set,
                "containsIndex:",
                &[0, 0, 7]
            ),
            0
        );

        // addIndexes: union with another set.
        let other = make_set(&mut sets, &mut alloc, &mut io, &[(20, 2), (5, 1)]);
        call(
            &mut sets,
            &mut alloc,
            &mut io,
            class,
            set,
            "addIndexes:",
            &[0, 0, other],
        );
        assert_eq!(
            call(&mut sets, &mut alloc, &mut io, class, set, "count", &[0, 0]),
            6
        );
        assert_eq!(
            call(
                &mut sets,
                &mut alloc,
                &mut io,
                class,
                set,
                "containsIndex:",
                &[0, 0, 21]
            ),
            1
        );

        // removeIndexesInRange: removes across runs.
        call(
            &mut sets,
            &mut alloc,
            &mut io,
            class,
            set,
            "removeIndexesInRange:",
            &[0, 0, 5, 4],
        );
        assert_eq!(
            call(&mut sets, &mut alloc, &mut io, class, set, "count", &[0, 0]),
            3
        );
        assert_eq!(
            call(
                &mut sets,
                &mut alloc,
                &mut io,
                class,
                set,
                "containsIndex:",
                &[0, 0, 5]
            ),
            0
        );
        assert_eq!(
            call(
                &mut sets,
                &mut alloc,
                &mut io,
                class,
                set,
                "containsIndex:",
                &[0, 0, 9]
            ),
            1
        );

        // removeIndexes: difference with another set, then removeAllIndexes.
        let remove = make_set(&mut sets, &mut alloc, &mut io, &[(9, 1)]);
        call(
            &mut sets,
            &mut alloc,
            &mut io,
            class,
            set,
            "removeIndexes:",
            &[0, 0, remove],
        );
        assert_eq!(
            call(&mut sets, &mut alloc, &mut io, class, set, "count", &[0, 0]),
            2
        );
        call(
            &mut sets,
            &mut alloc,
            &mut io,
            class,
            set,
            "removeAllIndexes",
            &[0, 0],
        );
        assert_eq!(
            call(&mut sets, &mut alloc, &mut io, class, set, "count", &[0, 0]),
            0
        );
        assert_eq!(
            call(
                &mut sets,
                &mut alloc,
                &mut io,
                class,
                set,
                "isEmpty",
                &[0, 0]
            ),
            1
        );

        // Removing an absent index or a zero-length range is a legal no-op.
        call(
            &mut sets,
            &mut alloc,
            &mut io,
            class,
            set,
            "removeIndex:",
            &[0, 0, 3],
        );
        call(
            &mut sets,
            &mut alloc,
            &mut io,
            class,
            set,
            "removeIndexesInRange:",
            &[0, 0, 0, 0],
        );
        call(
            &mut sets,
            &mut alloc,
            &mut io,
            class,
            set,
            "addIndexesInRange:",
            &[0, 0, 0, 0],
        );
        assert_eq!(
            call(&mut sets, &mut alloc, &mut io, class, set, "count", &[0, 0]),
            0
        );
    }

    #[test]
    fn shift_indexes_moves_only_the_tail_and_rejects_underflow() {
        let mut sets = IndexSets::default();
        let mut alloc = Alloc::new();
        let mut io = FakeIo::default();
        let set = make_set(&mut sets, &mut alloc, &mut io, &[(1, 2), (10, 2)]);
        let class = "NSMutableIndexSet";

        // shift starting at 10 by +5: {1,2,10,11} -> {1,2,15,16}
        call(
            &mut sets,
            &mut alloc,
            &mut io,
            class,
            set,
            "shiftIndexesStartingAtIndex:by:",
            &[0, 0, 10, 5],
        );
        assert_eq!(
            call(&mut sets, &mut alloc, &mut io, class, set, "count", &[0, 0]),
            4
        );
        assert_eq!(
            call(
                &mut sets,
                &mut alloc,
                &mut io,
                class,
                set,
                "containsIndex:",
                &[0, 0, 10]
            ),
            0
        );
        assert_eq!(
            call(
                &mut sets,
                &mut alloc,
                &mut io,
                class,
                set,
                "containsIndex:",
                &[0, 0, 15]
            ),
            1
        );
        assert_eq!(
            call(
                &mut sets,
                &mut alloc,
                &mut io,
                class,
                set,
                "containsIndex:",
                &[0, 0, 16]
            ),
            1
        );

        // Negative delta shifting down into the lower run: {15,16} by -13 from
        // 15 -> 2,3, so the set becomes {1,2,3}. Adjacent merge must keep one
        // normalised run.
        call(
            &mut sets,
            &mut alloc,
            &mut io,
            class,
            set,
            "shiftIndexesStartingAtIndex:by:",
            &[0, 0, 15, (-13i64) as u64],
        );
        assert_eq!(
            call(&mut sets, &mut alloc, &mut io, class, set, "count", &[0, 0]),
            3
        );
        assert_eq!(
            call(
                &mut sets,
                &mut alloc,
                &mut io,
                class,
                set,
                "containsIndex:",
                &[0, 0, 3]
            ),
            1
        );
        assert_eq!(
            call(
                &mut sets,
                &mut alloc,
                &mut io,
                class,
                set,
                "lastIndex",
                &[0, 0]
            ),
            3
        );

        // Underflow: index 1 shifted by -2 lands at -1, outside the domain, so
        // Apple raises; here nothing changes and one line is logged.
        let before = sets.missing_ranked().len();
        call(
            &mut sets,
            &mut alloc,
            &mut io,
            class,
            set,
            "shiftIndexesStartingAtIndex:by:",
            &[0, 0, 0, (-2i64) as u64],
        );
        assert_eq!(
            call(&mut sets, &mut alloc, &mut io, class, set, "count", &[0, 0]),
            3
        );
        assert_eq!(
            call(
                &mut sets,
                &mut alloc,
                &mut io,
                class,
                set,
                "firstIndex",
                &[0, 0]
            ),
            1
        );
        assert_eq!(sets.missing_ranked().len(), before + 1);

        // A legal shift down to index 0 must work: {1,2,3} by -1 -> {0,1,2}.
        call(
            &mut sets,
            &mut alloc,
            &mut io,
            class,
            set,
            "shiftIndexesStartingAtIndex:by:",
            &[0, 0, 0, (-1i64) as u64],
        );
        assert_eq!(
            call(&mut sets, &mut alloc, &mut io, class, set, "count", &[0, 0]),
            3
        );
        assert_eq!(
            call(
                &mut sets,
                &mut alloc,
                &mut io,
                class,
                set,
                "firstIndex",
                &[0, 0]
            ),
            0
        );
        assert_eq!(
            sets.missing_ranked().len(),
            before + 1,
            "legal shifts never log"
        );

        // delta 0 and a start past the top are no-ops.
        call(
            &mut sets,
            &mut alloc,
            &mut io,
            class,
            set,
            "shiftIndexesStartingAtIndex:by:",
            &[0, 0, 1, 0],
        );
        call(
            &mut sets,
            &mut alloc,
            &mut io,
            class,
            set,
            "shiftIndexesStartingAtIndex:by:",
            &[0, 0, NS_NOT_FOUND, 5],
        );
        assert_eq!(
            call(&mut sets, &mut alloc, &mut io, class, set, "count", &[0, 0]),
            3
        );
    }

    #[test]
    fn block_and_string_paths_log_a_ranked_missing_api_line() {
        let mut sets = IndexSets::default();
        let mut alloc = Alloc::new();
        let mut io = FakeIo::default();
        let set = make_set(&mut sets, &mut alloc, &mut io, &[(1, 1)]);
        let class = "NSMutableIndexSet";

        for selector in [
            "enumerateIndexesUsingBlock:",
            "enumerateRangesUsingBlock:",
            "enumerateIndexesWithOptions:usingBlock:",
            "enumerateRangesWithOptions:usingBlock:",
            "enumerateRangesInRange:options:usingBlock:",
            "indexPassingTest:",
            "indexesPassingTest:",
            "indexWithOptions:passingTest:",
            "indexesWithOptions:passingTest:",
        ] {
            assert_eq!(
                call(
                    &mut sets,
                    &mut alloc,
                    &mut io,
                    class,
                    set,
                    selector,
                    &[0, 0, 0x5000, 0]
                ),
                0,
                "{selector} answers the safe default"
            );
        }
        // One kind accumulates calls across all nine selectors; impact is
        // weight x calls and it outranks every lower-weight kind.
        let ranked = sets.missing_ranked();
        assert_eq!(ranked[0].0, Unsupported::BlockEnumeration);
        assert_eq!(ranked[0].1, 5 * 9);

        call(
            &mut sets,
            &mut alloc,
            &mut io,
            class,
            set,
            "description",
            &[0, 0],
        );
        let ranked = sets.missing_ranked();
        assert!(ranked.iter().any(|(k, _)| *k == Unsupported::StringBridge));

        // A repeated selector keeps counting calls without a new log line, so
        // a looping guest cannot flood the log.
        let mut accounting = Accounting::default();
        let first = accounting
            .note(Unsupported::BlockEnumeration, "enumerateIndexesUsingBlock:")
            .expect("first sighting logs");
        assert_eq!(first.calls, 1);
        for _ in 0..254 {
            assert!(accounting
                .note(Unsupported::BlockEnumeration, "enumerateIndexesUsingBlock:")
                .is_none());
        }
        let at_256 = accounting
            .note(Unsupported::BlockEnumeration, "enumerateIndexesUsingBlock:")
            .expect("every 256th call logs again");
        assert_eq!(at_256.calls, 256);
        assert_eq!(at_256.impact, 5 * 256);
        assert_eq!(at_256.rank, 1);
        assert_eq!(at_256.reason, "block-enumeration-unavailable");
    }

    #[test]
    fn unsupported_kinds_rank_by_weight_times_calls() {
        let mut a = Accounting::default();
        a.note(Unsupported::StringBridge, "description");
        a.note(Unsupported::InvalidRange, "addIndexesInRange:");
        let mutation = a
            .note(Unsupported::ImmutableMutation, "addIndex:")
            .expect("first sighting");
        assert_eq!(mutation.rank, 1, "weight 4 outranks weight 2 and 1");
        assert_eq!(mutation.impact, 4);
        let ranked = a.ranked();
        assert_eq!(ranked.len(), 3);
        assert_eq!(ranked[0].0, Unsupported::ImmutableMutation);
        assert_eq!(ranked[1].0, Unsupported::InvalidRange);
        assert_eq!(ranked[2].0, Unsupported::StringBridge);
        // A second immutable mutation overtakes nothing but doubles impact.
        a.note(Unsupported::InvalidRange, "addIndexesInRange:");
        assert_eq!(a.ranked()[0].0, Unsupported::ImmutableMutation);
        assert_eq!(a.ranked()[0].1, 4);
        assert_eq!(a.ranked()[1].1, 4, "invalid range weight 2 x calls 2");
        // Ties break deterministically by weight then label.
        assert_eq!(a.ranked()[1].0, Unsupported::InvalidRange);
    }

    /// Deterministic xorshift so a failure is reproducible from the seed.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }
        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
    }

    /// Differential test: every query the module exposes must agree with a
    /// naive `BTreeSet` model over the same operation stream. This is what
    /// catches normalisation bugs that hand-written vectors miss.
    #[test]
    fn range_set_matches_a_naive_model_under_random_operations() {
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        let mut set = RangeSet::default();
        let mut model = std::collections::BTreeSet::<u64>::new();
        const DOMAIN: u64 = 160;

        for _ in 0..2_000 {
            match rng.below(3) {
                0 => {
                    let index = rng.below(DOMAIN);
                    set.add_index(index);
                    model.insert(index);
                }
                1 => {
                    let index = rng.below(DOMAIN);
                    set.remove_index(index);
                    model.remove(&index);
                }
                _ => {
                    let start = rng.below(DOMAIN);
                    let length = rng.below(12);
                    let end = start + length;
                    set.add_range(start, end);
                    model.extend(start..end);
                }
            }
            // Structural invariants: sorted, disjoint, non-adjacent, non-empty.
            for pair in set.ranges.windows(2) {
                assert!(pair[0].1 < pair[1].0, "ranges must stay normalised");
            }
            assert!(set.ranges.iter().all(|&(a, b)| a < b));
        }

        assert_eq!(set.count(), model.len() as u64, "count");
        assert_eq!(set.first(), model.iter().next().copied(), "firstIndex");
        assert_eq!(set.last(), model.iter().next_back().copied(), "lastIndex");

        for index in 0..=DOMAIN {
            assert_eq!(
                set.contains(index),
                model.contains(&index),
                "contains {index}"
            );
            let gt = model.range(index + 1..).next().copied();
            assert_eq!(set.next_gt(index), gt, "indexGreaterThanIndex: {index}");
            let ge = model.range(index..).next().copied();
            assert_eq!(
                set.next_ge(index),
                ge,
                "indexGreaterThanOrEqualToIndex: {index}"
            );
            let lt = model.range(..index).next_back().copied();
            assert_eq!(set.prev_lt(index), lt, "indexLessThanIndex: {index}");
            let le = model.range(..=index).next_back().copied();
            assert_eq!(
                set.prev_le(index),
                le,
                "indexLessThanOrEqualToIndex: {index}"
            );
        }

        for start in (0..DOMAIN).step_by(7) {
            for length in 0..14 {
                let end = start + length;
                let expected: Vec<u64> = model.range(start..end).copied().collect();
                assert_eq!(
                    set.count_in(start, end),
                    expected.len() as u64,
                    "countIn {start}+{length}"
                );
                assert_eq!(
                    set.intersects(start, end),
                    !expected.is_empty(),
                    "intersects {start}+{length}"
                );
                // Zero-length ranges are never "contained" by definition here.
                let contained = length > 0 && expected.len() as u64 == length;
                assert_eq!(
                    set.contains_range(start, end),
                    contained,
                    "containsRange {start}+{length}"
                );
                // Extraction must agree with the same filter, and stop on limit.
                let (taken, last) = set.take_in_range(start, end, 5);
                assert_eq!(
                    taken,
                    expected.iter().copied().take(5).collect::<Vec<_>>(),
                    "take {start}+{length}"
                );
                assert_eq!(last, taken.last().copied());
                let (all, _) = set.take_in_range(start, end, u64::MAX);
                assert_eq!(all, expected, "take-all {start}+{length}");
            }
        }

        // Superset against every prefix of the same model.
        let mut subset = RangeSet::default();
        for &index in model.iter().take(model.len() / 2) {
            subset.add_index(index);
        }
        assert!(set.is_superset(&subset));
        assert!(!subset.is_superset(&set) || set == subset);
    }

    /// Measured cost: one million membership queries and one million neighbour
    /// steps over a set describing a billion indexes. No assertion on wall
    /// time beyond a generous ceiling; the printed figure is the evidence.
    #[test]
    fn measured_cost_of_queries_over_a_large_index_set() {
        let mut set = RangeSet::default();
        // 1000 runs of 1e6 indexes each: 1e9 indexes, 1000 stored ranges.
        for run in 0..1000u64 {
            let start = run * 2_000_000;
            set.add_range(start, start + 1_000_000);
        }
        assert_eq!(set.count(), 1_000_000_000);

        let queries = 1_000_000u64;
        let start = std::time::Instant::now();
        let mut hits = 0u64;
        for i in 0..queries {
            if set.contains(i % 2_000_000) {
                hits += 1;
            }
        }
        let contains_ns = start.elapsed().as_nanos() / u128::from(queries);

        let start = std::time::Instant::now();
        let mut index = 0u64;
        let mut steps = 0u64;
        while let Some(next) = set.next_gt(index) {
            index = next;
            steps += 1;
            if steps == queries {
                break;
            }
        }
        let step_ns = start.elapsed().as_nanos() / u128::from(steps.max(1));

        eprintln!(
            "[measured] nsindexset contains={contains_ns}ns/query over 1e9 indexes (hits={hits}); \
             indexGreaterThanIndex={step_ns}ns/step for {steps} steps"
        );
        assert_eq!(steps, queries);
        assert!(contains_ns < 10_000, "member query stays far below 10us");
        assert!(step_ns < 10_000, "neighbour step stays far below 10us");
    }

    #[test]
    fn range_set_normalisation_is_structural() {
        let mut r = RangeSet::default();
        r.add_range(5, 8);
        r.add_range(7, 10);
        assert_eq!(r, {
            let mut expected = RangeSet::default();
            expected.add_range(5, 10);
            expected
        });
        // Adjacent ranges merge, which is what makes count and neighbours cheap.
        r.add_range(10, 12);
        assert_eq!(r.count(), 7);
        assert_eq!(r.first(), Some(5));
        assert_eq!(r.last(), Some(11));
        assert!(r.contains(9));
        assert!(!r.contains(12));
        // Removing from the middle splits.
        r.remove_range(8, 10);
        assert_eq!(r.count(), 5);
        assert!(!r.contains(8));
        assert!(r.contains(10));
        // Superset semantics: empty set is a subset of everything.
        let empty = RangeSet::default();
        assert!(r.is_superset(&empty));
        assert!(!empty.is_superset(&r));
        // Empty ranges are never "contained".
        assert!(!r.contains_range(5, 5));
        assert!(r.contains_range(5, 8));
        // Saturating counts cannot wrap.
        let mut huge = RangeSet::default();
        huge.add_range(0, NS_NOT_FOUND);
        assert_eq!(huge.count(), NS_NOT_FOUND);
        assert_eq!(huge.first(), Some(0));
        assert_eq!(huge.last(), Some(NS_NOT_FOUND - 1));
        assert_eq!(huge.next_gt(NS_NOT_FOUND - 2), Some(NS_NOT_FOUND - 1));
        assert_eq!(huge.next_gt(NS_NOT_FOUND - 1), None);
    }
}
