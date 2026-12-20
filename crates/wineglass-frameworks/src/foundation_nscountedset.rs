//! `NSCountedSet` — an unordered collection that counts how many times each
//! distinct object was added.
//!
//! Foundation semantics implemented here:
//!
//! * A counted set stores *distinct* objects with a multiplicity. `count`
//!   reports the number of distinct objects, not the total number of adds;
//!   `countForObject:` reports the multiplicity.
//! * Membership and counting use `isEqual:`, not pointer identity. Two
//!   `NSString` objects with the same characters therefore share one entry,
//!   while an unknown guest object is compared by identity because this layer
//!   cannot see its `isEqual:` implementation.
//! * `addObject:` increments; `removeObject:` decrements and drops the entry
//!   at zero; removing an absent object is a no-op.
//! * Set algebra follows the documented counted-set deviations from
//!   `NSMutableSet`: `unionSet:` adds every occurrence from the other set
//!   (counts add), `minusSet:` removes only one occurrence of each distinct
//!   object present in the other set, and `intersectSet:` keeps the smaller
//!   of the two counts.
//! * Enumeration walks distinct objects once. `objectEnumerator` snapshots the
//!   members at creation, so mutating the set mid-enumeration cannot make the
//!   enumerator read freed bookkeeping (Foundation raises instead; we choose
//!   the safe superset behaviour).
//!
//! Everything here is host-independent: the caller supplies a
//! [`CountedSetHost`] for object allocation, value lookup and guest-memory
//! fast enumeration. That keeps the semantics unit-testable without the guest
//! runtime, and keeps the integration in `lib.rs` to a handful of lines.
//!
//! Unsupported selectors do not silently degrade: they are recorded in a
//! call-count ranking, ranked by impact, and each new one emits a
//! `[wineglass:nscountedset] missing API #<rank> ...` line through the host
//! logger, then returns nil/0.

use std::collections::HashMap;

pub const CLASS: &str = "NSCountedSet";
const ENUMERATOR_CLASS: &str = "NSEnumerator";

/// Services the counted set needs from the framework host.
pub trait CountedSetHost {
    /// Registered class name of an object handle, if the handle is an object.
    fn class_name(&self, object: u64) -> Option<&str>;
    /// Character content of an `NSString`-like object (equal by value).
    fn text_value(&self, object: u64) -> Option<&str>;
    /// Digit string of an `NSDecimalNumber` (kept distinct from `NSString`).
    fn decimal_value(&self, object: u64) -> Option<&str>;
    /// Elements of an `NSArray`, if the handle is a known array.
    fn array_elements(&self, object: u64) -> Option<&[u64]>;
    /// Allocate a new object of `class_name` and return its handle.
    fn alloc_object(&mut self, class_name: &str) -> u64;
    /// Allocate an `NSArray` holding `elements` and return its handle.
    fn alloc_array(&mut self, elements: Vec<u64>) -> u64;
    /// Emit one diagnostic line into the runtime log.
    fn log(&mut self, message: &str);
}

/// Equality key for one counted-set member.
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
    /// The first object stored for this element; `allObjects`/`member:` return it.
    object: u64,
    count: u64,
}

#[derive(Clone, Debug, Default)]
struct Enumerator {
    /// Distinct member objects captured when the enumerator was created.
    items: Vec<u64>,
    cursor: usize,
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
    fn summary(&self) -> String {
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
            "[wineglass:nscountedset] missing API summary: {} distinct, {total} calls",
            ranked.len()
        );
        for (i, ((class_method, selector), calls)) in ranked.iter().enumerate() {
            let sign = if *class_method { "+" } else { "-" };
            out.push_str(&format!(
                "\n  #{rank} {CLASS} {sign}{selector} calls={calls} impact={calls}",
                rank = i + 1
            ));
        }
        out
    }
}

/// All counted-set state owned by the framework session.
#[derive(Clone, Debug, Default)]
pub struct CountedSets {
    sets: HashMap<u64, Vec<Entry>>,
    enumerators: HashMap<u64, Enumerator>,
    missing: MissingTally,
}

impl CountedSets {
    pub fn new() -> Self {
        Self::default()
    }

    /// Ranked summary of unsupported `NSCountedSet` calls seen so far.
    pub fn missing_summary(&self) -> String {
        self.missing.summary()
    }

    /// True when `object` is a counted set this module created state for.
    pub fn is_counted_set(&self, object: u64) -> bool {
        self.sets.contains_key(&object)
    }

    /// Distinct member objects a fast-enumeration batch publishes when the
    /// guest sends `countByEnumeratingWithState:objects:count:` to `set`.
    /// `None` when `set` is not a counted set we track. The caller writes the
    /// batch into guest memory; this module never touches it.
    pub fn fast_enumeration_members(&self, set: u64) -> Option<Vec<u64>> {
        self.sets.get(&set).map(|_| self.member_objects(set))
    }

    fn entry(&mut self, set: u64) -> &mut Vec<Entry> {
        self.sets.entry(set).or_default()
    }

    fn members(&self, set: u64) -> &[Entry] {
        self.sets.get(&set).map(Vec::as_slice).unwrap_or(&[])
    }

