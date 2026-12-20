//! `NSOrderedSet` / `NSMutableOrderedSet` — insertion-ordered collections of
//! unique objects.
//!
//! Foundation semantics implemented here, as documented by Apple:
//!
//! * Membership is by `isEqual:`, not pointer identity. Two `NSString` objects
//!   with the same characters are one member; an unknown guest object is
//!   compared by identity because this layer cannot see its `isEqual:`.
//! * `indexOfObject:` answers `NSNotFound` for an absent object, and
//!   `objectAtIndex:` past the end is a range error, not `nil`.
//! * `insertObject:atIndex:` "has no effect" when the object is already a
//!   member, and raises when the index is past the end. It does not move an
//!   existing member to the new index.
//! * `setObject:atIndexedSubscript:` is documented as identical to
//!   `insert:at:`, so it inserts and skips existing members rather than
//!   overwriting in place.
//! * `setObject:atIndex:` appends when the index equals the count and replaces
//!   otherwise.
//! * `replaceObjectAtIndex:withObject:` does nothing when the replacement is
//!   already a member at a different index (Foundation release note for iOS 5),
//!   because the result would otherwise hold a duplicate.
//! * `moveObjectsAtIndexes:toIndex:` removes the moved objects first and then
//!   inserts them at the destination index of the shortened set.
//! * `unionOrderedSet:` adds only objects not already present, keeping the
//!   other set's order for the additions; `intersectOrderedSet:` keeps the
//!   receiver's order and drops everything not in the other set;
//!   `minusOrderedSet:` removes each object of the other set if present.
//! * `addObjectsFromArray:` appends only members that are not already present.
//!
//! A range error cannot be raised from here, so an out-of-bounds operation
//! leaves the set untouched and writes a `[wineglass:nsorderedset]` line naming
//! the selector and the index. That is a deliberate, logged deviation, not a
//! silent success.
//!
//! Everything is host-independent: [`OrderedSetHost`] supplies object
//! allocation, value lookup, array/set/index-set inspection and the logger, so
//! the semantics are unit-testable without the guest runtime. Unsupported
//! selectors are counted, ranked by call count and emitted as
//! `missing API #<rank> ...` through the host logger, then answered with
//! nil/0/`NSNotFound` as appropriate.

use std::collections::HashMap;

pub const CLASS: &str = "NSOrderedSet";
pub const MUTABLE_CLASS: &str = "NSMutableOrderedSet";

/// `NSNotFound`: `NSIntegerMax` on every 64-bit Darwin target.
pub const NOT_FOUND: u64 = i64::MAX as u64;

/// Services the ordered set needs from the framework host.
pub trait OrderedSetHost {
    /// Registered class name of an object handle, if the handle is an object.
    fn class_name(&self, object: u64) -> Option<&str>;
    /// Character content of an `NSString`-like object (equal by value).
    fn text_value(&self, object: u64) -> Option<&str>;
    /// Digit string of an `NSDecimalNumber` (kept distinct from `NSString`).
    fn decimal_value(&self, object: u64) -> Option<&str>;
    /// Elements of an `NSArray`, in order, if the handle is a known array.
    fn array_elements(&self, object: u64) -> Option<&[u64]>;
    /// Elements of an ordered set this module did not create, in order.
    fn ordered_elements(&self, object: u64) -> Option<&[u64]>;
    /// Members of an `NSSet` this module did not create. Order is whatever the
    /// host can produce; a set has none of its own, so callers document it.
    fn set_elements(&self, object: u64) -> Option<&[u64]>;
    /// Indices of an `NSIndexSet`, ascending.
    fn index_set_members(&self, object: u64) -> Option<&[usize]>;
    /// Allocate a new object of `class_name` and return its handle.
    fn alloc_object(&mut self, class_name: &str) -> u64;
    /// Allocate an `NSArray` holding `elements` and return its handle.
    fn alloc_array(&mut self, elements: Vec<u64>) -> u64;
    /// Emit one diagnostic line into the runtime log.
    fn log(&mut self, message: &str);
}

/// Equality key for one member.
///
/// `Text` and `Decimal` compare by value; everything else compares by object
/// identity because the guest's own `isEqual:`/`hash` is not observable here.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Element {
    Text(String),
    Decimal(String),
    Object(u64),
}

#[derive(Clone, Debug)]
struct Entry {
    element: Element,
    object: u64,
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

    /// Record an operation refused because an index was out of range.
    fn record_range(&mut self, class: &str, selector: &str, index: u64, count: usize) -> String {
        let key = (false, selector.to_string());
        *self.calls.entry(key.clone()).or_insert(0) += 1;
        let calls = self.calls[&key];
        format!(
            "range error {class} -{selector} index={index} count={count} calls={calls} \
             reason=index past end action=ignored"
        )
    }

    /// Ranked summary for a periodic dump; empty when nothing was missed.
    fn summary(&self, tag: &str) -> String {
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
            "[wineglass:{tag}] missing API summary: {} distinct, {total} calls",
            ranked.len()
        );
        for (i, ((class_method, selector), calls)) in ranked.iter().enumerate() {
            let sign = if *class_method { "+" } else { "-" };
            out.push_str(&format!(
                "\n  #{rank} {sign}{selector} calls={calls} impact={calls}",
                rank = i + 1
            ));
        }
        out
    }
}

/// All ordered-set state owned by the framework session.
#[derive(Clone, Debug, Default)]
pub struct OrderedSets {
    sets: HashMap<u64, Vec<Entry>>,
    missing: MissingTally,
}

impl OrderedSets {
    pub fn new() -> Self {
        Self::default()
    }

