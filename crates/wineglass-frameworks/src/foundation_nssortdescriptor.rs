//! NSSortDescriptor semantics for the Foundation value types this layer
//! models (NSString, NSNumber/NSDecimalNumber digits, NSDate, and
//! NSDictionary/NSArray graphs of those).
//!
//! Covered call set (public documentation only):
//!   class:    +sortDescriptorWithKey:ascending:
//!             +sortDescriptorWithKey:ascending:selector:
//!   instance: -initWithKey:ascending:
//!             -initWithKey:ascending:selector:
//!             -key  -ascending  -selector
//!             -reversedSortDescriptor
//!             -compareObject:toObject:
//!   array:    -[NSArray sortedArrayUsingDescriptors:]
//!             -[NSMutableArray sortUsingDescriptors:]  (helper `sorted_array`)
//!
//! Ordering rules follow Foundation: `compareObject:toObject:` sends the
//! descriptor's selector to the first value with the second as the argument,
//! so a nil value (missing key) answers 0 and therefore compares equal to
//! everything, exactly as a message to nil does. `ascending == NO` reverses
//! each descriptor's result, and multiple descriptors are tried in order until
//! one is non-equal, which is how Foundation breaks ties.
//!
//! Paths that cannot be modelled honestly — comparator blocks, unmodelled
//! value classes, selector names outside the compared set — are refused (the
//! sort keeps the original order) and recorded in a ranked missing-API log.

use std::cmp::Ordering;

/// Selector names `NSSortDescriptor` documents for value comparison, plus the
/// localized variants. `compare:` is the default.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Compare {
    /// `compare:` — ordinal comparison by UTF-16 code unit.
    Ordinal,
    /// `caseInsensitiveCompare:` — case-folded ordinal comparison.
    Folded,
    /// `localizedCompare:` — locale collation; approximated by ordinal order
    /// because the host has no ICU, and reported once through the missing log.
    Localized,
    /// `localizedCaseInsensitiveCompare:` — approximated by folded ordinal.
    LocalizedFolded,
    /// `localizedStandardCompare:` — numeric-aware, case-insensitive order
    /// ("Level 2" before "Level 10"), as Finder-style UI listings expect.
    LocalizedStandard,
}

impl Compare {
    /// Canonical selector name, usable for `-selector`.
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Ordinal => "compare:",
            Self::Folded => "caseInsensitiveCompare:",
            Self::Localized => "localizedCompare:",
            Self::LocalizedFolded => "localizedCaseInsensitiveCompare:",
            Self::LocalizedStandard => "localizedStandardCompare:",
        }
    }

    /// Maps a selector name onto its comparison. `None` means the descriptor
    /// cannot be evaluated by this layer.
    pub(super) fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "compare:" => Self::Ordinal,
            "caseInsensitiveCompare:" => Self::Folded,
            "localizedCompare:" => Self::Localized,
            "localizedCaseInsensitiveCompare:" => Self::LocalizedFolded,
            "localizedStandardCompare:" => Self::LocalizedStandard,
            _ => return None,
        })
    }

    /// Whether this selector relies on locale collation the host approximates.
    pub(super) fn is_approximated(self) -> bool {
        matches!(self, Self::Localized | Self::LocalizedFolded)
    }

    fn compare_text(self, a: &str, b: &str) -> Ordering {
        match self {
            Self::Ordinal | Self::Localized => a.encode_utf16().cmp(b.encode_utf16()),
            Self::Folded | Self::LocalizedFolded => {
                fold(a).encode_utf16().cmp(fold(b).encode_utf16())
            }
            Self::LocalizedStandard => numeric_aware(&fold(a), &fold(b)),
        }
    }
}

/// Case folding used for the case-insensitive selectors. Foundation folds
/// through full Unicode case mapping; `char::to_lowercase` gives the same
/// result for the scripts this layer can see in practice.
fn fold(text: &str) -> String {
    text.chars().flat_map(char::to_lowercase).collect()
}

