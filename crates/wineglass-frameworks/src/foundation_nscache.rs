//! `NSCache`: documented Foundation cache semantics.
//!
//! The behaviour modelled here follows Apple's documentation:
//!
//! * A cache stores key-value pairs and may drop them at any time, so an app is
//!   written to survive a miss. A hit that is really a hit, a miss that is
//!   really a miss, and limits that are really enforced are therefore the whole
//!   observable contract; inventing a hit would be the one failure a correct
//!   app cannot handle.
//! * `setObject:forKey:cost:` "associates the key-value pair with the specified
//!   cost", and that cost "is used to compute a sum encompassing the costs of
//!   all the objects in the cache". Replacing a key therefore frees the old
//!   entry's cost before the new one is counted.
//! * `countLimit` is "the maximum number of objects the cache should hold" and
//!   `totalCostLimit` "the maximum total cost that the cache can hold before it
//!   starts evicting objects"; `0` means no limit for both, and both are
//!   documented as advisory rather than strict. Eviction order is explicitly
//!   not guaranteed.
//! * `removeAllObjects` "empties the cache"; `removeObjectForKey:` removes one
//!   entry. Neither is an eviction, so neither may be reported as one.
//! * A cache "does not copy the key objects" the way `NSMutableDictionary`
//!   does, so keys are compared by the key object's own equality.
//!
//! Nothing here knows about any particular app. Paths this model cannot honour
//! are answered with the safe default and recorded in a ranked missing-API
//! tally, one ranked line per distinct selector: `setDelegate:` and
//! `cache:willEvictObject:` (a guest IMP cannot be invoked from here),
//! `evictsObjectsWithDiscardedContent` and the rest of the
//! `NSDiscardableContent` path, and keys that are not `NSString`s compared
//! through `-isEqual:`/`-hash`.
//!
//! Two points the platform documentation leaves to the implementation are
//! pinned down here so the behaviour is testable, and each is marked
//! `DECISION`:
//!
//! - Eviction order. Apple documents that the eviction order is not guaranteed,
//!   so any order is conformant; this implementation evicts the least recently
//!   inserted entry first, which is deterministic and cheap to reason about.
//! - Enforcement moment. Both limits are advisory — the cache "could be evicted
//!   instantly, later, or possibly never". Evicting instantly is inside that
//!   range, so limits are enforced on insertion and again when a limit is
//!   lowered, which keeps the cache inside its limits after every mutating call
//!   rather than depending on a later insert.
//!
//! Known divergence, stated rather than hidden: a real cache retains the key
//! object, so a key mutated after insertion is looked up by its new contents.
//! Here a key's contents are hashed when it is stored, so a guest that mutates
//! an `NSMutableString` key after inserting will still hit the old entry. No
//! covered app path does that, and copying keeps the map sound while the guest
//! can still mutate the string; it is a limit of the covered set, not a claim
//! of full parity. Stored objects are likewise kept only as handles: nothing
//! here retains or releases them, because ownership belongs to the ObjC runtime.
#![allow(dead_code)]

use std::collections::HashMap;

/// Longest accepted key, in bytes. Keys are guest-supplied strings.
pub const MAX_KEY: usize = 1024;
/// Longest accepted `name`, in bytes. Only ever echoed to the guest.
pub const MAX_NAME: usize = 1024;
/// Largest cost accepted from the guest, so a hostile or mistaken value cannot
/// make the running total overflow before the limits are applied.
pub const MAX_COST: usize = 1 << 40;

/// A guest object handle (the `id` an app stores). The cache never inspects it
/// beyond handing the same value back.
pub type ObjectHandle = u64;

/// Key identity for the covered call set: an `NSString` key, compared by
/// content, which is what `-isEqual:`/`-hash` give for strings. Non-string keys
/// are outside the covered set and are tallied, not guessed at.
pub type Key = str;

/// One entry the cache dropped on its own. An explicit removal never produces
/// one, which is why removals are reported separately.
///
/// With no delegate support in the covered set there is nobody to notify, but
/// the value is still returned so the reason a key vanished is never implicit:
/// the caller can tell an eviction from a removal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Eviction {
    pub key: String,
    pub object: ObjectHandle,
}