    /// Ranked summary of unsupported ordered-set calls seen so far.
    pub fn missing_summary(&self) -> String {
        self.missing.summary("nsorderedset")
    }

    /// True when `object` is an ordered set this module created state for.
    pub fn is_ordered_set(&self, object: u64) -> bool {
        self.sets.contains_key(&object)
    }

    /// Member objects in order. Empty for a handle we do not track.
    pub fn member_objects(&self, set: u64) -> Vec<u64> {
        self.entries(set).iter().map(|e| e.object).collect()
    }

    /// True when `element` is present, used by `containsObject:`.
    pub fn contains_object<H: OrderedSetHost>(&self, host: &H, set: u64, object: u64) -> bool {
        let element = element_for(host, object);
        self.position(set, &element).is_some()
    }

    /// Index of `element` in `set`, if present.
    fn position(&self, set: u64, element: &Element) -> Option<usize> {
        self.entries(set)
            .iter()
            .position(|entry| &entry.element == element)
    }

    fn entries(&self, set: u64) -> &[Entry] {
        self.sets.get(&set).map(Vec::as_slice).unwrap_or(&[])
    }

    fn mutable(&mut self, set: u64) -> &mut Vec<Entry> {
        self.sets.entry(set).or_default()
    }
}

fn element_for<H: OrderedSetHost>(host: &H, object: u64) -> Element {
    if let Some(text) = host.text_value(object) {
        return Element::Text(text.to_string());
    }
    if let Some(decimal) = host.decimal_value(object) {
        return Element::Decimal(decimal.to_string());
    }
    Element::Object(object)
}

fn is_ordered_set<H: OrderedSetHost>(host: &H, sets: &OrderedSets, object: u64) -> bool {
    sets.is_ordered_set(object)
        || matches!(host.class_name(object), Some(CLASS) | Some(MUTABLE_CLASS))
}

fn unsupported<H: OrderedSetHost>(
    host: &mut H,
    sets: &mut OrderedSets,
    class: &str,
    selector: &str,
    class_method: bool,
) -> Option<u64> {
    let line = sets.missing.record(class, selector, class_method);
    host.log(&line);
    Some(0)
}

/// Objects held by an ordered-set-shaped argument, in order.
fn other_objects<H: OrderedSetHost>(host: &H, sets: &OrderedSets, other: u64) -> Option<Vec<u64>> {
    if sets.is_ordered_set(other) {
        return Some(sets.member_objects(other));
    }
    host.ordered_elements(other).map(<[u64]>::to_vec)
}

/// Members of a set-shaped argument.
fn set_objects<H: OrderedSetHost>(host: &H, other: u64) -> Option<Vec<u64>> {
    host.set_elements(other).map(<[u64]>::to_vec)
}

/// Class-side `NSOrderedSet`/`NSMutableOrderedSet` messages. Returns `None` when
/// the selector is not an ordered-set class message.
pub fn class_message<H: OrderedSetHost>(
    host: &mut H,
    sets: &mut OrderedSets,
    class: &str,
    selector: &str,
    args: &[u64; 8],
) -> Option<u64> {
    if class != CLASS && class != MUTABLE_CLASS {
        return None;
    }
    match selector {
        // `alloc`/`new` stay with the generic allocator; `init` follows.
        "alloc" | "new" => None,
        "orderedSet" => {
            let object = host.alloc_object(CLASS);
            Some(object)
        }
        "orderedSetWithCapacity:"
        | "orderedSetWithArray:"
        | "orderedSetWithOrderedSet:"
        | "orderedSetWithSet:" => {
            let object = host.alloc_object(CLASS);
            let init = match selector {
                "orderedSetWithCapacity:" => "initWithCapacity:",
                "orderedSetWithArray:" => "initWithArray:",
                "orderedSetWithOrderedSet:" => "initWithOrderedSet:",
                _ => "initWithSet:",
            };
            // The factory's argument already sits in x2, where `init...` reads it.
            instance_message(host, sets, object, init, args);
            Some(object)
        }
        _ => unsupported(host, sets, class, selector, true),
    }
}