/// Numeric-aware comparison over already-folded text: a run of ASCII digits on
/// both sides compares by numeric value ("010" == "10"), everything else by
/// code point. Mirrors `localizedStandardCompare:`'s documented intent.
fn numeric_aware(a: &str, b: &str) -> Ordering {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        if a[i].is_ascii_digit() && b[j].is_ascii_digit() {
            let (si, sj) = (i, j);
            while i < a.len() && a[i].is_ascii_digit() {
                i += 1;
            }
            while j < b.len() && b[j].is_ascii_digit() {
                j += 1;
            }
            let da: String = a[si..i].iter().collect();
            let db: String = b[sj..j].iter().collect();
            let (da, db) = (da.trim_start_matches('0'), db.trim_start_matches('0'));
            let ord = da.len().cmp(&db.len()).then_with(|| da.cmp(db));
            if ord != Ordering::Equal {
                return ord;
            }
        } else {
            let ord = a[i].cmp(&b[j]);
            if ord != Ordering::Equal {
                return ord;
            }
            i += 1;
            j += 1;
        }
    }
    (a.len() - i).cmp(&(b.len() - j))
}

/// A value as it can appear in a sort: the modelled Foundation scalars.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum SortValue {
    /// nil — the key is absent, or the message receiver is nil.
    Nil,
    /// NSString contents.
    Text(String),
    /// NSNumber / numeric NSDecimalNumber value.
    Number(f64),
    /// NSDate as Unix seconds.
    Date(f64),
}

impl SortValue {
    /// `compareObject:toObject:` for one selector. A nil value answers 0 for
    /// every selector (Foundation messages nil), and values of different kinds
    /// are not comparable, so both cases report equality and leave the
    /// caller's stable order untouched.
    pub(super) fn compare(&self, other: &Self, selector: Compare) -> Ordering {
        match (self, other) {
            (Self::Nil, _) | (_, Self::Nil) => Ordering::Equal,
            (Self::Text(a), Self::Text(b)) => selector.compare_text(a, b),
            (Self::Number(a), Self::Number(b)) | (Self::Date(a), Self::Date(b)) => {
                a.partial_cmp(b).unwrap_or(Ordering::Equal)
            }
            _ => Ordering::Equal,
        }
    }
}

/// `Ordering` as the `NSComparisonResult` a guest expects.
fn ns_order(ord: Ordering) -> i64 {
    match ord {
        Ordering::Less => -1,
        Ordering::Equal => 0,
        Ordering::Greater => 1,
    }
}

/// One `NSSortDescriptor`. `compare == None` records a comparator this layer
/// cannot evaluate (a block, or an unrecognised selector); such a descriptor
/// refuses to produce an order instead of inventing one.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct SortDescriptor {
    pub(super) key: Option<String>,
    pub(super) ascending: bool,
    pub(super) compare: Option<Compare>,
}

impl SortDescriptor {
    /// Descriptor with the documented defaults: no key, ascending, `compare:`.
    pub(super) fn new(key: Option<String>, ascending: bool, compare: Option<Compare>) -> Self {
        Self {
            key,
            ascending,
            compare,
        }
    }

    /// `-reversedSortDescriptor`: same key and selector, opposite direction.
    pub(super) fn reversed(&self) -> Self {
        Self {
            key: self.key.clone(),
            ascending: !self.ascending,
            compare: self.compare,
        }
    }

    /// Ordering of two resolved values under this descriptor.
    pub(super) fn order(&self, a: &SortValue, b: &SortValue) -> Ordering {
        match self.compare {
            Some(selector) => {
                let ord = a.compare(b, selector);
                if self.ascending {
                    ord
                } else {
                    ord.reverse()
                }
            }
            None => Ordering::Equal,
        }
    }
}

/// Splits a key path into its KVC components. `"user.name"` sorts on the
/// nested dictionary key; a plain key stays a single component.
pub(super) fn key_path(key: &str) -> Vec<&str> {
    if key.is_empty() {
        return Vec::new();
    }
    key.split('.').collect()
}