#[derive(Debug, Clone)]
struct Entry {
    object: ObjectHandle,
    cost: usize,
    /// Insertion order. Smallest is evicted first.
    sequence: u64,
}

/// An NSCache instance.
#[derive(Debug, Default, Clone)]
pub struct NsCache {
    entries: HashMap<String, Entry>,
    /// 0 means "no limit", matching the documented meaning of both limits.
    count_limit: usize,
    total_cost_limit: usize,
    total_cost: usize,
    next_sequence: u64,
    name: String,
}

impl NsCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// `-count`: the number of entries currently cached. Not the number ever
    /// stored: an evicted or removed entry is gone from this count.
    pub fn count(&self) -> usize {
        self.entries.len()
    }

    /// Sum of the costs of the entries currently cached. Costs are only counted
    /// while the entry is present, so eviction lowers this immediately.
    pub fn total_cost(&self) -> usize {
        self.total_cost
    }

    pub fn count_limit(&self) -> usize {
        self.count_limit
    }

    pub fn total_cost_limit(&self) -> usize {
        self.total_cost_limit
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn set_name(&mut self, name: &str) {
        self.name = name.chars().take(MAX_NAME).collect();
    }

    /// `-objectForKey:` — the stored handle, or `None` for a miss.
    pub fn object(&self, key: &Key) -> Option<ObjectHandle> {
        self.entries.get(key).map(|entry| entry.object)
    }

    /// `-setObject:forKey:` (cost 0) and `-setObject:forKey:cost:`.
    ///
    /// Returns whatever had to be evicted to stay within the limits, including
    /// the just-inserted entry when its own cost cannot fit.
    pub fn set(&mut self, key: &Key, object: ObjectHandle, cost: usize) -> Vec<Eviction> {
        if let Some(previous) = self.entries.remove(key) {
            // Replacing an entry frees its cost, and the new value counts as a
            // fresh insertion for eviction order.
            self.total_cost = self.total_cost.saturating_sub(previous.cost);
        }
        self.entries.insert(
            key.to_owned(),
            Entry {
                object,
                cost,
                sequence: self.next_sequence,
            },
        );
        self.next_sequence += 1;
        self.total_cost = self.total_cost.saturating_add(cost);
        self.enforce_limits()
    }

    /// `-removeObjectForKey:` — explicit removal. Returns the removed handle.
    /// No [`Eviction`] is produced: the delegate is not told about removals the
    /// app asked for.
    pub fn remove(&mut self, key: &Key) -> Option<ObjectHandle> {
        let entry = self.entries.remove(key)?;
        self.total_cost = self.total_cost.saturating_sub(entry.cost);
        Some(entry.object)
    }

    /// `-removeAllObjects`. Returns how many entries were dropped.
    pub fn remove_all(&mut self) -> usize {
        let dropped = self.entries.len();
        self.entries.clear();
        self.total_cost = 0;
        dropped
    }

    /// `-setCountLimit:`. 0 removes the limit.
    pub fn set_count_limit(&mut self, limit: usize) -> Vec<Eviction> {
        self.count_limit = limit;
        self.enforce_limits()
    }

    /// `-setTotalCostLimit:`. 0 removes the limit.
    pub fn set_total_cost_limit(&mut self, limit: usize) -> Vec<Eviction> {
        self.total_cost_limit = limit;
        self.enforce_limits()
    }

    /// Drop entries until both limits hold. DECISION: enforced eagerly. Within
    /// each limit the least recently inserted entry goes first.
    fn enforce_limits(&mut self) -> Vec<Eviction> {
        let mut evicted = Vec::new();
        loop {
            let over_count = self.count_limit != 0 && self.entries.len() > self.count_limit;
            let over_cost = self.total_cost_limit != 0 && self.total_cost > self.total_cost_limit;
            if !over_count && !over_cost {
                return evicted;
            }
            let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.sequence)
                .map(|(key, entry)| (key.clone(), entry.object, entry.cost))
            else {
                // No entries left, so no limit can still be exceeded: both
                // conditions compare a count or sum that is now zero.
                return evicted;
            };
            self.entries.remove(&oldest.0);
            self.total_cost = self.total_cost.saturating_sub(oldest.2);
            evicted.push(Eviction {
                key: oldest.0,
                object: oldest.1,
            });
        }
    }
}