    /// Multiplicity of `element`, 0 when absent.
    fn count_of(&self, set: u64, element: &Element) -> u64 {
        self.members(set)
            .iter()
            .find(|e| &e.element == element)
            .map_or(0, |e| e.count)
    }

    fn increment(&mut self, set: u64, element: Element, object: u64) {
        let entries = self.entry(set);
        if let Some(e) = entries.iter_mut().find(|e| e.element == element) {
            e.count += 1;
        } else {
            entries.push(Entry {
                element,
                object,
                count: 1,
            });
        }
    }

    fn decrement(&mut self, set: u64, element: &Element) {
        let Some(entries) = self.sets.get_mut(&set) else {
            return;
        };
        if let Some(i) = entries.iter().position(|e| &e.element == element) {
            entries[i].count -= 1;
            if entries[i].count == 0 {
                entries.remove(i);
            }
        }
    }

    fn add_count(&mut self, set: u64, element: Element, object: u64, count: u64) {
        if count == 0 {
            return;
        }
        let entries = self.entry(set);
        if let Some(e) = entries.iter_mut().find(|e| e.element == element) {
            e.count += count;
        } else {
            entries.push(Entry {
                element,
                object,
                count,
            });
        }
    }

    fn member_objects(&self, set: u64) -> Vec<u64> {
        self.members(set).iter().map(|e| e.object).collect()
    }

    /// Copy another counted set's multiplicities into `dst`, replacing contents.
    fn copy_from(&mut self, dst: u64, src: u64) {
        let copied = self.members(src).to_vec();
        self.sets.insert(dst, copied);
    }
}

fn element_for<H: CountedSetHost>(host: &H, object: u64) -> Element {
    if let Some(text) = host.text_value(object) {
        return Element::Text(text.to_string());
    }
    if let Some(decimal) = host.decimal_value(object) {
        return Element::Decimal(decimal.to_string());
    }
    Element::Object(object)
}

fn is_counted_set<H: CountedSetHost>(host: &H, sets: &CountedSets, object: u64) -> bool {
    sets.is_counted_set(object) || host.class_name(object) == Some(CLASS)
}

fn unsupported<H: CountedSetHost>(
    host: &mut H,
    sets: &mut CountedSets,
    class: &str,
    selector: &str,
    class_method: bool,
) -> Option<u64> {
    let line = sets.missing.record(class, selector, class_method);
    host.log(&line);
    Some(0)
}

/// Class-side `NSCountedSet` messages. Returns `None` when the selector is not
/// a counted-set class message, so the caller's generic dispatch continues.
pub fn class_message<H: CountedSetHost>(
    host: &mut H,
    sets: &mut CountedSets,
    class: &str,
    selector: &str,
    args: &[u64; 8],
) -> Option<u64> {
    if class != CLASS {
        return None;
    }
    match selector {
        // `alloc`/`new` stay with the generic allocator; `init` arrives as an
        // instance message afterwards.
        "alloc" | "new" => None,
        "countedSetWithCapacity:" | "countedSetWithArray:" | "countedSetWithSet:" => {
            let object = host.alloc_object(CLASS);
            let init = match selector {
                "countedSetWithCapacity:" => "initWithCapacity:",
                "countedSetWithArray:" => "initWithArray:",
                _ => "initWithSet:",
            };
            // The factory's argument already sits in x2, where `init...` reads it.
            instance_message(host, sets, object, init, args);
            Some(object)
        }
        _ => unsupported(host, sets, CLASS, selector, true),
    }
}