/// Result of a descriptor sort: the permutation of `rows` in sorted order.
///
/// `rows[i][d]` is item `i`'s value for descriptor `d`, already resolved by
/// the caller. Equal items keep their input order (the sort is stable, so a
/// tie never reorders an array the guest built).
pub(super) fn sorted_order(descriptors: &[SortDescriptor], rows: &[Vec<SortValue>]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..rows.len()).collect();
    if descriptors.is_empty() || rows.iter().any(|row| row.len() != descriptors.len()) {
        return order;
    }
    order.sort_by(|&i, &j| {
        descriptors
            .iter()
            .enumerate()
            .map(|(d, descriptor)| descriptor.order(&rows[i][d], &rows[j][d]))
            .find(|ord| *ord != Ordering::Equal)
            .unwrap_or(Ordering::Equal)
    });
    order
}

// ---- adapter (crate-only) begin ----
use super::FrameworkState;
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use wineglass_runtime::stubs::{StubArgs, StubOutcome};
use wineglass_runtime::GuestMemory;

/// Instance selectors handled here; anything else falls through unchanged.
pub(super) const INSTANCE_SELECTORS: &[&str] = &[
    "initWithKey:ascending:",
    "initWithKey:ascending:selector:",
    "initWithKey:ascending:comparator:",
    "key",
    "ascending",
    "selector",
    "reversedSortDescriptor",
    "compareObject:toObject:",
];

/// Class selectors handled here.
pub(super) const CLASS_SELECTORS: &[&str] = &[
    "sortDescriptorWithKey:ascending:",
    "sortDescriptorWithKey:ascending:selector:",
    "sortDescriptorWithKey:ascending:comparator:",
];

/// Collection selectors this module can serve through `sorted_array`.
#[allow(dead_code)]
pub(super) const COLLECTION_SELECTORS: &[&str] =
    &["sortedArrayUsingDescriptors:", "sortUsingDescriptors:"];

/// Descriptor state, keyed by object id.
///
/// The registry lives here rather than in `FrameworkState` so the module stays
/// replaceable; every entry is created by a descriptor initializer that writes
/// the full state, and lookups are refused for objects that are not an
/// `NSSortDescriptor`, so a recycled object id can never read a stale entry.
static REGISTRY: OnceLock<Mutex<HashMap<u64, SortDescriptor>>> = OnceLock::new();

fn registry() -> std::sync::MutexGuard<'static, HashMap<u64, SortDescriptor>> {
    REGISTRY
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Drops every descriptor. Called when a fresh `FrameworkState` starts, so a
/// recycled object id from an earlier guest run can never be read as a live
/// descriptor.
pub(super) fn reset() {
    registry().clear();
}

fn store(object: u64, descriptor: SortDescriptor) {
    registry().insert(object, descriptor);
}

fn load(object: u64) -> Option<SortDescriptor> {
    registry().get(&object).cloned()
}

/// Unsupported-path accounting. Each distinct (API, reason) pair counts its
/// hits; the first hit logs one line carrying its current rank, and
/// `missing_summary` renders the ranked list for the app's missing-API
/// summary.
fn missing_slot() -> &'static Mutex<Vec<((String, String), u64)>> {
    static SLOTS: OnceLock<Mutex<Vec<((String, String), u64)>>> = OnceLock::new();
    SLOTS.get_or_init(|| Mutex::new(Vec::new()))
}

fn note_missing(api: &str, reason: &str) {
    let mut slots = missing_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let slot = slots.iter().position(|((a, r), _)| a == api && r == reason);
    let index = match slot {
        Some(index) => {
            slots[index].1 += 1;
            index
        }
        None => {
            slots.push(((api.to_string(), reason.to_string()), 1));
            slots.len() - 1
        }
    };
    if slots[index].1 != 1 {
        return;
    }
    let calls = slots[index].1;
    let rank = slots.iter().filter(|(_, other)| *other > calls).count() + 1;
    let total = slots.len();
    eprintln!(
        "[wineglass:missing-api] rank={rank}/{total} calls={calls} api={api} reason={reason}"
    );
}

/// Ranked missing-API lines, highest call count first. The runtime appends
/// this to the existing missing-API summary.
#[allow(dead_code)]
pub(super) fn missing_summary(top: usize) -> String {
    let slots = missing_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut ranked: Vec<_> = slots.iter().collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let mut out = format!(
        "NSSortDescriptor unsupported paths: {} distinct\n",
        ranked.len()
    );
    for (i, ((api, reason), calls)) in ranked.iter().take(top).enumerate() {
        out.push_str(&format!("#{} calls={} {api} ({reason})\n", i + 1, calls));
    }
    out
}