// ---- Ranked missing-API accounting ---------------------------------------

#[derive(Clone, Debug, Default)]
struct MissingHit {
    calls: u64,
    main_calls: u64,
    first_site: u64,
}

/// Per-class tally of selectors this model does not answer. Mirrors the shared
/// missing-API log's weights (a call counts once, a main-thread call four more,
/// and an unknowable result once more), so a line here is comparable with a
/// line from `wineglass_objc::missing`.
#[derive(Clone, Debug, Default)]
pub struct MissingTally {
    entries: Vec<(String, MissingHit)>,
}

impl MissingTally {
    /// Record one unsupported selector. Returns the ranked line the first time
    /// that selector is seen; later hits only update the counts, so a storm of
    /// one selector cannot flood the log.
    pub fn record(
        &mut self,
        selector: &str,
        on_main_thread: bool,
        call_site: u64,
    ) -> Option<String> {
        let first = !self.entries.iter().any(|(name, _)| name == selector);
        if first {
            self.entries.push((
                selector.to_owned(),
                MissingHit {
                    calls: 0,
                    main_calls: 0,
                    first_site: call_site,
                },
            ));
        }
        let hit = self
            .entries
            .iter_mut()
            .find(|(name, _)| name == selector)
            .map(|(_, hit)| hit)?;
        hit.calls += 1;
        if on_main_thread {
            hit.main_calls += 1;
        }
        let (calls, main_calls, first_site, score) =
            (hit.calls, hit.main_calls, hit.first_site, impact(hit));
        if !first {
            return None;
        }
        let mut ranked: Vec<(&str, u64)> = self
            .entries
            .iter()
            .map(|(name, hit)| (name.as_str(), impact(hit)))
            .collect();
        ranked.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
        let rank = ranked.iter().position(|(name, _)| *name == selector)?;
        Some(format!(
            "[wineglass:nscache] missing-API rank #{}/{} [class-sel] NSCache {selector} impact={score} calls={calls} main={main_calls} first_site=0x{first_site:x}",
            rank + 1,
            ranked.len(),
        ))
    }

    pub fn distinct(&self) -> usize {
        self.entries.len()
    }
}

fn impact(hit: &MissingHit) -> u64 {
    // calls + 4 * main-thread calls + 1 * (an unsupported cache selector still
    // returns a value the guest may consume, so every call may consume it).
    hit.calls + hit.main_calls * 4 + hit.calls
}

// ---- Guest-facing dispatch ------------------------------------------------
// Everything below talks to the emulated Objective-C runtime. It is excluded
// when the file is compiled standalone for its unit tests (`--cfg
// wg_standalone_core`), which is how the semantics above are verified without a
// full workspace build.
#[cfg(not(wg_standalone_core))]
mod guest {
    use super::*;
    use crate::{FrameworkState, GuestMemory, StubOutcome};
    use wineglass_objc::ObjcRuntime;
    use wineglass_runtime::stubs::StubArgs;

    const CLASS: &str = "NSCache";

    /// Selectors this model answers. Anything else is tallied.
    const SELECTORS: &[&str] = &[
        "init",
        "setObject:forKey:",
        "setObject:forKey:cost:",
        "objectForKey:",
        "removeObjectForKey:",
        "removeAllObjects",
        "count",
        "countLimit",
        "setCountLimit:",
        "totalCostLimit",
        "setTotalCostLimit:",
        "name",
        "setName:",
    ];

    /// `NSObject` basics that other layers answer; never counted as missing.
    const IGNORED: &[&str] = &[
        "retain",
        "release",
        "autorelease",
        "dealloc",
        "class",
        "isKindOfClass:",
        "respondsToSelector:",
    ];