/// Instance-side `NSCountedSet` (and `NSEnumerator`) messages. Returns `None`
/// when the receiver is not ours or the selector belongs to someone else.
pub fn instance_message<H: CountedSetHost>(
    host: &mut H,
    sets: &mut CountedSets,
    receiver: u64,
    selector: &str,
    args: &[u64; 8],
) -> Option<u64> {
    if receiver == 0 {
        return None;
    }
    if sets.enumerators.contains_key(&receiver) {
        return enumerator_message(host, sets, receiver, selector);
    }
    if !is_counted_set(host, sets, receiver) {
        return None;
    }

    match selector {
        "init" | "initWithCapacity:" => {
            sets.entry(receiver);
            Some(receiver)
        }
        "initWithArray:" => {
            let array = args[2];
            let elements = if array == 0 {
                Vec::new()
            } else {
                match host.array_elements(array) {
                    Some(elements) => elements.to_vec(),
                    // Do not create half-initialised state for an array we
                    // cannot read.
                    None => return unsupported(host, sets, CLASS, selector, false),
                }
            };
            sets.entry(receiver);
            add_objects(host, sets, receiver, &elements);
            Some(receiver)
        }
        "initWithSet:" | "initWithCountedSet:" => {
            let source = args[2];
            if source != 0 && !is_counted_set(host, sets, source) {
                return unsupported(host, sets, CLASS, selector, false);
            }
            sets.entry(receiver);
            if source != 0 {
                sets.copy_from(receiver, source);
            }
            Some(receiver)
        }
        "count" => Some(sets.members(receiver).len() as u64),
        "countForObject:" => {
            let object = args[2];
            if object == 0 {
                return Some(0);
            }
            let element = element_for(host, object);
            Some(sets.count_of(receiver, &element))
        }
        "containsObject:" => {
            let object = args[2];
            if object == 0 {
                return Some(0);
            }
            let element = element_for(host, object);
            Some(u64::from(sets.count_of(receiver, &element) > 0))
        }
        "member:" => {
            let object = args[2];
            if object == 0 {
                return Some(0);
            }
            let element = element_for(host, object);
            let stored = sets
                .members(receiver)
                .iter()
                .find(|e| e.element == element)
                .map(|e| e.object)
                .unwrap_or(0);
            Some(stored)
        }
        "anyObject" => Some(
            sets.members(receiver)
                .first()
                .map(|e| e.object)
                .unwrap_or(0),
        ),
        "allObjects" => {
            let objects = sets.member_objects(receiver);
            let array = host.alloc_array(objects);
            Some(array)
        }
        "addObject:" => {
            let object = args[2];
            if object != 0 {
                let element = element_for(host, object);
                sets.increment(receiver, element, object);
            }
            Some(0)
        }
        "addObjectsFromArray:" => {
            let array = args[2];
            if array != 0 {
                match host.array_elements(array) {
                    Some(elements) => {
                        let elements = elements.to_vec();
                        add_objects(host, sets, receiver, &elements);
                    }
                    None => return unsupported(host, sets, CLASS, selector, false),
                }
            }
            Some(0)
        }
        "removeObject:" => {
            let object = args[2];
            if object != 0 {
                let element = element_for(host, object);
                sets.decrement(receiver, &element);
            }
            Some(0)
        }
        "removeAllObjects" => {
            sets.sets.insert(receiver, Vec::new());
            Some(0)
        }
        "unionSet:" => {
            let other = args[2];
            if other == 0 {
                return Some(0);
            }
            if !is_counted_set(host, sets, other) {
                return unsupported(host, sets, CLASS, selector, false);
            }
            let source = sets.members(other).to_vec();
            // Documented counted-set union: every occurrence is added.
            for e in source {
                sets.add_count(receiver, e.element, e.object, e.count);
            }
            Some(0)
        }
        "minusSet:" => {
            let other = args[2];
            if other == 0 {
                return Some(0);
            }
            if !is_counted_set(host, sets, other) {
                return unsupported(host, sets, CLASS, selector, false);
            }
            let source = sets.members(other).to_vec();
            // Documented counted-set minus: one occurrence per distinct object
            // in the other set, regardless of that object's count there.
            for e in source {
                sets.decrement(receiver, &e.element);
            }
            Some(0)
        }
        "intersectSet:" => {
            let other = args[2];
            if other == 0 {
                return Some(0);
            }
            if !is_counted_set(host, sets, other) {
                return unsupported(host, sets, CLASS, selector, false);
            }
            let source = sets.members(other).to_vec();
            for e in sets.members(receiver).to_vec() {
                let keep = source
                    .iter()
                    .find(|s| s.element == e.element)
                    .map_or(0, |s| s.count.min(e.count));
                let drop = e.count - keep;
                for _ in 0..drop {
                    sets.decrement(receiver, &e.element);
                }
            }
            Some(0)
        }
        "setSet:" => {
            let other = args[2];
            if other == 0 {
                sets.sets.insert(receiver, Vec::new());
                return Some(0);
            }
            if !is_counted_set(host, sets, other) {
                return unsupported(host, sets, CLASS, selector, false);
            }
            sets.copy_from(receiver, other);
            Some(0)
        }
        "isEqualToSet:" => {
            let other = args[2];
            if !is_counted_set(host, sets, other) {
                return unsupported(host, sets, CLASS, selector, false);
            }
            let a = sets.members(receiver).to_vec();
            let b = sets.members(other).to_vec();
            let equal = a.len() == b.len()
                && a.iter().all(|e| {
                    b.iter()
                        .find(|o| o.element == e.element)
                        .is_some_and(|o| o.count == e.count)
                });
            Some(u64::from(equal))
        }
        "isSubsetOfSet:" => {
            let other = args[2];
            if !is_counted_set(host, sets, other) {
                return unsupported(host, sets, CLASS, selector, false);
            }
            let subset = sets
                .members(receiver)
                .iter()
                .all(|e| e.count <= sets.count_of(other, &e.element));
            Some(u64::from(subset))
        }
        "intersectsSet:" => {
            let other = args[2];
            if !is_counted_set(host, sets, other) {
                return unsupported(host, sets, CLASS, selector, false);
            }
            let intersects = sets
                .members(receiver)
                .iter()
                .any(|e| sets.count_of(other, &e.element) > 0);
            Some(u64::from(intersects))
        }
        "objectEnumerator" => {
            let enumerator = host.alloc_object(ENUMERATOR_CLASS);
            sets.enumerators.insert(
                enumerator,
                Enumerator {
                    items: sets.member_objects(receiver),
                    cursor: 0,
                },
            );
            Some(enumerator)
        }
        "countByEnumeratingWithState:objects:count:" => {
            // The batch is published by the caller from
            // [`fast_enumeration_members`]; guest memory lives there, not here.
            None
        }
        _ => unsupported(host, sets, CLASS, selector, false),
    }
}