/// Reads a descriptor key argument. A nil key means "sort the objects
/// themselves", which Foundation spells as a nil key rather than `@""`.
fn key_arg(g: &FrameworkState, value: u64, mem: &GuestMemory) -> Option<String> {
    if value == 0 {
        return None;
    }
    let text = g.resolve_string_arg(value, mem);
    (!text.is_empty()).then_some(text)
}

/// The scalar value an object contributes to a comparison.
fn object_value(g: &FrameworkState, object: u64) -> SortValue {
    if object == 0 {
        return SortValue::Nil;
    }
    if let Some(text) = g.get_string(object) {
        return SortValue::Text(text.to_string());
    }
    if let Some(seconds) = g.dates.get(&object) {
        return SortValue::Date(*seconds);
    }
    if let Some(digits) = g.decimals.get(&object) {
        if let Ok(value) = digits.parse::<f64>() {
            return SortValue::Number(value);
        }
    }
    // A modelled container or an object type with no scalar value (UIImage,
    // NSData, ...) cannot be ordered; Foundation would raise instead.
    if g.dictionaries.contains_key(&object) || g.arrays.contains_key(&object) {
        note_missing(
            "-[NSSortDescriptor compareObject:toObject:]",
            "container value has no order",
        );
    } else {
        let class = g
            .objc
            .object_class(object)
            .unwrap_or("<unknown>")
            .to_string();
        note_missing(
            "-[NSSortDescriptor compareObject:toObject:]",
            &format!("value class {class} not modelled"),
        );
    }
    SortValue::Nil
}

/// `-valueForKey:` over the modelled object graph: dictionary keys, then
/// nested key paths through those dictionaries.
fn value_for(g: &FrameworkState, object: u64, key: Option<&str>) -> SortValue {
    let Some(key) = key else {
        return object_value(g, object);
    };
    let path = key_path(key);
    if path.is_empty() {
        return object_value(g, object);
    }
    if path.len() == 1 && path[0] == "self" {
        // KVC's documented passthrough.
        return object_value(g, object);
    }
    let mut current = object;
    for component in path {
        let Some(pairs) = g.dictionaries.get(&current) else {
            note_missing(
                "-[NSSortDescriptor compareObject:toObject:]",
                "key path needs an NSDictionary value",
            );
            return SortValue::Nil;
        };
        let value = pairs
            .iter()
            .find(|(k, _)| g.get_string(*k) == Some(component))
            .map(|(_, v)| *v);
        match value {
            Some(next) => current = next,
            None => return SortValue::Nil,
        }
    }
    object_value(g, current)
}

/// Unity of the checked selectors: is this receiver an `NSSortDescriptor`?
fn is_descriptor(g: &FrameworkState, object: u64) -> bool {
    g.objc.object_class(object) == Some("NSSortDescriptor")
}

/// `+[NSSortDescriptor sortDescriptorWithKey:ascending:...]`.
pub(super) fn class_message(
    g: &mut FrameworkState,
    class: &str,
    name: &str,
    a: &StubArgs,
    mem: &GuestMemory,
) -> Option<StubOutcome> {
    if class != "NSSortDescriptor" {
        return None;
    }
    let (key, ascending, compare) = match name {
        "sortDescriptorWithKey:ascending:" => (
            key_arg(g, a.args[2], mem),
            a.args[3] != 0,
            Some(Compare::Ordinal),
        ),
        "sortDescriptorWithKey:ascending:selector:" => {
            let selector = g
                .objc
                .selector_name(a.args[4])
                .map(str::to_owned)
                .unwrap_or_default();
            let compare = Compare::from_name(&selector);
            if compare.is_none() {
                note_missing(
                    "+[NSSortDescriptor sortDescriptorWithKey:ascending:selector:]",
                    &format!("selector {selector:?} not comparable"),
                );
            }
            (key_arg(g, a.args[2], mem), a.args[3] != 0, compare)
        }
        "sortDescriptorWithKey:ascending:comparator:" => {
            note_missing(
                "+[NSSortDescriptor sortDescriptorWithKey:ascending:comparator:]",
                "comparator block cannot be invoked",
            );
            return Some(StubOutcome::Return(0));
        }
        _ => return None,
    };
    if let Some(compare) = compare {
        if compare.is_approximated() {
            note_missing(
                "+[NSSortDescriptor sortDescriptorWithKey:ascending:selector:]",
                "locale collation approximated by ordinal order",
            );
        }
    }
    let id = g.objc.alloc_object("NSSortDescriptor");
    store(id, SortDescriptor::new(key, ascending, compare));
    Some(StubOutcome::Return(id))
}