    /// Every live `NSCache` in the session, keyed by its guest object address.
    #[derive(Debug, Clone, Default)]
    pub(crate) struct Store {
        caches: HashMap<u64, NsCache>,
        missing: MissingTally,
    }

    pub(crate) fn register_class(objc: &mut ObjcRuntime) {
        objc.register_class(
            CLASS,
            Some("NSObject"),
            SELECTORS.iter().map(|name| (*name).to_owned()).collect(),
        );
    }

    fn note(store: &mut Store, selector: &str, a: &StubArgs<'_>) {
        if let Some(line) = store
            .missing
            .record(selector, a.on_main_thread, a.call_site)
        {
            eprintln!("{line}");
        }
    }

    /// A limit argument is an `NSInteger`: a negative value is outside the
    /// documented range (the documentation only gives meaning to `0` and to a
    /// positive maximum), so it is treated as no limit rather than wrapping into
    /// an enormous positive one.
    fn limit_arg(value: u64, cap: usize) -> usize {
        let signed = value as i64;
        if signed <= 0 {
            0
        } else {
            (signed as usize).min(cap)
        }
    }

    pub(crate) fn instance_message(
        g: &mut FrameworkState,
        receiver: u64,
        selector: &str,
        a: &StubArgs<'_>,
        mem: &GuestMemory,
    ) -> Option<StubOutcome> {
        if g.objc.object_class(receiver) != Some(CLASS) || IGNORED.contains(&selector) {
            return None;
        }
        let mut store = std::mem::take(&mut g.nscache);
        let outcome = dispatch(g, &mut store, receiver, selector, a, mem);
        g.nscache = store;
        Some(outcome)
    }

    fn dispatch(
        g: &mut FrameworkState,
        store: &mut Store,
        receiver: u64,
        selector: &str,
        a: &StubArgs<'_>,
        mem: &GuestMemory,
    ) -> StubOutcome {
        match selector {
            "init" => {
                store.caches.entry(receiver).or_default();
                StubOutcome::Return(receiver)
            }
            "setObject:forKey:" | "setObject:forKey:cost:" => {
                let object = a.args[2];
                let key = g.resolve_string_arg(a.args[3], mem);
                // A key the runtime cannot read as an NSString is outside the
                // covered set: a cache keyed on a garbage string would answer
                // every later lookup wrongly instead of missing.
                if key.is_empty() || key.len() > MAX_KEY {
                    note(store, selector, a);
                    return StubOutcome::Return(0);
                }
                let cost = if selector == "setObject:forKey:cost:" {
                    (a.args[4] as usize).min(MAX_COST)
                } else {
                    0
                };
                // No delegate can be registered through the covered set, so an
                // eviction owes no callback and the entries simply go.
                let _ = store
                    .caches
                    .entry(receiver)
                    .or_default()
                    .set(&key, object, cost);
                StubOutcome::Return(0)
            }
            "objectForKey:" => {
                let key = g.resolve_string_arg(a.args[2], mem);
                let object = store
                    .caches
                    .get(&receiver)
                    .and_then(|cache| cache.object(&key))
                    .unwrap_or(0);
                StubOutcome::Return(object)
            }
            "removeObjectForKey:" => {
                let key = g.resolve_string_arg(a.args[2], mem);
                if let Some(cache) = store.caches.get_mut(&receiver) {
                    cache.remove(&key);
                }
                StubOutcome::Return(0)
            }
            "removeAllObjects" => {
                if let Some(cache) = store.caches.get_mut(&receiver) {
                    cache.remove_all();
                }
                StubOutcome::Return(0)
            }
            "count" => StubOutcome::Return(
                store
                    .caches
                    .get(&receiver)
                    .map_or(0, |cache| cache.count() as u64),
            ),
            "countLimit" => StubOutcome::Return(
                store
                    .caches
                    .get(&receiver)
                    .map_or(0, |cache| cache.count_limit() as u64),
            ),
            "setCountLimit:" => {
                let limit = limit_arg(a.args[2], usize::MAX / 2);
                if let Some(cache) = store.caches.get_mut(&receiver) {
                    let _ = cache.set_count_limit(limit);
                }
                StubOutcome::Return(0)
            }
            "totalCostLimit" => StubOutcome::Return(
                store
                    .caches
                    .get(&receiver)
                    .map_or(0, |cache| cache.total_cost_limit() as u64),
            ),
            "setTotalCostLimit:" => {
                let limit = limit_arg(a.args[2], MAX_COST);
                if let Some(cache) = store.caches.get_mut(&receiver) {
                    let _ = cache.set_total_cost_limit(limit);
                }
                StubOutcome::Return(0)
            }
            "name" => {
                let name = store
                    .caches
                    .get(&receiver)
                    .map(|cache| cache.name().to_owned())
                    .unwrap_or_default();
                // Always an NSString, never nil: the property is documented to
                // have a value, and an empty name is what a fresh cache has.
                StubOutcome::Return(g.ns_string(name))
            }
            "setName:" => {
                let name = g.resolve_string_arg(a.args[2], mem);
                if let Some(cache) = store.caches.get_mut(&receiver) {
                    cache.set_name(&name);
                }
                StubOutcome::Return(0)
            }
            _ => {
                note(store, selector, a);
                StubOutcome::Return(0)
            }
        }
    }
}