/// Instance-side `NSOrderedSet`/`NSMutableOrderedSet` messages. Returns `None`
/// when the receiver is not an ordered set or the selector is not ours.
pub fn instance_message<H: OrderedSetHost>(
    host: &mut H,
    sets: &mut OrderedSets,
    receiver: u64,
    selector: &str,
    args: &[u64; 8],
) -> Option<u64> {
    if receiver == 0 || !is_ordered_set(host, sets, receiver) {
        return None;
    }
    let argument = args[2];
    let index = args[3];
    let class = MUTABLE_CLASS;

    match selector {
        "init" | "initWithCapacity:" => {
            sets.mutable(receiver);
            Some(receiver)
        }
        "initWithArray:" => {
            let Some(elements) = read_array(host, argument) else {
                return unsupported(host, sets, class, selector, false);
            };
            sets.sets.insert(receiver, fresh_entries(host, &elements));
            Some(receiver)
        }
        "initWithOrderedSet:" => {
            let Some(elements) = other_objects(host, sets, argument) else {
                return unsupported(host, sets, class, selector, false);
            };
            sets.sets.insert(receiver, fresh_entries(host, &elements));
            Some(receiver)
        }
        "initWithSet:" => {
            let Some(elements) = set_objects(host, argument) else {
                return unsupported(host, sets, class, selector, false);
            };
            sets.sets.insert(receiver, fresh_entries(host, &elements));
            Some(receiver)
        }
        "count" => Some(sets.entries(receiver).len() as u64),
        "firstObject" => Some(sets.entries(receiver).first().map_or(0, |e| e.object)),
        "lastObject" => Some(sets.entries(receiver).last().map_or(0, |e| e.object)),
        "objectAtIndex:" => {
            let entries = sets.entries(receiver);
            match usize::try_from(argument).ok().and_then(|i| entries.get(i)) {
                Some(entry) => Some(entry.object),
                None => {
                    let line = sets
                        .missing
                        .record_range(class, selector, argument, entries.len());
                    host.log(&line);
                    Some(0)
                }
            }
        }
        "containsObject:" => {
            let element = element_for(host, argument);
            Some(u64::from(sets.position(receiver, &element).is_some()))
        }
        "indexOfObject:" => {
            let element = element_for(host, argument);
            Some(match sets.position(receiver, &element) {
                Some(index) => index as u64,
                None => NOT_FOUND,
            })
        }
        "array" => {
            let elements = sets.member_objects(receiver);
            Some(host.alloc_array(elements))
        }
        "addObject:" => {
            if argument == 0 {
                return Some(0);
            }
            let element = element_for(host, argument);
            if sets.position(receiver, &element).is_none() {
                sets.mutable(receiver).push(Entry {
                    element,
                    object: argument,
                });
            }
            Some(0)
        }
        "addObjectsFromArray:" => {
            let Some(elements) = read_array(host, argument) else {
                return unsupported(host, sets, class, selector, false);
            };
            append_all(host, sets, receiver, &elements);
            Some(0)
        }
        "insertObject:atIndex:" => {
            insert(host, sets, class, receiver, argument, index);
            Some(0)
        }
        // Documented as identical to `insert:at:`; it does not overwrite.
        "setObject:atIndexedSubscript:" => {
            insert(host, sets, class, receiver, argument, index);
            Some(0)
        }
        // Appends when the index equals the count, replaces otherwise.
        "setObject:atIndex:" => {
            let count = sets.entries(receiver).len();
            match usize::try_from(index) {
                Ok(at) if at == count => insert(host, sets, class, receiver, argument, index),
                Ok(at) if at < count => replace(host, sets, class, receiver, argument, index),
                _ => {
                    let line = sets.missing.record_range(class, selector, index, count);
                    host.log(&line);
                }
            }
            Some(0)
        }
        "replaceObjectAtIndex:withObject:" => {
            replace(host, sets, class, receiver, argument, index);
            Some(0)
        }
        "removeObject:" => {
            let element = element_for(host, argument);
            if let Some(at) = sets.position(receiver, &element) {
                sets.mutable(receiver).remove(at);
            }
            Some(0)
        }
        "removeObjectAtIndex:" => {
            let count = sets.entries(receiver).len();
            match usize::try_from(index).ok().filter(|at| *at < count) {
                Some(at) => {
                    sets.mutable(receiver).remove(at);
                }
                None => {
                    let line = sets.missing.record_range(class, selector, index, count);
                    host.log(&line);
                }
            }
            Some(0)
        }
        "removeObjectsInArray:" => {
            let Some(elements) = read_array(host, argument) else {
                return unsupported(host, sets, class, selector, false);
            };
            for object in elements {
                let element = element_for(host, object);
                if let Some(at) = sets.position(receiver, &element) {
                    sets.mutable(receiver).remove(at);
                }
            }
            Some(0)
        }
        "removeObjectsAtIndexes:" => {
            let Some(members) = host.index_set_members(argument).map(<[usize]>::to_vec) else {
                return unsupported(host, sets, class, selector, false);
            };
            let count = sets.entries(receiver).len();
            if members.iter().any(|at| *at >= count) {
                let worst = members.iter().copied().max().unwrap_or(0) as u64;
                let line = sets.missing.record_range(class, selector, worst, count);
                host.log(&line);
                return Some(0);
            }
            // Descending, so earlier removals cannot shift later indices.
            for at in members.iter().rev() {
                sets.mutable(receiver).remove(*at);
            }
            Some(0)
        }
        "removeAllObjects" => {
            sets.mutable(receiver).clear();
            Some(0)
        }
        "exchangeObjectAtIndex:withObjectAtIndex:" => {
            let count = sets.entries(receiver).len();
            let first = usize::try_from(index).ok().filter(|at| *at < count);
            let second = usize::try_from(argument).ok().filter(|at| *at < count);
            match (first, second) {
                (Some(a), Some(b)) => {
                    sets.mutable(receiver).swap(a, b);
                }
                _ => {
                    let (bad, other) = match (first, second) {
                        (None, _) => (index, argument),
                        (_, None) => (argument, index),
                        _ => unreachable!(),
                    };
                    let line = sets.missing.record_range(class, selector, bad, count);
                    host.log(&line);
                    let _ = other;
                }
            }
            Some(0)
        }
        "moveObjectsAtIndexes:toIndex:" => {
            move_members(host, sets, class, receiver, argument, index);
            Some(0)
        }
        "unionOrderedSet:" => {
            let Some(objects) = other_objects(host, sets, argument) else {
                return unsupported(host, sets, class, selector, false);
            };
            append_all(host, sets, receiver, &objects);
            Some(0)
        }
        "unionSet:" => {
            let Some(objects) = set_objects(host, argument) else {
                return unsupported(host, sets, class, selector, false);
            };
            append_all(host, sets, receiver, &objects);
            Some(0)
        }
        "intersectOrderedSet:" => {
            let Some(objects) = other_objects(host, sets, argument) else {
                return unsupported(host, sets, class, selector, false);
            };
            intersect(host, sets, receiver, &objects);
            Some(0)
        }
        "intersectSet:" => {
            let Some(objects) = set_objects(host, argument) else {
                return unsupported(host, sets, class, selector, false);
            };
            intersect(host, sets, receiver, &objects);
            Some(0)
        }
        "minusOrderedSet:" => {
            let Some(objects) = other_objects(host, sets, argument) else {
                return unsupported(host, sets, class, selector, false);
            };
            subtract(host, sets, receiver, &objects);
            Some(0)
        }
        "minusSet:" => {
            let Some(objects) = set_objects(host, argument) else {
                return unsupported(host, sets, class, selector, false);
            };
            subtract(host, sets, receiver, &objects);
            Some(0)
        }
        _ => unsupported(host, sets, class, selector, false),
    }
}