/// Instance selectors on a live `NSSortDescriptor`.
pub(super) fn instance_message(
    g: &mut FrameworkState,
    object: u64,
    name: &str,
    a: &StubArgs,
    mem: &GuestMemory,
) -> Option<StubOutcome> {
    if !INSTANCE_SELECTORS.contains(&name) || !is_descriptor(g, object) {
        return None;
    }
    match name {
        "initWithKey:ascending:" => {
            let key = key_arg(g, a.args[2], mem);
            store(
                object,
                SortDescriptor::new(key, a.args[3] != 0, Some(Compare::Ordinal)),
            );
            Some(StubOutcome::Return(object))
        }
        "initWithKey:ascending:selector:" => {
            let selector = g
                .objc
                .selector_name(a.args[4])
                .map(str::to_owned)
                .unwrap_or_default();
            let compare = Compare::from_name(&selector);
            if compare.is_none() {
                note_missing(
                    "-[NSSortDescriptor initWithKey:ascending:selector:]",
                    &format!("selector {selector:?} not comparable"),
                );
            }
            if let Some(compare) = compare {
                if compare.is_approximated() {
                    note_missing(
                        "-[NSSortDescriptor initWithKey:ascending:selector:]",
                        "locale collation approximated by ordinal order",
                    );
                }
            }
            let key = key_arg(g, a.args[2], mem);
            store(object, SortDescriptor::new(key, a.args[3] != 0, compare));
            Some(StubOutcome::Return(object))
        }
        "initWithKey:ascending:comparator:" => {
            note_missing(
                "-[NSSortDescriptor initWithKey:ascending:comparator:]",
                "comparator block cannot be invoked",
            );
            let key = key_arg(g, a.args[2], mem);
            store(object, SortDescriptor::new(key, a.args[3] != 0, None));
            Some(StubOutcome::Return(object))
        }
        "key" => {
            let key = load(object).and_then(|d| d.key);
            Some(StubOutcome::Return(key.map_or(0, |key| g.ns_string(key))))
        }
        "ascending" => {
            let ascending = load(object).is_some_and(|d| d.ascending);
            Some(StubOutcome::Return(u64::from(ascending)))
        }
        "selector" => {
            let selector = load(object).and_then(|d| d.compare).map(Compare::name);
            Some(StubOutcome::Return(
                selector.map_or(0, |name| g.objc.intern_selector(name)),
            ))
        }
        "reversedSortDescriptor" => {
            let Some(descriptor) = load(object) else {
                return Some(StubOutcome::Return(0));
            };
            let id = g.objc.alloc_object("NSSortDescriptor");
            store(id, descriptor.reversed());
            Some(StubOutcome::Return(id))
        }
        "compareObject:toObject:" => {
            let Some(descriptor) = load(object) else {
                return Some(StubOutcome::Return(0));
            };
            if descriptor.compare.is_none() {
                note_missing(
                    "-[NSSortDescriptor compareObject:toObject:]",
                    "descriptor has no comparable selector",
                );
                return Some(StubOutcome::Return(0));
            }
            let key = descriptor.key.as_deref();
            let left = value_for(g, a.args[2], key);
            let right = value_for(g, a.args[3], key);
            let ord = ns_order(descriptor.order(&left, &right));
            Some(StubOutcome::Return(ord as u64))
        }
        _ => None,
    }
}