#[cfg(not(wg_standalone_core))]
pub(crate) use guest::{instance_message, register_class, Store as NsCacheStore};

#[cfg(test)]
mod tests {
    use super::*;

    fn evicted_keys(evictions: &[Eviction]) -> Vec<&str> {
        evictions.iter().map(|e| e.key.as_str()).collect()
    }

    #[test]
    fn stores_and_returns_the_exact_handle() {
        let mut cache = NsCache::new();
        assert!(cache.set("avatar", 0x1000, 0).is_empty());
        assert_eq!(cache.object("avatar"), Some(0x1000));
        assert_eq!(cache.count(), 1);
    }

    #[test]
    fn miss_returns_none_instead_of_a_default() {
        let cache = NsCache::new();
        // A fabricated hit here would be consumed as real guest data; the only
        // correct answer for an absent key is a miss.
        assert_eq!(cache.object("absent"), None);
        assert_eq!(cache.count(), 0);
    }

    #[test]
    fn replacing_a_key_changes_the_object_and_keeps_one_entry() {
        let mut cache = NsCache::new();
        cache.set("k", 1, 0);
        assert!(cache.set("k", 2, 0).is_empty());
        assert_eq!(cache.object("k"), Some(2));
        assert_eq!(cache.count(), 1);
    }

    #[test]
    fn replacement_frees_the_old_cost() {
        let mut cache = NsCache::new();
        cache.set("k", 1, 40);
        assert_eq!(cache.total_cost(), 40);
        cache.set("k", 2, 10);
        assert_eq!(cache.total_cost(), 10);
    }

    #[test]
    fn remove_returns_the_handle_without_reporting_an_eviction() {
        let mut cache = NsCache::new();
        cache.set("k", 7, 5);
        assert_eq!(cache.remove("k"), Some(7));
        assert_eq!(cache.remove("k"), None);
        assert_eq!(cache.object("k"), None);
        assert_eq!(cache.total_cost(), 0);
    }

    #[test]
    fn remove_all_drops_everything_and_reports_the_count() {
        let mut cache = NsCache::new();
        cache.set("a", 1, 3);
        cache.set("b", 2, 4);
        assert_eq!(cache.remove_all(), 2);
        assert_eq!(cache.count(), 0);
        assert_eq!(cache.total_cost(), 0);
        assert_eq!(cache.object("a"), None);
    }