fn add_objects<H: CountedSetHost>(host: &H, sets: &mut CountedSets, set: u64, elements: &[u64]) {
    for &object in elements {
        if object == 0 {
            continue;
        }
        let element = element_for(host, object);
        sets.increment(set, element, object);
    }
}

fn enumerator_message<H: CountedSetHost>(
    host: &mut H,
    sets: &mut CountedSets,
    receiver: u64,
    selector: &str,
) -> Option<u64> {
    match selector {
        "nextObject" => {
            let enumerator = sets.enumerators.get_mut(&receiver)?;
            let next = enumerator
                .items
                .get(enumerator.cursor)
                .copied()
                .unwrap_or(0);
            if next != 0 {
                enumerator.cursor += 1;
            }
            Some(next)
        }
        "allObjects" => {
            let enumerator = sets.enumerators.get(&receiver)?;
            let items = enumerator.items.clone();
            Some(host.alloc_array(items))
        }
        _ => unsupported(host, sets, ENUMERATOR_CLASS, selector, false),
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
        classes: HashMap<u64, String>,
        log: Vec<String>,
    }

    impl Fake {
        fn new() -> Self {
            let mut f = Self {
                next: 0x1000,
                ..Default::default()
            };
            f.text(0x10, "alpha");
            f.text(0x11, "alpha");
            f.text(0x12, "beta");
            f
        }

        fn text(&mut self, id: u64, value: &str) {
            self.texts.insert(id, value.to_string());
            self.classes.insert(id, "NSString".into());
        }

        fn object(&mut self, id: u64) -> u64 {
            self.classes.insert(id, "GuestNode".into());
            id
        }
    }

    impl CountedSetHost for Fake {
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

    fn set(host: &mut Fake, sets: &mut CountedSets) -> u64 {
        let id = host.alloc_object(CLASS);
        let args = [0u64; 8];
        assert_eq!(instance_message(host, sets, id, "init", &args), Some(id));
        id
    }

    fn send(
        host: &mut Fake,
        sets: &mut CountedSets,
        receiver: u64,
        selector: &str,
        arg: u64,
    ) -> u64 {
        let mut args = [0u64; 8];
        args[2] = arg;
        instance_message(host, sets, receiver, selector, &args).unwrap()
    }

    #[test]
    fn add_and_count_track_multiplicity_by_value() {
        let mut host = Fake::new();
        let mut sets = CountedSets::new();
        let s = set(&mut host, &mut sets);

        send(&mut host, &mut sets, s, "addObject:", 0x10);
        // Different NSString object, same characters: same entry.
        send(&mut host, &mut sets, s, "addObject:", 0x11);
        send(&mut host, &mut sets, s, "addObject:", 0x12);

        assert_eq!(send(&mut host, &mut sets, s, "count", 0), 2);
        assert_eq!(send(&mut host, &mut sets, s, "countForObject:", 0x10), 2);
        assert_eq!(send(&mut host, &mut sets, s, "countForObject:", 0x12), 1);
        assert_eq!(send(&mut host, &mut sets, s, "countForObject:", 0x99), 0);
        assert_eq!(send(&mut host, &mut sets, s, "containsObject:", 0x11), 1);
        assert_eq!(send(&mut host, &mut sets, s, "containsObject:", 0x99), 0);
    }

    #[test]
    fn remove_decrements_and_drops_at_zero() {
        let mut host = Fake::new();
        let mut sets = CountedSets::new();
        let s = set(&mut host, &mut sets);
        send(&mut host, &mut sets, s, "addObject:", 0x10);
        send(&mut host, &mut sets, s, "addObject:", 0x10);

        send(&mut host, &mut sets, s, "removeObject:", 0x11);
        assert_eq!(send(&mut host, &mut sets, s, "countForObject:", 0x10), 1);
        send(&mut host, &mut sets, s, "removeObject:", 0x10);
        assert_eq!(send(&mut host, &mut sets, s, "countForObject:", 0x10), 0);
        assert_eq!(send(&mut host, &mut sets, s, "count", 0), 0);
        // Removing an absent object is a no-op.
        send(&mut host, &mut sets, s, "removeObject:", 0x12);
        assert_eq!(send(&mut host, &mut sets, s, "count", 0), 0);

        send(&mut host, &mut sets, s, "addObject:", 0x12);
        send(&mut host, &mut sets, s, "removeAllObjects", 0);
        assert_eq!(send(&mut host, &mut sets, s, "count", 0), 0);
    }

    #[test]
    fn identity_objects_do_not_merge_and_all_objects_lists_each_once() {
        let mut host = Fake::new();
        let mut sets = CountedSets::new();
        let s = set(&mut host, &mut sets);
        host.object(0x20);
        host.object(0x21);
        send(&mut host, &mut sets, s, "addObject:", 0x20);
        send(&mut host, &mut sets, s, "addObject:", 0x20);
        send(&mut host, &mut sets, s, "addObject:", 0x21);

        assert_eq!(send(&mut host, &mut sets, s, "count", 0), 2);
        let array = send(&mut host, &mut sets, s, "allObjects", 0);
        assert_eq!(host.arrays[&array], vec![0x20, 0x21]);
        assert_eq!(send(&mut host, &mut sets, s, "anyObject", 0), 0x20);
        assert_eq!(send(&mut host, &mut sets, s, "member:", 0x21), 0x21);
        assert_eq!(send(&mut host, &mut sets, s, "member:", 0x99), 0);
    }

    #[test]
    fn object_enumerator_walks_distinct_members_then_returns_nil() {
        let mut host = Fake::new();
        let mut sets = CountedSets::new();
        let s = set(&mut host, &mut sets);
        send(&mut host, &mut sets, s, "addObject:", 0x10);
        send(&mut host, &mut sets, s, "addObject:", 0x11);
        send(&mut host, &mut sets, s, "addObject:", 0x12);

        let e = send(&mut host, &mut sets, s, "objectEnumerator", 0);
        assert_eq!(send(&mut host, &mut sets, e, "nextObject", 0), 0x10);
        assert_eq!(send(&mut host, &mut sets, e, "nextObject", 0), 0x12);
        assert_eq!(send(&mut host, &mut sets, e, "nextObject", 0), 0);
        assert_eq!(send(&mut host, &mut sets, e, "nextObject", 0), 0);
    }

    #[test]
    fn init_and_add_from_array_count_duplicates() {
        let mut host = Fake::new();
        let mut sets = CountedSets::new();
        host.arrays.insert(0x500, vec![0x10, 0x11, 0x12]);
        let id = host.alloc_object(CLASS);
        let mut args = [0u64; 8];
        args[2] = 0x500;
        assert_eq!(
            instance_message(&mut host, &mut sets, id, "initWithArray:", &args),
            Some(id)
        );
        assert_eq!(send(&mut host, &mut sets, id, "count", 0), 2);
        assert_eq!(send(&mut host, &mut sets, id, "countForObject:", 0x10), 2);
        assert_eq!(send(&mut host, &mut sets, id, "countForObject:", 0x12), 1);

        send(&mut host, &mut sets, id, "addObjectsFromArray:", 0x500);
        assert_eq!(send(&mut host, &mut sets, id, "countForObject:", 0x12), 2);
    }

    #[test]
    fn set_algebra_follows_documented_counted_set_rules() {
        let mut host = Fake::new();
        let mut sets = CountedSets::new();
        let a = set(&mut host, &mut sets);
        let b = set(&mut host, &mut sets);
        send(&mut host, &mut sets, a, "addObject:", 0x10);
        send(&mut host, &mut sets, a, "addObject:", 0x10);
        send(&mut host, &mut sets, a, "addObject:", 0x12);
        send(&mut host, &mut sets, b, "addObject:", 0x10);
        send(&mut host, &mut sets, b, "addObject:", 0x12);
        send(&mut host, &mut sets, b, "addObject:", 0x12);

        assert_eq!(send(&mut host, &mut sets, a, "intersectsSet:", b), 1);
        assert_eq!(send(&mut host, &mut sets, a, "isSubsetOfSet:", b), 0);
        assert_eq!(send(&mut host, &mut sets, b, "isSubsetOfSet:", a), 0);

        // unionSet: adds every occurrence, so counts add (2+1=3, 1+2=3).
        send(&mut host, &mut sets, a, "unionSet:", b);
        assert_eq!(send(&mut host, &mut sets, a, "countForObject:", 0x10), 3);
        assert_eq!(send(&mut host, &mut sets, a, "countForObject:", 0x12), 3);

        // minusSet: only one occurrence of each distinct object is removed.
        send(&mut host, &mut sets, a, "minusSet:", b);
        assert_eq!(send(&mut host, &mut sets, a, "countForObject:", 0x10), 2);
        assert_eq!(send(&mut host, &mut sets, a, "countForObject:", 0x12), 2);

        // intersectSet: keeps the smaller of the two counts.
        let c = set(&mut host, &mut sets);
        send(&mut host, &mut sets, c, "addObject:", 0x10);
        send(&mut host, &mut sets, c, "addObject:", 0x10);
        send(&mut host, &mut sets, c, "addObject:", 0x12);
        let d = set(&mut host, &mut sets);
        send(&mut host, &mut sets, d, "addObject:", 0x10);
        send(&mut host, &mut sets, d, "addObject:", 0x12);
        send(&mut host, &mut sets, d, "addObject:", 0x12);
        send(&mut host, &mut sets, c, "intersectSet:", d);
        assert_eq!(send(&mut host, &mut sets, c, "countForObject:", 0x10), 1);
        assert_eq!(send(&mut host, &mut sets, c, "countForObject:", 0x12), 1);

        // setSet: replaces contents entirely.
        send(&mut host, &mut sets, c, "setSet:", b);
        assert_eq!(send(&mut host, &mut sets, c, "countForObject:", 0x10), 1);
        assert_eq!(send(&mut host, &mut sets, c, "countForObject:", 0x12), 2);
        assert_eq!(send(&mut host, &mut sets, c, "isEqualToSet:", b), 1);
        assert_eq!(send(&mut host, &mut sets, c, "isEqualToSet:", a), 0);
    }

    #[test]
    fn fast_enumeration_members_are_distinct_and_belong_to_known_sets() {
        let mut host = Fake::new();
        let mut sets = CountedSets::new();
        let s = set(&mut host, &mut sets);
        send(&mut host, &mut sets, s, "addObject:", 0x10);
        send(&mut host, &mut sets, s, "addObject:", 0x11);
        send(&mut host, &mut sets, s, "addObject:", 0x12);

        assert_eq!(sets.fast_enumeration_members(s), Some(vec![0x10, 0x12]));
        assert_eq!(sets.fast_enumeration_members(0xdead), None);
        // The guest-memory batch write stays with the caller; the module
        // declines the selector instead of fabricating a count.
        let mut args = [0u64; 8];
        args[2] = 0x7000;
        args[3] = 0x7100;
        args[4] = 16;
        assert_eq!(
            instance_message(
                &mut host,
                &mut sets,
                s,
                "countByEnumeratingWithState:objects:count:",
                &args
            ),
            None
        );
        assert!(host.log.is_empty());
    }

    #[test]
    fn class_factories_produce_initialised_sets() {
        let mut host = Fake::new();
        let mut sets = CountedSets::new();
        host.arrays.insert(0x500, vec![0x10, 0x10, 0x12]);
        let mut args = [0u64; 8];
        args[2] = 0x500;
        let from_array = class_message(&mut host, &mut sets, CLASS, "countedSetWithArray:", &args)
            .expect("factory");
        assert_eq!(
            host.class_name(from_array),
            Some(CLASS),
            "factory returns a counted set"
        );
        assert_eq!(
            send(&mut host, &mut sets, from_array, "countForObject:", 0x10),
            2
        );

        let empty = class_message(
            &mut host,
            &mut sets,
            CLASS,
            "countedSetWithCapacity:",
            &[0; 8],
        )
        .expect("factory");
        assert_eq!(send(&mut host, &mut sets, empty, "count", 0), 0);
        // `alloc`/`new` are left to the generic allocator.
        assert_eq!(
            class_message(&mut host, &mut sets, CLASS, "alloc", &[0; 8]),
            None
        );
        assert_eq!(
            class_message(&mut host, &mut sets, CLASS, "new", &[0; 8]),
            None
        );
        // Other classes are untouched.
        assert_eq!(
            class_message(&mut host, &mut sets, "NSMutableSet", "set", &[0; 8]),
            None
        );
    }

    #[test]
    fn init_from_other_counted_set_copies_counts() {
        let mut host = Fake::new();
        let mut sets = CountedSets::new();
        let src = set(&mut host, &mut sets);
        send(&mut host, &mut sets, src, "addObject:", 0x10);
        send(&mut host, &mut sets, src, "addObject:", 0x10);
        let dst = host.alloc_object(CLASS);
        let mut args = [0u64; 8];
        args[2] = src;
        assert_eq!(
            instance_message(&mut host, &mut sets, dst, "initWithSet:", &args),
            Some(dst)
        );
        assert_eq!(send(&mut host, &mut sets, dst, "countForObject:", 0x10), 2);
        assert_eq!(send(&mut host, &mut sets, dst, "isEqualToSet:", src), 1);
    }

    #[test]
    fn duplicates_do_not_merge_across_value_types() {
        let mut host = Fake::new();
        let mut sets = CountedSets::new();
        let s = set(&mut host, &mut sets);
        host.decimals.insert(0x30, "1".into());
        host.classes.insert(0x30, "NSDecimalNumber".into());
        host.text(0x31, "1");
        send(&mut host, &mut sets, s, "addObject:", 0x30);
        send(&mut host, &mut sets, s, "addObject:", 0x31);
        assert_eq!(send(&mut host, &mut sets, s, "count", 0), 2);
        assert_eq!(send(&mut host, &mut sets, s, "countForObject:", 0x30), 1);
    }

    #[test]
    fn unsupported_selectors_log_a_ranked_missing_line_and_return_zero() {
        let mut host = Fake::new();
        let mut sets = CountedSets::new();
        let s = set(&mut host, &mut sets);
        assert_eq!(send(&mut host, &mut sets, s, "description", 0), 0);
        assert_eq!(send(&mut host, &mut sets, s, "description", 0), 0);
        assert_eq!(
            class_message(
                &mut host,
                &mut sets,
                CLASS,
                "countedSetWithNothing",
                &[0; 8]
            ),
            Some(0)
        );

        assert_eq!(host.log.len(), 3);
        assert!(host.log[0].contains("missing API #1 NSCountedSet -description"));
        assert!(host.log[0].contains("return=0"));
        // Same selector, second call: still rank 1, call count 2.
        assert!(host.log[1].contains("missing API #1 NSCountedSet -description calls=2"));
        // Class message, fewer calls, ranks below.
        assert!(host.log[2].contains("missing API #2 NSCountedSet +countedSetWithNothing calls=1"));
        let summary = sets.missing_summary();
        assert!(summary.contains("2 distinct, 3 calls"));
        assert!(summary.contains("#1 NSCountedSet -description calls=2"));
    }

    #[test]
    fn nil_arguments_are_no_ops_and_keep_the_set_consistent() {
        let mut host = Fake::new();
        let mut sets = CountedSets::new();
        let s = set(&mut host, &mut sets);
        send(&mut host, &mut sets, s, "addObject:", 0);
        assert_eq!(send(&mut host, &mut sets, s, "count", 0), 0);
        assert_eq!(send(&mut host, &mut sets, s, "countForObject:", 0), 0);
        assert_eq!(send(&mut host, &mut sets, s, "containsObject:", 0), 0);
        assert_eq!(send(&mut host, &mut sets, s, "member:", 0), 0);
        assert_eq!(send(&mut host, &mut sets, s, "anyObject", 0), 0);
        send(&mut host, &mut sets, s, "addObjectsFromArray:", 0);
        send(&mut host, &mut sets, s, "removeObject:", 0);
        assert_eq!(send(&mut host, &mut sets, s, "count", 0), 0);

        // An empty set's allObjects is an allocated, empty array.
        let empty = send(&mut host, &mut sets, s, "allObjects", 0);
        assert_eq!(host.arrays[&empty], Vec::<u64>::new());

        // nil array on init leaves an initialised, empty set.
        let id = host.alloc_object(CLASS);
        let mut args = [0u64; 8];
        args[2] = 0;
        assert_eq!(
            instance_message(&mut host, &mut sets, id, "initWithArray:", &args),
            Some(id)
        );
        assert_eq!(send(&mut host, &mut sets, id, "count", 0), 0);
        assert!(host.log.is_empty(), "nil arguments are legal, not missing");
    }

    #[test]
    fn unreadable_collections_log_missing_and_do_not_half_initialise() {
        let mut host = Fake::new();
        let mut sets = CountedSets::new();
        let id = host.alloc_object(CLASS);
        let mut args = [0u64; 8];
        args[2] = 0x9999; // not a known NSArray
        assert_eq!(
            instance_message(&mut host, &mut sets, id, "initWithArray:", &args),
            Some(0)
        );
        assert!(!sets.is_counted_set(id), "no state for an unreadable array");
        assert!(host.log[0].contains("NSCountedSet -initWithArray:"));

        // addObjectsFromArray: against an unreadable array is likewise logged.
        let s = set(&mut host, &mut sets);
        assert_eq!(
            send(&mut host, &mut sets, s, "addObjectsFromArray:", 0x9999),
            0
        );
        assert_eq!(send(&mut host, &mut sets, s, "count", 0), 0);
        assert!(host.log[1].contains("NSCountedSet -addObjectsFromArray:"));

        // A plain NSMutableSet argument is not a counted set.
        let mut other = [0u64; 8];
        other[2] = 0x4444;
        host.classes.insert(0x4444, "NSMutableSet".into());
        assert_eq!(
            instance_message(&mut host, &mut sets, s, "unionSet:", &other),
            Some(0)
        );
        assert!(host.log[2].contains("NSCountedSet -unionSet:"));
    }

    #[test]
    fn enumerator_snapshot_survives_mutation() {
        let mut host = Fake::new();
        let mut sets = CountedSets::new();
        let s = set(&mut host, &mut sets);
        send(&mut host, &mut sets, s, "addObject:", 0x10);
        send(&mut host, &mut sets, s, "addObject:", 0x12);
        let e = send(&mut host, &mut sets, s, "objectEnumerator", 0);

        // Mutating the set must not change what the enumerator yields.
        send(&mut host, &mut sets, s, "removeObject:", 0x10);
        send(&mut host, &mut sets, s, "addObject:", 0x21);
        assert_eq!(send(&mut host, &mut sets, e, "nextObject", 0), 0x10);
        assert_eq!(send(&mut host, &mut sets, e, "nextObject", 0), 0x12);
        assert_eq!(send(&mut host, &mut sets, e, "nextObject", 0), 0);
    }

    #[test]
    fn set_set_with_nil_empties_the_receiver() {
        let mut host = Fake::new();
        let mut sets = CountedSets::new();
        let s = set(&mut host, &mut sets);
        send(&mut host, &mut sets, s, "addObject:", 0x10);
        assert_eq!(send(&mut host, &mut sets, s, "setSet:", 0), 0);
        assert_eq!(send(&mut host, &mut sets, s, "count", 0), 0);
    }

    /// Independent reference model: a plain map from a typed key to a count,
    /// written without reusing any module helper, so a mistake in the module's
    /// bookkeeping cannot hide by being mirrored here.
    #[derive(Default)]
    struct Reference {
        counts: std::collections::BTreeMap<(u8, String), u64>,
    }

    impl Reference {
        fn add(&mut self, key: (u8, String)) {
            *self.counts.entry(key).or_insert(0) += 1;
        }
        fn add_n(&mut self, key: (u8, String), n: u64) {
            for _ in 0..n {
                self.add(key.clone());
            }
        }
        fn remove(&mut self, key: &(u8, String)) {
            if let Some(c) = self.counts.get_mut(key) {
                *c -= 1;
                if *c == 0 {
                    self.counts.remove(key);
                }
            }
        }
        fn count(&self, key: &(u8, String)) -> u64 {
            self.counts.get(key).copied().unwrap_or(0)
        }
        fn distinct(&self) -> usize {
            self.counts.len()
        }
        fn union(&mut self, other: &Reference) {
            for (k, n) in other.counts.clone() {
                self.add_n(k, n);
            }
        }
        fn minus(&mut self, other: &Reference) {
            for k in other.counts.keys().cloned().collect::<Vec<_>>() {
                self.remove(&k);
            }
        }
        fn intersect(&mut self, other: &Reference) {
            for (k, mine) in self.counts.clone() {
                let theirs = other.count(&k);
                let keep = mine.min(theirs);
                self.counts.insert(k.clone(), keep);
                if keep == 0 {
                    self.counts.remove(&k);
                }
            }
        }
    }

    fn reference_key(host: &Fake, object: u64) -> (u8, String) {
        if let Some(t) = host.texts.get(&object) {
            (0, t.clone())
        } else if let Some(d) = host.decimals.get(&object) {
            (1, d.clone())
        } else {
            (2, format!("{object:#x}"))
        }
    }

    /// Deterministic xorshift so the run is reproducible from the seed alone.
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
        fn pick(&mut self, n: u64) -> u64 {
            self.next() % n
        }
    }

    #[test]
    fn differential_against_reference_model() {
        let mut host = Fake::new();
        // A pool of string objects: several pairs share characters, so value
        // equality is exercised, plus identity objects.
        let mut objects = Vec::new();
        for (id, text) in [
            (0x100u64, "red"),
            (0x101, "red"),
            (0x102, "green"),
            (0x103, "blue"),
            (0x104, "blue"),
            (0x105, "cyan"),
        ] {
            host.text(id, text);
            objects.push(id);
        }
        for id in [0x200u64, 0x201, 0x202] {
            host.object(id);
            objects.push(id);
        }
        // Numbers keep their own value space.
        for (id, val) in [(0x300u64, "1"), (0x301, "2")] {
            host.decimals.insert(id, val.into());
            host.classes.insert(id, "NSDecimalNumber".into());
            objects.push(id);
        }

        let mut sets = CountedSets::new();
        let s = set(&mut host, &mut sets);
        let other = set(&mut host, &mut sets);
        let mut reference = Reference::default();
        let mut reference_other = Reference::default();

        let mut rng = Rng(0x5eed_2026_dead_beef);
        for step in 0..600 {
            let obj = objects[rng.pick(objects.len() as u64) as usize];
            let key = reference_key(&host, obj);
            match rng.pick(12) {
                0..=4 => {
                    send(&mut host, &mut sets, s, "addObject:", obj);
                    reference.add(key);
                }
                5..=6 => {
                    send(&mut host, &mut sets, s, "removeObject:", obj);
                    reference.remove(&key);
                }
                7 => {
                    send(&mut host, &mut sets, other, "addObject:", obj);
                    reference_other.add(key);
                }
                8 => {
                    send(&mut host, &mut sets, s, "unionSet:", other);
                    reference.union(&reference_other);
                }
                9 => {
                    send(&mut host, &mut sets, s, "minusSet:", other);
                    reference.minus(&reference_other);
                }
                10 => {
                    send(&mut host, &mut sets, s, "intersectSet:", other);
                    reference.intersect(&reference_other);
                }
                _ => {
                    // setSet: replaces the other set with the receiver's contents.
                    send(&mut host, &mut sets, other, "setSet:", s);
                    reference_other = Reference {
                        counts: reference.counts.clone(),
                    };
                }
            }

            // Compare every observable datum after every step.
            assert_eq!(
                send(&mut host, &mut sets, s, "count", 0) as usize,
                reference.distinct(),
                "distinct count diverged at step {step}"
            );
            for obj in &objects {
                let key = reference_key(&host, *obj);
                assert_eq!(
                    send(&mut host, &mut sets, s, "countForObject:", *obj),
                    reference.count(&key),
                    "countForObject diverged at step {step} for {key:?}"
                );
            }
            let array = send(&mut host, &mut sets, s, "allObjects", 0);
            let listed = &host.arrays[&array];
            assert_eq!(
                listed.len(),
                reference.distinct(),
                "allObjects size at {step}"
            );
            let mut listed_keys: Vec<(u8, String)> =
                listed.iter().map(|o| reference_key(&host, *o)).collect();
            listed_keys.sort();
            let mut expected: Vec<(u8, String)> = reference.counts.keys().cloned().collect();
            expected.sort();
            assert_eq!(listed_keys, expected, "allObjects members at {step}");
        }
        assert!(host.log.is_empty(), "no unsupported path was taken");
    }

    #[test]
    fn foreign_receivers_and_zero_are_left_alone() {
        let mut host = Fake::new();
        let mut sets = CountedSets::new();
        host.arrays.insert(0x40, vec![0x10]);
        host.classes.insert(0x40, "NSArray".into());
        assert_eq!(
            instance_message(&mut host, &mut sets, 0x40, "count", &[0; 8]),
            None
        );
        assert_eq!(
            instance_message(&mut host, &mut sets, 0, "count", &[0; 8]),
            None
        );
        assert!(
            host.log.is_empty(),
            "no missing-API noise for foreign receivers"
        );
    }
}