/// Sorting for `-[NSArray sortedArrayUsingDescriptors:]` and
/// `-[NSMutableArray sortUsingDescriptors:]`.
///
/// Returns `None` when a descriptor cannot be evaluated (unknown descriptor
/// object or comparator block), so the caller can keep the array's existing
/// order and log the refusal rather than present an invented ordering.
pub(super) fn sorted_array(
    g: &FrameworkState,
    elements: &[u64],
    descriptors: &[u64],
) -> Option<Vec<u64>> {
    let mut parsed = Vec::with_capacity(descriptors.len());
    for id in descriptors {
        let descriptor = if is_descriptor(g, *id) {
            load(*id)
        } else {
            None
        };
        let Some(descriptor) = descriptor else {
            note_missing(
                "-[NSArray sortedArrayUsingDescriptors:]",
                "descriptor object is not a modelled NSSortDescriptor; order left unchanged",
            );
            return None;
        };
        if descriptor.compare.is_none() {
            note_missing(
                "-[NSArray sortedArrayUsingDescriptors:]",
                "descriptor has no comparable selector; order left unchanged",
            );
            return None;
        }
        parsed.push(descriptor);
    }
    if parsed.is_empty() {
        return Some(elements.to_vec());
    }
    let rows: Vec<Vec<SortValue>> = elements
        .iter()
        .map(|element| {
            parsed
                .iter()
                .map(|descriptor| value_for(g, *element, descriptor.key.as_deref()))
                .collect()
        })
        .collect();
    let order = sorted_order(&parsed, &rows);
    Some(order.into_iter().map(|i| elements[i]).collect())
}

// ---- adapter (crate-only) end ----

#[cfg(test)]
mod tests {
    use super::*;

    fn descriptor(key: Option<&str>, ascending: bool, compare: Compare) -> SortDescriptor {
        SortDescriptor::new(key.map(str::to_owned), ascending, Some(compare))
    }

    fn text(value: &str) -> SortValue {
        SortValue::Text(value.to_string())
    }

    #[test]
    fn ordinal_compare_orders_by_utf16_units() {
        let a = text("Zebra");
        let b = text("apple");
        assert_eq!(a.compare(&b, Compare::Ordinal), Ordering::Less);
        // Uppercase sorts before lowercase in UTF-16 order.
        assert_eq!(
            text("A").compare(&text("a"), Compare::Ordinal),
            Ordering::Less
        );
        // An astral character is a surrogate pair (D83D DE00), so it sorts
        // below a BMP character in the U+E000..U+FFFF range.
        assert_eq!(
            text("😀").compare(&text("\u{ffff}"), Compare::Ordinal),
            Ordering::Less
        );
        assert_eq!(
            text("same").compare(&text("same"), Compare::Ordinal),
            Ordering::Equal
        );
    }

    #[test]
    fn case_insensitive_compare_folds_case() {
        assert_eq!(
            text("Zebra").compare(&text("apple"), Compare::Folded),
            Ordering::Greater
        );
        assert_eq!(
            text("ABC").compare(&text("abc"), Compare::Folded),
            Ordering::Equal
        );
    }

    #[test]
    fn localized_standard_compare_is_numeric_aware() {
        let two = text("Level 2");
        let ten = text("Level 10");
        assert_eq!(
            two.compare(&ten, Compare::LocalizedStandard),
            Ordering::Less
        );
        assert_eq!(
            ten.compare(&two, Compare::LocalizedStandard),
            Ordering::Greater
        );
        // Leading zeros never change the value.
        assert_eq!(
            text("file 007").compare(&text("file 7"), Compare::LocalizedStandard),
            Ordering::Equal
        );
        // Purely numeric tails compare as numbers, not strings.
        assert_eq!(
            text("9").compare(&text("10"), Compare::LocalizedStandard),
            Ordering::Less
        );
    }

    #[test]
    fn localized_selectors_are_flagged_as_approximations() {
        assert!(Compare::Localized.is_approximated());
        assert!(Compare::LocalizedFolded.is_approximated());
        assert!(!Compare::Ordinal.is_approximated());
        assert!(!Compare::LocalizedStandard.is_approximated());
    }

    #[test]
    fn selector_names_round_trip_and_unknown_names_are_refused() {
        for compare in [
            Compare::Ordinal,
            Compare::Folded,
            Compare::Localized,
            Compare::LocalizedFolded,
            Compare::LocalizedStandard,
        ] {
            assert_eq!(Compare::from_name(compare.name()), Some(compare));
        }
        assert_eq!(Compare::from_name("compare:options:"), None);
        assert_eq!(Compare::from_name(""), None);
    }