    #[test]
    fn count_limit_evicts_the_least_recently_inserted() {
        let mut cache = NsCache::new();
        cache.set_count_limit(2);
        cache.set("first", 1, 0);
        cache.set("second", 2, 0);
        let evicted = cache.set("third", 3, 0);
        // DECISION: oldest first; the docs leave the order unspecified.
        assert_eq!(evicted_keys(&evicted), vec!["first"]);
        assert_eq!(evicted[0].object, 1);
        assert_eq!(cache.count(), 2);
        assert_eq!(cache.object("first"), None);
        assert_eq!(cache.object("third"), Some(3));
    }

    #[test]
    fn total_cost_limit_evicts_until_the_sum_fits() {
        let mut cache = NsCache::new();
        cache.set_total_cost_limit(100);
        cache.set("a", 1, 60);
        cache.set("b", 2, 30);
        assert_eq!(cache.total_cost(), 90);
        let evicted = cache.set("c", 3, 40);
        // 130 > 100, so the oldest entry goes and the sum lands at 70.
        assert_eq!(evicted_keys(&evicted), vec!["a"]);
        assert_eq!(cache.total_cost(), 70);
        assert!(cache.object("c").is_some());
    }

    #[test]
    fn an_entry_larger_than_the_whole_cost_limit_is_not_retained() {
        let mut cache = NsCache::new();
        cache.set_total_cost_limit(50);
        let evicted = cache.set("huge", 9, 80);
        // Retaining it would leave the cache permanently over its own limit,
        // which the app would observe as totalCost > totalCostLimit.
        assert_eq!(evicted_keys(&evicted), vec!["huge"]);
        assert_eq!(cache.count(), 0);
        assert_eq!(cache.total_cost(), 0);
        assert_eq!(cache.object("huge"), None);
    }

    #[test]
    fn lowering_a_limit_enforces_it_immediately() {
        let mut cache = NsCache::new();
        cache.set("a", 1, 0);
        cache.set("b", 2, 0);
        cache.set("c", 3, 0);
        let evicted = cache.set_count_limit(1);
        assert_eq!(evicted_keys(&evicted), vec!["a", "b"]);
        assert_eq!(cache.count(), 1);
        assert_eq!(cache.object("c"), Some(3));
    }

    #[test]
    fn zero_limits_mean_no_limit() {
        let mut cache = NsCache::new();
        assert_eq!(cache.count_limit(), 0);
        assert_eq!(cache.total_cost_limit(), 0);
        for index in 0..64u64 {
            assert!(cache.set(&index.to_string(), index, 1_000).is_empty());
        }
        assert_eq!(cache.count(), 64);
        assert_eq!(cache.total_cost(), 64_000);
    }

    #[test]
    fn name_round_trips_and_does_not_affect_entries() {
        let mut cache = NsCache::new();
        cache.set("k", 1, 0);
        assert_eq!(cache.name(), "");
        cache.set_name("image thumbnails");
        assert_eq!(cache.name(), "image thumbnails");
        assert_eq!(cache.object("k"), Some(1));
    }

    #[test]
    fn name_is_bounded_so_a_guest_cannot_grow_it_without_limit() {
        let mut cache = NsCache::new();
        cache.set_name(&"n".repeat(MAX_NAME * 4));
        assert_eq!(cache.name().chars().count(), MAX_NAME);
    }

    #[test]
    fn missing_tally_reports_each_unsupported_selector_once_with_a_rank() {
        let mut tally = MissingTally::new_for_test();
        // First sighting of one selector: a ranked line, this selector alone.
        let line = tally
            .record("setDelegate:", true, 0x1000_2a10)
            .expect("first sighting logs");
        assert!(line.contains("missing-API rank #1/1"), "{line}");
        assert!(line.contains("NSCache setDelegate:"), "{line}");
        // impact = 1 call + 4 main-thread + 1 unknowable = 6.
        assert!(line.contains("impact=6"), "{line}");
        // Later sightings only update counts, so a loop cannot flood the log.
        assert!(tally.record("setDelegate:", true, 0x1000_2a10).is_none());
        // A second selector ranks behind the first on equal impact (name order).
        let line = tally
            .record("evictsObjectsWithDiscardedContent", true, 0x1000_2b04)
            .expect("first sighting logs");
        assert!(line.contains("rank #2/2"), "{line}");
        assert_eq!(tally.distinct(), 2);
    }