/// Elements of an `NSArray` argument, or `None` when the host cannot read it.
fn read_array<H: OrderedSetHost>(host: &H, array: u64) -> Option<Vec<u64>> {
    if array == 0 {
        return Some(Vec::new());
    }
    host.array_elements(array).map(<[u64]>::to_vec)
}

/// One entry per distinct element, in the order first seen.
fn fresh_entries<H: OrderedSetHost>(host: &H, objects: &[u64]) -> Vec<Entry> {
    let mut entries: Vec<Entry> = Vec::with_capacity(objects.len());
    for object in objects {
        let element = element_for(host, *object);
        if !entries.iter().any(|entry| entry.element == element) {
            entries.push(Entry {
                element,
                object: *object,
            });
        }
    }
    entries
}

/// Append every object in `objects` whose element is not already present.
fn append_all<H: OrderedSetHost>(host: &H, sets: &mut OrderedSets, set: u64, objects: &[u64]) {
    for object in objects {
        let element = element_for(host, *object);
        if sets.position(set, &element).is_none() {
            sets.mutable(set).push(Entry {
                element,
                object: *object,
            });
        }
    }
}

/// `insertObject:atIndex:`: no effect when already a member, append allowed at
/// the count, range error past it.
fn insert<H: OrderedSetHost>(
    host: &mut H,
    sets: &mut OrderedSets,
    class: &str,
    set: u64,
    object: u64,
    index: u64,
) {
    let count = sets.entries(set).len();
    let element = element_for(host, object);
    if sets.position(set, &element).is_some() {
        // Documented: "If the object is already a member, this method has no
        // effect." It is not moved to the requested index.
        return;
    }
    match usize::try_from(index) {
        Ok(at) if at <= count => sets.mutable(set).insert(at, Entry { element, object }),
        _ => {
            let line = sets
                .missing
                .record_range(class, "insertObject:atIndex:", index, count);
            host.log(&line);
        }
    }
}

/// `replaceObjectAtIndex:withObject:`: a replacement that is already a member at
/// a different index does nothing, so the set never gains a duplicate.
fn replace<H: OrderedSetHost>(
    host: &mut H,
    sets: &mut OrderedSets,
    class: &str,
    set: u64,
    object: u64,
    index: u64,
) {
    let count = sets.entries(set).len();
    let Some(at) = usize::try_from(index).ok().filter(|at| *at < count) else {
        let line =
            sets.missing
                .record_range(class, "replaceObjectAtIndex:withObject:", index, count);
        host.log(&line);
        return;
    };
    let element = element_for(host, object);
    match sets.position(set, &element) {
        Some(existing) if existing != at => return,
        Some(_) => return,
        None => {
            let entries = sets.mutable(set);
            entries[at] = Entry { element, object };
        }
    }
}

/// `moveObjectsAtIndexes:toIndex:`: remove the moved objects, then insert them
/// at the destination index of the shortened set.
fn move_members<H: OrderedSetHost>(
    host: &mut H,
    sets: &mut OrderedSets,
    class: &str,
    set: u64,
    indexes: u64,
    to: u64,
) {
    let Some(members) = host.index_set_members(indexes).map(<[usize]>::to_vec) else {
        unsupported(host, sets, class, "moveObjectsAtIndexes:toIndex:", false);
        return;
    };
    let count = sets.entries(set).len();
    if members.iter().any(|at| *at >= count) {
        let worst = members.iter().copied().max().unwrap_or(0) as u64;
        let line = sets
            .missing
            .record_range(class, "moveObjectsAtIndexes:toIndex:", worst, count);
        host.log(&line);
        return;
    }
    if members.is_empty() {
        return;
    }
    let mut sorted = members.clone();
    sorted.sort_unstable();
    let moved: Vec<Entry> = sorted
        .iter()
        .map(|at| sets.entries(set)[*at].clone())
        .collect();
    // The destination is an index into the set after the removals.
    let remaining = count - moved.len();
    let Ok(destination) = usize::try_from(to) else {
        let line = sets
            .missing
            .record_range(class, "moveObjectsAtIndexes:toIndex:", to, remaining);
        host.log(&line);
        return;
    };
    if destination > remaining {
        let line = sets
            .missing
            .record_range(class, "moveObjectsAtIndexes:toIndex:", to, remaining);
        host.log(&line);
        return;
    }
    for at in sorted.iter().rev() {
        sets.mutable(set).remove(*at);
    }
    let entries = sets.mutable(set);
    for (offset, entry) in moved.into_iter().enumerate() {
        entries.insert(destination + offset, entry);
    }
}