    #[test]
    fn numbers_and_dates_compare_numerically() {
        assert_eq!(
            SortValue::Number(2.0).compare(&SortValue::Number(10.0), Compare::Ordinal),
            Ordering::Less
        );
        assert_eq!(
            SortValue::Date(1_700_000_000.0)
                .compare(&SortValue::Date(1_600_000_000.0), Compare::Ordinal),
            Ordering::Greater
        );
        // Mixed kinds have no order and must not reorder.
        assert_eq!(
            SortValue::Number(1.0).compare(&text("1"), Compare::Ordinal),
            Ordering::Equal
        );
    }

    #[test]
    fn nil_values_compare_equal_like_a_message_to_nil() {
        for selector in [
            Compare::Ordinal,
            Compare::Folded,
            Compare::LocalizedStandard,
        ] {
            assert_eq!(
                SortValue::Nil.compare(&text("x"), selector),
                Ordering::Equal
            );
            assert_eq!(
                text("x").compare(&SortValue::Nil, selector),
                Ordering::Equal
            );
            assert_eq!(
                SortValue::Nil.compare(&SortValue::Nil, selector),
                Ordering::Equal
            );
        }
    }

    #[test]
    fn descending_reverses_only_non_equal_results() {
        let asc = descriptor(Some("name"), true, Compare::Ordinal);
        let desc = descriptor(Some("name"), false, Compare::Ordinal);
        assert_eq!(asc.order(&text("a"), &text("b")), Ordering::Less);
        assert_eq!(desc.order(&text("a"), &text("b")), Ordering::Greater);
        assert_eq!(desc.order(&text("a"), &text("a")), Ordering::Equal);
        assert_eq!(desc.order(&SortValue::Nil, &text("a")), Ordering::Equal);
    }

    #[test]
    fn reversed_sort_descriptor_flips_direction_and_keeps_key() {
        let original = descriptor(Some("score"), true, Compare::Folded);
        let reversed = original.reversed();
        assert!(!reversed.ascending);
        assert_eq!(reversed.key.as_deref(), Some("score"));
        assert_eq!(reversed.compare, Some(Compare::Folded));
        assert!(reversed.reversed().ascending);
    }

    #[test]
    fn key_paths_split_on_dots_and_never_on_an_empty_key() {
        assert_eq!(key_path("name"), vec!["name"]);
        assert_eq!(key_path("user.score"), vec!["user", "score"]);
        assert_eq!(key_path("a.b.c"), vec!["a", "b", "c"]);
        assert!(key_path("").is_empty());
    }

    #[test]
    fn multi_descriptor_sort_breaks_ties_in_declared_order() {
        let by_group = descriptor(Some("group"), true, Compare::Ordinal);
        let by_name = descriptor(Some("name"), false, Compare::Ordinal);
        let descriptors = [by_group, by_name];
        let rows = vec![
            vec![text("b"), text("ann")],
            vec![text("a"), text("bob")],
            vec![text("b"), text("zoe")],
            vec![text("a"), text("amy")],
        ];
        // group ascending, then name descending within a group.
        assert_eq!(sorted_order(&descriptors, &rows), vec![1, 3, 2, 0]);
    }

    #[test]
    fn sort_is_stable_for_fully_equal_rows() {
        let only = descriptor(None, true, Compare::Ordinal);
        let rows = vec![vec![text("x")], vec![text("x")], vec![text("x")]];
        assert_eq!(
            sorted_order(std::slice::from_ref(&only), &rows),
            vec![0, 1, 2]
        );
    }

    #[test]
    fn missing_key_values_leave_the_order_unchanged() {
        let by_name = descriptor(Some("name"), true, Compare::Ordinal);
        let rows = vec![
            vec![SortValue::Nil],
            vec![SortValue::Nil],
            vec![SortValue::Nil],
        ];
        // Absent keys compare equal, so nothing moves.
        assert_eq!(
            sorted_order(std::slice::from_ref(&by_name), &rows),
            vec![0, 1, 2]
        );
    }