    /// Deterministic generator so a failing run is reproducible from the seed
    /// alone; no dependency on a random crate.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            // xorshift64*
            let mut x = self.0;
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            self.0 = x;
            x.wrapping_mul(0x2545_f491_4f6c_dd1d)
        }

        fn below(&mut self, bound: u64) -> u64 {
            self.next() % bound
        }
    }

    /// Documented behaviour under arbitrary interleavings: whatever the cache
    /// evicts, the entries it reports must exactly account for what is no
    /// longer there. A cache that silently dropped an entry the app was told
    /// nothing about would surface as a mystery miss in the guest, and a cache
    /// that reported an eviction while keeping the entry would leak what the
    /// app believes it freed. Both are checked after every operation against a
    /// shadow map built only from the values the cache returned.
    #[test]
    fn eviction_results_account_for_all_state_under_random_operations() {
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        let mut cache = NsCache::new();
        let mut present: HashMap<String, (ObjectHandle, usize)> = HashMap::new();
        let mut next_object = 1u64;

        for step in 0..4_000 {
            let key = format!("k{}", rng.below(12));
            match rng.below(100) {
                0..=54 => {
                    let cost = rng.below(30) as usize;
                    let object = next_object;
                    next_object += 1;
                    let evicted = cache.set(&key, object, cost);
                    present.insert(key.clone(), (object, cost));
                    for eviction in evicted {
                        assert_eq!(
                            present.remove(&eviction.key).map(|entry| entry.0),
                            Some(eviction.object),
                            "step {step}: evicted {eviction:?} was not the stored entry"
                        );
                        assert!(
                            cache.object(&eviction.key).is_none(),
                            "step {step}: {eviction:?} still readable after eviction"
                        );
                    }
                }
                55..=74 => {
                    if let Some(object) = cache.remove(&key) {
                        assert_eq!(
                            present.remove(&key).map(|entry| entry.0),
                            Some(object),
                            "step {step}: remove returned an object the model did not hold"
                        );
                    } else {
                        assert!(
                            !present.contains_key(&key),
                            "step {step}: remove missed a key the model holds"
                        );
                    }
                }
                75..=79 => {
                    cache.remove_all();
                    present.clear();
                }
                80..=89 => {
                    let limit = rng.below(8) as usize;
                    for eviction in cache.set_count_limit(limit) {
                        assert!(
                            present.remove(&eviction.key).is_some(),
                            "step {step}: count limit evicted an unknown key"
                        );
                    }
                }
                _ => {
                    let limit = rng.below(80) as usize;
                    for eviction in cache.set_total_cost_limit(limit) {
                        assert!(
                            present.remove(&eviction.key).is_some(),
                            "step {step}: cost limit evicted an unknown key"
                        );
                    }
                }
            }

            // Every key the cache will answer for, and nothing else.
            for (stored_key, (object, _)) in &present {
                assert_eq!(
                    cache.object(stored_key),
                    Some(*object),
                    "step {step}: {stored_key} present in model but not in cache"
                );
            }
            for candidate in 0..12 {
                let candidate = format!("k{candidate}");
                if !present.contains_key(&candidate) {
                    assert!(
                        cache.object(&candidate).is_none(),
                        "step {step}: {candidate} readable but not accounted for"
                    );
                }
            }

            assert_eq!(cache.count(), present.len(), "step {step}: count drifted");
            assert_eq!(
                cache.total_cost(),
                present.values().map(|entry| entry.1).sum::<usize>(),
                "step {step}: total cost drifted"
            );
            if cache.count_limit() != 0 {
                assert!(
                    cache.count() <= cache.count_limit(),
                    "step {step}: count over limit"
                );
            }
            if cache.total_cost_limit() != 0 {
                assert!(
                    cache.total_cost() <= cache.total_cost_limit(),
                    "step {step}: cost over limit"
                );
            }
        }
    }

    impl MissingTally {
        fn new_for_test() -> Self {
            Self::default()
        }
    }
}