/// `intersectOrderedSet:`: keep the receiver's order, drop what is not in the
/// other collection.
fn intersect<H: OrderedSetHost>(host: &H, sets: &mut OrderedSets, set: u64, others: &[u64]) {
    let keep: Vec<Element> = others.iter().map(|o| element_for(host, *o)).collect();
    let entries = sets.entries(set).to_vec();
    let kept: Vec<Entry> = entries
        .into_iter()
        .filter(|entry| keep.contains(&entry.element))
        .collect();
    sets.sets.insert(set, kept);
}

/// `minusOrderedSet:`: remove each object of the other collection if present.
fn subtract<H: OrderedSetHost>(host: &H, sets: &mut OrderedSets, set: u64, others: &[u64]) {
    for object in others {
        let element = element_for(host, *object);
        if let Some(at) = sets.position(set, &element) {
            sets.mutable(set).remove(at);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Fake {
        next: u64,
        texts: HashMap<u64, String>,
        decimals: HashMap<u64, String>,
        arrays: HashMap<u64, Vec<u64>>,
        ordered: HashMap<u64, Vec<u64>>,
        sets: HashMap<u64, Vec<u64>>,
        index_sets: HashMap<u64, Vec<usize>>,
        classes: HashMap<u64, String>,
        log: Vec<String>,
    }

    impl Fake {
        fn new() -> Self {
            let mut fake = Self {
                next: 0x1000,
                ..Default::default()
            };
            fake.text(0x10, "alpha");
            // Same characters as 0x10: equal by value, not by identity.
            fake.text(0x11, "alpha");
            fake.text(0x12, "beta");
            fake.text(0x13, "gamma");
            fake
        }

        fn text(&mut self, id: u64, value: &str) {
            self.texts.insert(id, value.to_string());
            self.classes.insert(id, "NSString".into());
        }

        fn decimal(&mut self, id: u64, value: &str) {
            self.decimals.insert(id, value.to_string());
            self.classes.insert(id, "NSDecimalNumber".into());
        }

        fn foreign_ordered(&mut self, id: u64, elements: &[u64]) {
            self.ordered.insert(id, elements.to_vec());
            self.classes.insert(id, CLASS.into());
        }

        fn set(&mut self, id: u64, elements: &[u64]) {
            self.sets.insert(id, elements.to_vec());
            self.classes.insert(id, "NSSet".into());
        }

        fn index_set(&mut self, id: u64, members: &[usize]) {
            self.index_sets.insert(id, members.to_vec());
            self.classes.insert(id, "NSIndexSet".into());
        }
    }

    impl OrderedSetHost for Fake {
        fn class_name(&self, object: u64) -> Option<&str> {
            self.classes.get(&object).map(String::as_str)
        }
        fn text_value(&self, object: u64) -> Option<&str> {
            self.texts.get(&object).map(String::as_str)
        }
        fn decimal_value(&self, object: u64) -> Option<&str> {
            self.decimals.get(&object).map(String::as_str)
        }
        fn array_elements(&self, object: u64) -> Option<&[u64]> {
            self.arrays.get(&object).map(Vec::as_slice)
        }
        fn ordered_elements(&self, object: u64) -> Option<&[u64]> {
            self.ordered.get(&object).map(Vec::as_slice)
        }
        fn set_elements(&self, object: u64) -> Option<&[u64]> {
            self.sets.get(&object).map(Vec::as_slice)
        }
        fn index_set_members(&self, object: u64) -> Option<&[usize]> {
            self.index_sets.get(&object).map(Vec::as_slice)
        }
        fn alloc_object(&mut self, class_name: &str) -> u64 {
            let id = self.next;
            self.next += 8;
            self.classes.insert(id, class_name.to_string());
            id
        }
        fn alloc_array(&mut self, elements: Vec<u64>) -> u64 {
            let id = self.alloc_object("NSArray");
            self.arrays.insert(id, elements);
            id
        }
        fn log(&mut self, message: &str) {
            self.log.push(message.to_string());
        }
    }

    /// Create an ordered set through the class/instance dispatch path.
    fn ordered(fake: &mut Fake, sets: &mut OrderedSets, objects: &[u64]) -> u64 {
        let array = fake.alloc_array(objects.to_vec());
        let set = fake.alloc_object(MUTABLE_CLASS);
        instance_message(
            fake,
            sets,
            set,
            "initWithArray:",
            &[0, 0, array, 0, 0, 0, 0, 0],
        );
        set
    }

    fn send(
        fake: &mut Fake,
        sets: &mut OrderedSets,
        set: u64,
        selector: &str,
        first: u64,
        second: u64,
    ) -> u64 {
        instance_message(
            fake,
            sets,
            set,
            selector,
            &[0, 0, first, second, 0, 0, 0, 0],
        )
        .unwrap_or(0)
    }

    fn members(sets: &OrderedSets, set: u64) -> Vec<u64> {
        sets.member_objects(set)
    }

    #[test]
    fn insertion_keeps_order_and_uniqueness() {
        let mut fake = Fake::new();
        let mut sets = OrderedSets::new();
        let set = ordered(&mut fake, &mut sets, &[0x10, 0x12, 0x13]);
        assert_eq!(members(&sets, set), vec![0x10, 0x12, 0x13]);

        // Duplicate add is a no-op, including an equal-by-value NSString.
        send(&mut fake, &mut sets, set, "addObject:", 0x11, 0);
        assert_eq!(members(&sets, set), vec![0x10, 0x12, 0x13]);
        send(&mut fake, &mut sets, set, "addObject:", 0x13, 0);
        assert_eq!(members(&sets, set), vec![0x10, 0x12, 0x13]);

        // insertObject:atIndex: with an existing member has no effect: the
        // documented behaviour is neither a duplicate nor a move.
        send(&mut fake, &mut sets, set, "insertObject:atIndex:", 0x13, 0);
        assert_eq!(members(&sets, set), vec![0x10, 0x12, 0x13]);

        // A new member is inserted at the requested index, appending allowed at
        // the count.
        send(&mut fake, &mut sets, set, "insertObject:atIndex:", 0x14, 1);
        fake.text(0x14, "delta");
        assert_eq!(members(&sets, set), vec![0x10, 0x14, 0x12, 0x13]);
    }

    #[test]
    fn insert_places_new_members_and_reports_range_errors() {
        let mut fake = Fake::new();
        fake.text(0x14, "delta");
        let mut sets = OrderedSets::new();
        let set = ordered(&mut fake, &mut sets, &[0x10, 0x12]);
        send(&mut fake, &mut sets, set, "insertObject:atIndex:", 0x14, 1);
        assert_eq!(members(&sets, set), vec![0x10, 0x14, 0x12]);
        send(&mut fake, &mut sets, set, "addObject:", 0x13, 0);
        send(&mut fake, &mut sets, set, "insertObject:atIndex:", 0x15, 9);
        assert_eq!(members(&sets, set), vec![0x10, 0x14, 0x12, 0x13]);
        assert!(fake.log.iter().any(|line| line
            .contains("range error NSMutableOrderedSet -insertObject:atIndex: index=9 count=4")));
    }

    #[test]
    fn lookup_answers_not_found_and_nil_past_the_end() {
        let mut fake = Fake::new();
        let mut sets = OrderedSets::new();
        let set = ordered(&mut fake, &mut sets, &[0x10, 0x12]);
        assert_eq!(send(&mut fake, &mut sets, set, "count", 0, 0), 2);
        // 0x11 has the same characters as 0x10, so it is found at index 0.
        assert_eq!(
            send(&mut fake, &mut sets, set, "indexOfObject:", 0x11, 0),
            0
        );
        assert_eq!(
            send(&mut fake, &mut sets, set, "indexOfObject:", 0x13, 0),
            NOT_FOUND
        );
        assert_eq!(
            send(&mut fake, &mut sets, set, "containsObject:", 0x12, 0),
            1
        );
        assert_eq!(
            send(&mut fake, &mut sets, set, "containsObject:", 0x13, 0),
            0
        );
        assert_eq!(send(&mut fake, &mut sets, set, "firstObject", 0, 0), 0x10);
        assert_eq!(send(&mut fake, &mut sets, set, "lastObject", 0, 0), 0x12);
        assert_eq!(
            send(&mut fake, &mut sets, set, "objectAtIndex:", 1, 0),
            0x12
        );
        assert_eq!(send(&mut fake, &mut sets, set, "objectAtIndex:", 2, 0), 0);
        assert!(fake
            .log
            .iter()
            .any(|line| line.contains("range error NSMutableOrderedSet -objectAtIndex:")));
        // An empty ordered set answers nil for both ends.
        let empty = ordered(&mut fake, &mut sets, &[]);
        assert_eq!(send(&mut fake, &mut sets, empty, "firstObject", 0, 0), 0);
        assert_eq!(send(&mut fake, &mut sets, empty, "lastObject", 0, 0), 0);
    }

    #[test]
    fn set_object_forms_append_or_replace_as_documented() {
        let mut fake = Fake::new();
        fake.text(0x14, "delta");
        let mut sets = OrderedSets::new();
        let set = ordered(&mut fake, &mut sets, &[0x10, 0x12]);
        // Subscript form is documented as identical to insert: new member goes
        // in at the index, existing member is untouched.
        send(
            &mut fake,
            &mut sets,
            set,
            "setObject:atIndexedSubscript:",
            0x14,
            0,
        );
        assert_eq!(members(&sets, set), vec![0x14, 0x10, 0x12]);
        send(
            &mut fake,
            &mut sets,
            set,
            "setObject:atIndexedSubscript:",
            0x10,
            0,
        );
        assert_eq!(members(&sets, set), vec![0x14, 0x10, 0x12]);
        // setObject:atIndex: appends at the count, replaces below it.
        send(&mut fake, &mut sets, set, "setObject:atIndex:", 0x13, 3);
        assert_eq!(members(&sets, set), vec![0x14, 0x10, 0x12, 0x13]);
        send(&mut fake, &mut sets, set, "setObject:atIndex:", 0x12, 3);
        assert_eq!(members(&sets, set), vec![0x14, 0x10, 0x12, 0x13]);
    }

    #[test]
    fn replace_refuses_to_create_a_duplicate() {
        let mut fake = Fake::new();
        let mut sets = OrderedSets::new();
        let set = ordered(&mut fake, &mut sets, &[0x10, 0x12, 0x13]);
        // 0x12 is already a member at index 1, so replacing index 2 does
        // nothing (Foundation release note for iOS 5).
        send(
            &mut fake,
            &mut sets,
            set,
            "replaceObjectAtIndex:withObject:",
            0x12,
            2,
        );
        assert_eq!(members(&sets, set), vec![0x10, 0x12, 0x13]);
        // A fresh object does replace in place, keeping the index.
        fake.text(0x14, "delta");
        send(
            &mut fake,
            &mut sets,
            set,
            "replaceObjectAtIndex:withObject:",
            0x14,
            2,
        );
        assert_eq!(members(&sets, set), vec![0x10, 0x12, 0x14]);
        // Past the end is a range error and changes nothing.
        send(
            &mut fake,
            &mut sets,
            set,
            "replaceObjectAtIndex:withObject:",
            0x13,
            3,
        );
        assert_eq!(members(&sets, set), vec![0x10, 0x12, 0x14]);
        assert!(fake.log.iter().any(|line| line
            .contains("range error NSMutableOrderedSet -replaceObjectAtIndex:withObject:")));
    }

    #[test]
    fn removal_families() {
        let mut fake = Fake::new();
        let mut sets = OrderedSets::new();
        let set = ordered(&mut fake, &mut sets, &[0x10, 0x12, 0x13]);
        send(&mut fake, &mut sets, set, "removeObject:", 0x11, 0);
        assert_eq!(members(&sets, set), vec![0x12, 0x13]);
        assert_eq!(send(&mut fake, &mut sets, set, "count", 0, 0), 2);
        send(&mut fake, &mut sets, set, "removeObjectAtIndex:", 0, 0);
        assert_eq!(members(&sets, set), vec![0x13]);

        // Removing an index set removes each member; order in the request does
        // not matter because removals run descending.
        let set = ordered(&mut fake, &mut sets, &[0x10, 0x12, 0x13]);
        fake.text(0x14, "delta");
        send(&mut fake, &mut sets, set, "addObject:", 0x14, 0);
        fake.index_set(0x90, &[0, 2]);
        send(
            &mut fake,
            &mut sets,
            set,
            "removeObjectsAtIndexes:",
            0x90,
            0,
        );
        assert_eq!(members(&sets, set), vec![0x12, 0x14]);

        // An out-of-range index set leaves the set alone and says so.
        fake.index_set(0x91, &[0, 9]);
        send(
            &mut fake,
            &mut sets,
            set,
            "removeObjectsAtIndexes:",
            0x91,
            0,
        );
        assert_eq!(members(&sets, set), vec![0x12, 0x14]);
        assert!(fake
            .log
            .iter()
            .any(|line| line.contains("range error NSMutableOrderedSet -removeObjectsAtIndexes:")));

        // removeObjectsInArray: removes by value, ignoring absent objects.
        let array = fake.alloc_array(vec![0x12, 0x13]);
        send(&mut fake, &mut sets, set, "removeObjectsInArray:", array, 0);
        assert_eq!(members(&sets, set), vec![0x14]);

        send(&mut fake, &mut sets, set, "removeAllObjects", 0, 0);
        assert!(members(&sets, set).is_empty());
    }

    #[test]
    fn exchange_and_move() {
        let mut fake = Fake::new();
        let mut sets = OrderedSets::new();
        let set = ordered(&mut fake, &mut sets, &[0x10, 0x12, 0x13]);
        send(
            &mut fake,
            &mut sets,
            set,
            "exchangeObjectAtIndex:withObjectAtIndex:",
            0,
            2,
        );
        assert_eq!(members(&sets, set), vec![0x13, 0x12, 0x10]);
        send(
            &mut fake,
            &mut sets,
            set,
            "exchangeObjectAtIndex:withObjectAtIndex:",
            0,
            5,
        );
        assert_eq!(members(&sets, set), vec![0x13, 0x12, 0x10]);

        // moveObjectsAtIndexes:toIndex: removes first, then inserts at the
        // destination index of the shortened set: moving {2} to 0 puts gamma
        // first.
        let set = ordered(&mut fake, &mut sets, &[0x10, 0x12, 0x13]);
        fake.index_set(0x92, &[2]);
        send(
            &mut fake,
            &mut sets,
            set,
            "moveObjectsAtIndexes:toIndex:",
            0x92,
            0,
        );
        assert_eq!(members(&sets, set), vec![0x13, 0x10, 0x12]);

        // Moving {0,1} to 1 keeps their relative order after the removal.
        let set = ordered(&mut fake, &mut sets, &[0x10, 0x12, 0x13]);
        fake.index_set(0x93, &[0, 1]);
        send(
            &mut fake,
            &mut sets,
            set,
            "moveObjectsAtIndexes:toIndex:",
            0x93,
            1,
        );
        assert_eq!(members(&sets, set), vec![0x13, 0x10, 0x12]);
    }

    #[test]
    fn combining_families_keep_receiver_order() {
        let mut fake = Fake::new();
        fake.text(0x14, "delta");
        let mut sets = OrderedSets::new();
        let set = ordered(&mut fake, &mut sets, &[0x10, 0x12]);
        let other = ordered(&mut fake, &mut sets, &[0x13, 0x10]);
        send(&mut fake, &mut sets, set, "unionOrderedSet:", other, 0);
        // Only the missing object is appended, in the other set's order.
        assert_eq!(members(&sets, set), vec![0x10, 0x12, 0x13]);

        send(&mut fake, &mut sets, set, "intersectOrderedSet:", other, 0);
        // Receiver order is kept, both members survive.
        assert_eq!(members(&sets, set), vec![0x10, 0x13]);

        send(&mut fake, &mut sets, set, "minusOrderedSet:", other, 0);
        assert!(members(&sets, set).is_empty());

        // The set-shaped variants use the same rules through set_elements.
        let set = ordered(&mut fake, &mut sets, &[0x10, 0x12]);
        fake.set(0x80, &[0x14, 0x10]);
        send(&mut fake, &mut sets, set, "unionSet:", 0x80, 0);
        assert_eq!(members(&sets, set), vec![0x10, 0x12, 0x14]);
        fake.set(0x81, &[0x12]);
        send(&mut fake, &mut sets, set, "minusSet:", 0x81, 0);
        assert_eq!(members(&sets, set), vec![0x10, 0x14]);
        send(&mut fake, &mut sets, set, "intersectSet:", 0x80, 0);
        assert_eq!(members(&sets, set), vec![0x10, 0x14]);
    }

    #[test]
    fn add_objects_from_array_appends_only_new_members() {
        let mut fake = Fake::new();
        fake.text(0x14, "delta");
        let mut sets = OrderedSets::new();
        let set = ordered(&mut fake, &mut sets, &[0x10]);
        let array = fake.alloc_array(vec![0x11, 0x12, 0x10, 0x14, 0x12]);
        send(&mut fake, &mut sets, set, "addObjectsFromArray:", array, 0);
        assert_eq!(members(&sets, set), vec![0x10, 0x12, 0x14]);
    }

    #[test]
    fn init_families_deduplicate_and_keep_order() {
        let mut fake = Fake::new();
        let mut sets = OrderedSets::new();
        // initWithArray: collapses 0x11 into 0x10 by value and keeps order.
        let set = ordered(&mut fake, &mut sets, &[0x12, 0x10, 0x11, 0x13]);
        assert_eq!(members(&sets, set), vec![0x12, 0x10, 0x13]);

        // initWithOrderedSet: copies the other set's order.
        let other = ordered(&mut fake, &mut sets, &[0x13, 0x12]);
        let copy = fake.alloc_object(MUTABLE_CLASS);
        instance_message(
            &mut fake,
            &mut sets,
            copy,
            "initWithOrderedSet:",
            &[0, 0, other, 0, 0, 0, 0, 0],
        );
        assert_eq!(members(&sets, copy), vec![0x13, 0x12]);

        // A foreign ordered set is read through the host, not guessed at.
        fake.foreign_ordered(0x70, &[0x12, 0x13]);
        let copy = fake.alloc_object(MUTABLE_CLASS);
        instance_message(
            &mut fake,
            &mut sets,
            copy,
            "initWithOrderedSet:",
            &[0, 0, 0x70, 0, 0, 0, 0, 0],
        );
        assert_eq!(members(&sets, copy), vec![0x12, 0x13]);

        // Class factory: +orderedSetWithArray: returns an initialised set.
        let array = fake.alloc_array(vec![0x13, 0x10]);
        let made = class_message(
            &mut fake,
            &mut sets,
            CLASS,
            "orderedSetWithArray:",
            &[0, 0, array, 0, 0, 0, 0, 0],
        )
        .unwrap();
        assert_eq!(members(&sets, made), vec![0x13, 0x10]);
        assert_eq!(send(&mut fake, &mut sets, made, "count", 0, 0), 2);
        // +orderedSet is empty.
        let empty = class_message(&mut fake, &mut sets, CLASS, "orderedSet", &[0; 8]).unwrap();
        assert_eq!(send(&mut fake, &mut sets, empty, "count", 0, 0), 0);
    }

    #[test]
    fn array_copy_is_allocated_in_order() {
        let mut fake = Fake::new();
        let mut sets = OrderedSets::new();
        let set = ordered(&mut fake, &mut sets, &[0x12, 0x10]);
        let array = send(&mut fake, &mut sets, set, "array", 0, 0);
        assert_eq!(fake.arrays[&array], vec![0x12, 0x10]);
        assert_eq!(fake.classes[&array], "NSArray");
    }

    #[test]
    fn decimals_are_distinct_from_text_of_the_same_digits() {
        let mut fake = Fake::new();
        fake.text(0x20, "42");
        fake.decimal(0x21, "42");
        let mut sets = OrderedSets::new();
        let set = ordered(&mut fake, &mut sets, &[0x20, 0x21]);
        // Printed the same, but an NSDecimalNumber is not an NSString.
        assert_eq!(members(&sets, set), vec![0x20, 0x21]);
        assert_eq!(send(&mut fake, &mut sets, set, "count", 0, 0), 2);
    }

    #[test]
    fn foreign_receivers_are_left_to_generic_dispatch() {
        let mut fake = Fake::new();
        let mut sets = OrderedSets::new();
        fake.classes.insert(0x55, "NSArray".into());
        assert!(instance_message(&mut fake, &mut sets, 0x55, "count", &[0; 8]).is_none());
        assert!(instance_message(&mut fake, &mut sets, 0, "count", &[0; 8]).is_none());
        assert!(class_message(&mut fake, &mut sets, "NSArray", "array", &[0; 8]).is_none());
    }

    #[test]
    fn unsupported_selectors_are_ranked_logged_and_answer_nil() {
        let mut fake = Fake::new();
        let mut sets = OrderedSets::new();
        let set = ordered(&mut fake, &mut sets, &[0x10]);
        assert_eq!(
            send(
                &mut fake,
                &mut sets,
                set,
                "sortedArrayUsingDescriptors:",
                0,
                0
            ),
            0
        );
        assert_eq!(
            send(
                &mut fake,
                &mut sets,
                set,
                "sortedArrayUsingDescriptors:",
                0,
                0
            ),
            0
        );
        assert_eq!(
            send(&mut fake, &mut sets, set, "reverseObjectEnumerator", 0, 0),
            0
        );
        assert!(fake.log[0]
            .contains("missing API #1 NSMutableOrderedSet -sortedArrayUsingDescriptors: calls=1"));
        assert!(fake.log[1]
            .contains("missing API #1 NSMutableOrderedSet -sortedArrayUsingDescriptors: calls=2"));
        // The most-called selector ranks first in the summary.
        let summary = sets.missing_summary();
        assert!(summary.contains("2 distinct, 3 calls"), "{summary}");
        assert!(
            summary.contains("#1 -sortedArrayUsingDescriptors: calls=2"),
            "{summary}"
        );
    }
}