    #[test]
    fn unsupported_comparator_makes_every_comparison_equal() {
        let blocked = SortDescriptor::new(Some("name".to_string()), true, None);
        assert_eq!(blocked.order(&text("a"), &text("b")), Ordering::Equal);
        let rows = vec![vec![text("b")], vec![text("a")]];
        assert_eq!(
            sorted_order(std::slice::from_ref(&blocked), &rows),
            vec![0, 1]
        );
    }

    /// Deterministic xorshift so the property tests are reproducible.
    fn next_rand(seed: &mut u64) -> u64 {
        let mut x = *seed;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        *seed = x;
        x
    }

    fn sample_strings(count: usize) -> Vec<String> {
        const ALPHABET: [char; 11] = ['a', 'b', 'A', 'B', '0', '1', '9', ' ', '.', '-', '_'];
        let mut seed = 0x2545_f491_4f6c_dd1d;
        let mut out = Vec::with_capacity(count);
        for _ in 0..count {
            let len = (next_rand(&mut seed) % 6) as usize;
            let mut text = String::new();
            for _ in 0..len {
                let index = (next_rand(&mut seed) % ALPHABET.len() as u64) as usize;
                text.push(ALPHABET[index]);
            }
            out.push(text);
        }
        out
    }

    const ALL_SELECTORS: [Compare; 5] = [
        Compare::Ordinal,
        Compare::Folded,
        Compare::Localized,
        Compare::LocalizedFolded,
        Compare::LocalizedStandard,
    ];

    #[test]
    fn every_selector_is_reflexive_and_antisymmetric() {
        let strings = sample_strings(90);
        for selector in ALL_SELECTORS {
            for a in &strings {
                assert_eq!(
                    text(a).compare(&text(a), selector),
                    Ordering::Equal,
                    "{selector:?} {a:?}"
                );
            }
            for a in &strings {
                for b in &strings {
                    assert_eq!(
                        text(a).compare(&text(b), selector),
                        text(b).compare(&text(a), selector).reverse(),
                        "{selector:?} {a:?} {b:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn every_selector_is_transitive() {
        let strings = sample_strings(40);
        let mut seed = 0x9e37_79b9_7f4a_7c15;
        for selector in ALL_SELECTORS {
            for _ in 0..20_000 {
                let pick = |seed: &mut u64| {
                    let index = (next_rand(seed) % strings.len() as u64) as usize;
                    strings[index].as_str()
                };
                let (a, b, c) = (pick(&mut seed), pick(&mut seed), pick(&mut seed));
                let ab = text(a).compare(&text(b), selector);
                let bc = text(b).compare(&text(c), selector);
                let ac = text(a).compare(&text(c), selector);
                if ab != Ordering::Greater && bc != Ordering::Greater {
                    assert_ne!(ac, Ordering::Greater, "{selector:?} {a:?} {b:?} {c:?}");
                }
                if ab != Ordering::Less && bc != Ordering::Less {
                    assert_ne!(ac, Ordering::Less, "{selector:?} {a:?} {b:?} {c:?}");
                }
            }
        }
    }

    #[test]
    fn sorted_output_agrees_with_the_pairwise_comparator() {
        let strings = sample_strings(120);
        for selector in ALL_SELECTORS {
            let only = descriptor(None, true, selector);
            let rows: Vec<Vec<SortValue>> = strings.iter().map(|s| vec![text(s)]).collect();
            let order = sorted_order(std::slice::from_ref(&only), &rows);
            assert_eq!(order.len(), rows.len());
            for pair in order.windows(2) {
                let (left, right) = (&rows[pair[0]][0], &rows[pair[1]][0]);
                assert_ne!(
                    left.compare(right, selector),
                    Ordering::Greater,
                    "{selector:?} {left:?} {right:?}"
                );
            }
        }
    }

    #[test]
    fn rows_that_do_not_match_the_descriptor_count_are_left_alone() {
        let one = descriptor(None, true, Compare::Ordinal);
        let rows = vec![vec![text("b"), text("a")], vec![text("a"), text("b")]];
        assert_eq!(sorted_order(std::slice::from_ref(&one), &rows), vec![0, 1]);
    }
}
