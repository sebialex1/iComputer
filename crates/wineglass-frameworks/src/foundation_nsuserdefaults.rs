//! `NSUserDefaults`: documented Foundation defaults semantics.
//!
//! The behaviour modelled here follows Apple's documentation:
//!
//! * A defaults search walks the domains in search-list order and "if multiple
//!   domains contain the same preference, the value is taken from the domain
//!   nearest the beginning of the search list" (`NSArgumentDomain`,
//!   application, `NSGlobalDomain`, `NSRegistrationDomain`). Only the
//!   argument, application and registration domains can exist in this runtime:
//!   the guest launch arguments and the system global domain are not visible to
//!   the emulator, so those two are simply absent from the search list.
//! * `registerDefaults:` "adds the contents of dictionary to the registration
//!   domain"; the registration domain is volatile, so it is never persisted and
//!   a later `setObject:forKey:` in the application domain still wins.
//! * Typed getters coerce, they do not cast: `boolForKey:` "coerces the numbers
//!   `1` and `1.0`, and the strings "true", "YES", and "1" to the value
//!   `true`", `integerForKey:`/`floatForKey:`/`doubleForKey:` follow the
//!   `NSString` prefix parsers, and every getter returns `0`/`false`/`nil` when
//!   the key is absent. Object getters are type-strict: `stringForKey:` returns
//!   nil unless the value is an `NSString`, `arrayForKey:` unless it is an
//!   `NSArray`, and `stringArrayForKey:` only when every element is a string.
//! * `dictionaryRepresentation` returns "a dictionary with the union of all
//!   key-value pairs found from all domains", earliest domain winning.
//!
//! Nothing here knows about any particular app. Values are held in a plist-like
//! model, so a defaults tree can round-trip through the private on-disk encoding
//! implemented below. That encoding is this runtime's own (documented below),
//! not Apple's binary plist: the goal is that an app's defaults survive an app
//! restart, and no compatibility with an Apple-written file is claimed.
//!
//! Paths this model cannot honour (per-domain and volatile-domain APIs, suite
//! domains, and any selector not in [`SELECTORS`]) are answered with the safe
//! default and recorded in a ranked missing-API tally, one ranked line per
//! distinct selector.
#![allow(dead_code)]

/// Longest accepted key, in bytes. Keys are guest-supplied strings.
pub const MAX_KEY: usize = 1024;
/// Longest accepted string value, in bytes.
pub const MAX_STRING: usize = 1 << 20;
/// Largest accepted data value, in bytes.
pub const MAX_DATA: usize = 16 << 20;
/// Most elements accepted in one array or dictionary.
pub const MAX_ITEMS: usize = 1 << 16;
/// Deepest accepted array/dictionary nesting.
pub const MAX_DEPTH: u32 = 16;
/// Largest accepted encoded defaults payload, in bytes.
pub const MAX_ENCODED: usize = 32 << 20;

/// A property-list value as the guest observes it.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    String(String),
    Integer(i64),
    Real(f64),
    Bool(bool),
    Data(Vec<u8>),
    /// Seconds since the reference date, the same representation the runtime
    /// uses for `NSDate`.
    Date(f64),
    /// An `NSURL`, kept apart from `String` so `stringForKey:` reports nil for
    /// it exactly as Foundation does.
    Url(String),
    Array(Vec<Value>),
    Dictionary(Vec<(String, Value)>),
}

impl Value {
    fn encoded_len(&self) -> usize {
        match self {
            Self::String(s) | Self::Url(s) => s.len() + 5,
            Self::Integer(_) => 9,
            Self::Real(_) | Self::Date(_) => 9,
            Self::Bool(_) => 2,
            Self::Data(d) => d.len() + 5,
            Self::Array(items) => items.iter().map(Self::encoded_len).sum::<usize>() + 5,
            Self::Dictionary(pairs) => {
                pairs
                    .iter()
                    .map(|(k, v)| k.len() + v.encoded_len() + 9)
                    .sum::<usize>()
                    + 5
            }
        }
    }
}

// ---- NSString numeric parsers --------------------------------------------
// These are the documented `intValue`/`doubleValue`/`boolValue` prefix
// parsers, which is what the scalar defaults getters are defined to use.

fn skip_whitespace(text: &str) -> &str {
    text.trim_start_matches(|c: char| c.is_ascii_whitespace())
}

/// `NSString` `intValue`: skip leading whitespace, take an optional sign, then
/// decimal digits up to the first non-digit. Saturates instead of wrapping, and
/// returns 0 when no digits follow.
pub fn int_value(text: &str) -> i64 {
    let mut chars = skip_whitespace(text).chars();
    let mut negative = false;
    let mut any = false;
    let mut magnitude: i64 = 0;
    let mut rest = chars.clone();
    if let Some(first) = chars.next() {
        match first {
            '-' => {
                negative = true;
                rest.next();
            }
            '+' => {
                rest.next();
            }
            _ => {}
        }
        for c in rest {
            let Some(digit) = c.to_digit(10) else { break };
            any = true;
            magnitude = magnitude
                .saturating_mul(10)
                .saturating_add(i64::from(digit));
        }
    }
    if !any {
        return 0;
    }
    if negative {
        -magnitude
    } else {
        magnitude
    }
}

/// `NSString` `doubleValue`: skip leading whitespace and parse the longest
/// decimal prefix (`[+-]digits[.digits][e[+-]digits]`). Returns 0.0 when no
/// decimal digits are present.
pub fn double_value(text: &str) -> f64 {
    let text = skip_whitespace(text);
    let bytes = text.as_bytes();
    let mut i = 0;
    if i < bytes.len() && (bytes[i] == b'+' || bytes[i] == b'-') {
        i += 1;
    }
    let mut digits = false;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
        digits = true;
    }
    if i < bytes.len() && bytes[i] == b'.' {
        let mut j = i + 1;
        while j < bytes.len() && bytes[j].is_ascii_digit() {
            j += 1;
            digits = true;
        }
        if digits {
            i = j;
        }
    }
    if !digits {
        return 0.0;
    }
    if i < bytes.len() && (bytes[i] | 0x20) == b'e' {
        let mut j = i + 1;
        if j < bytes.len() && (bytes[j] == b'+' || bytes[j] == b'-') {
            j += 1;
        }
        let digits_start = j;
        while j < bytes.len() && bytes[j].is_ascii_digit() {
            j += 1;
        }
        if j > digits_start {
            i = j;
        }
    }
    text.get(..i)
        .and_then(|prefix| prefix.parse::<f64>().ok())
        .unwrap_or(0.0)
}

/// `NSString` `boolValue`: true when the text begins with `Y`, `y`, `T`, `t`,
/// or the decimal text of a non-zero digit, after skipping whitespace and any
/// run of sign plus zeroes. Anything else is false.
pub fn bool_value(text: &str) -> bool {
    let text = skip_whitespace(text);
    let mut chars = text.chars();
    match chars.next() {
        Some('Y' | 'y' | 'T' | 't') => true,
        Some(c) if c.is_ascii_digit() => c != '0',
        Some('+' | '-') => {
            for c in chars {
                match c {
                    '0' => continue,
                    d if d.is_ascii_digit() => return d != '0',
                    _ => return false,
                }
            }
            false
        }
        _ => false,
    }
}

// ---- Domains --------------------------------------------------------------

/// One ordered set of defaults entries. Insertion keeps the original position
/// of a replaced key so `dictionaryRepresentation` is stable across writes.
#[derive(Debug, Clone, Default)]
pub struct Domain {
    entries: Vec<(String, Value)>,
}

impl Domain {
    pub fn get(&self, key: &str) -> Option<&Value> {
        self.entries.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }

    /// Store `value` under `key`, replacing any previous value in place.
    /// Returns false (and stores nothing) when the key or value exceeds the
    /// documented caps.
    pub fn set(&mut self, key: &str, value: Value) -> bool {
        if key.is_empty() || key.len() > MAX_KEY || value.encoded_len() > MAX_ENCODED {
            return false;
        }
        if let Some(slot) = self.entries.iter_mut().find(|(k, _)| k == key) {
            slot.1 = value;
        } else {
            self.entries.push((key.to_owned(), value));
        }
        true
    }

    pub fn remove(&mut self, key: &str) -> bool {
        match self.entries.iter().position(|(k, _)| k == key) {
            Some(index) => {
                self.entries.remove(index);
                true
            }
            None => false,
        }
    }

    /// `registerDefaults:` semantics: add every entry, replacing same-key
    /// values already registered.
    pub fn merge(&mut self, other: &[(String, Value)]) {
        for (key, value) in other {
            self.set(key, value.clone());
        }
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn iter(&self) -> impl Iterator<Item = &(String, Value)> {
        self.entries.iter()
    }
}

// ---- Defaults -------------------------------------------------------------

/// `NSUserDefaults` standard-set state.
#[derive(Debug, Clone, Default)]
pub struct Defaults {
    /// Highest-priority volatile domain. Empty in this runtime: the guest
    /// command line is not exposed to the emulator.
    argument: Domain,
    /// The persistent application domain, the only domain written to disk.
    application: Domain,
    /// Lowest-priority volatile domain, filled by `registerDefaults:`.
    registration: Domain,
    /// The application domain differs from what is on disk.
    dirty: bool,
}

impl Defaults {
    pub fn new() -> Self {
        Self::default()
    }

    /// Search the domains in documented order.
    pub fn object(&self, key: &str) -> Option<&Value> {
        self.argument
            .get(key)
            .or_else(|| self.application.get(key))
            .or_else(|| self.registration.get(key))
    }

    /// `setObject:forKey:` into the application domain.
    pub fn set(&mut self, key: &str, value: Value) -> bool {
        if self.application.set(key, value) {
            self.dirty = true;
            true
        } else {
            false
        }
    }

    /// `removeObjectForKey:`: drops the application-domain value. A registered
    /// default for the same key becomes visible again, as on iOS.
    pub fn remove(&mut self, key: &str) -> bool {
        if self.application.remove(key) {
            self.dirty = true;
            true
        } else {
            false
        }
    }

    /// `registerDefaults:`: merge into the registration domain.
    pub fn register(&mut self, entries: &[(String, Value)]) {
        self.registration.merge(entries);
    }

    pub fn string(&self, key: &str) -> Option<&str> {
        match self.object(key)? {
            Value::String(text) => Some(text),
            _ => None,
        }
    }

    pub fn array(&self, key: &str) -> Option<&[Value]> {
        match self.object(key)? {
            Value::Array(items) => Some(items),
            _ => None,
        }
    }

    pub fn dictionary(&self, key: &str) -> Option<&[(String, Value)]> {
        match self.object(key)? {
            Value::Dictionary(pairs) => Some(pairs),
            _ => None,
        }
    }

    pub fn data(&self, key: &str) -> Option<&[u8]> {
        match self.object(key)? {
            Value::Data(bytes) => Some(bytes),
            _ => None,
        }
    }

    /// `stringArrayForKey:`: nil unless the value is an array whose every
    /// element is an `NSString`.
    pub fn string_array(&self, key: &str) -> Option<Vec<&str>> {
        let items = self.array(key)?;
        let mut out = Vec::with_capacity(items.len());
        for item in items {
            match item {
                Value::String(text) => out.push(text.as_str()),
                _ => return None,
            }
        }
        Some(out)
    }

    pub fn url(&self, key: &str) -> Option<&str> {
        match self.object(key)? {
            Value::Url(text) => Some(text),
            _ => None,
        }
    }

    /// `integerForKey:` with the documented coercions.
    pub fn integer(&self, key: &str) -> i64 {
        match self.object(key) {
            Some(Value::Integer(v)) => *v,
            Some(Value::Real(v)) => *v as i64,
            Some(Value::Bool(v)) => i64::from(*v),
            Some(Value::String(text)) => int_value(text),
            _ => 0,
        }
    }

    /// `boolForKey:` with the documented coercions.
    pub fn boolean(&self, key: &str) -> bool {
        match self.object(key) {
            Some(Value::Bool(v)) => *v,
            Some(Value::Integer(v)) => *v != 0,
            Some(Value::Real(v)) => *v != 0.0,
            Some(Value::String(text)) => bool_value(text),
            _ => false,
        }
    }

    /// `doubleForKey:` with the documented coercions.
    pub fn double(&self, key: &str) -> f64 {
        match self.object(key) {
            Some(Value::Real(v)) => *v,
            Some(Value::Integer(v)) => *v as f64,
            Some(Value::Bool(v)) => f64::from(u8::from(*v)),
            Some(Value::String(text)) => double_value(text),
            _ => 0.0,
        }
    }

    /// `floatForKey:`: the same coercion narrowed to `f32`.
    pub fn float(&self, key: &str) -> f32 {
        self.double(key) as f32
    }

    /// `dictionaryRepresentation`: the union of every domain, earliest domain
    /// winning for a duplicated key.
    pub fn dictionary_representation(&self) -> Vec<(String, Value)> {
        let mut out: Vec<(String, Value)> = Vec::new();
        for (key, value) in self
            .argument
            .iter()
            .chain(self.application.iter())
            .chain(self.registration.iter())
        {
            if !out.iter().any(|(existing, _)| existing == key) {
                out.push((key.clone(), value.clone()));
            }
        }
        out
    }

    pub fn needs_write(&self) -> bool {
        self.dirty
    }

    /// `synchronize`: mark the application domain clean. The caller performs
    /// the actual write; this returns whether there was anything to write.
    pub fn synchronize(&mut self) -> bool {
        let pending = self.dirty;
        self.dirty = false;
        pending
    }

    /// Replace the application domain with `entries` (used when restoring the
    /// on-disk defaults at first use) unless the guest already wrote to it.
    pub fn restore(&mut self, entries: Vec<(String, Value)>) -> bool {
        if self.dirty || !self.application.is_empty() {
            return false;
        }
        self.application = Domain { entries };
        true
    }

    /// The application domain, the only part of the defaults that persists.
    pub fn persistent_entries(&self) -> impl Iterator<Item = &(String, Value)> {
        self.application.iter()
    }
}

// ---- Persistence ----------------------------------------------------------
// Private encoding: "WGUD" + u8 version, then a u32 entry count, then for each
// entry a u32 key length, the key bytes, and one encoded value. Values are
// self-describing tags. The format is this runtime's own; it exists so defaults
// survive an app restart, and no compatibility with Apple's binary plist is
// claimed or required.

const MAGIC: &[u8; 4] = b"WGUD";
const VERSION: u8 = 1;

const TAG_STRING: u8 = 1;
const TAG_INTEGER: u8 = 2;
const TAG_REAL: u8 = 3;
const TAG_BOOL: u8 = 4;
const TAG_DATA: u8 = 5;
const TAG_DATE: u8 = 6;
const TAG_URL: u8 = 7;
const TAG_ARRAY: u8 = 8;
const TAG_DICTIONARY: u8 = 9;

fn put_u32(out: &mut Vec<u8>, value: usize) {
    out.extend_from_slice(&(value as u32).to_le_bytes());
}

fn encode_value(out: &mut Vec<u8>, value: &Value) {
    match value {
        Value::String(text) => {
            out.push(TAG_STRING);
            put_u32(out, text.len());
            out.extend_from_slice(text.as_bytes());
        }
        Value::Integer(v) => {
            out.push(TAG_INTEGER);
            out.extend_from_slice(&v.to_le_bytes());
        }
        Value::Real(v) => {
            out.push(TAG_REAL);
            out.extend_from_slice(&v.to_bits().to_le_bytes());
        }
        Value::Bool(v) => {
            out.push(TAG_BOOL);
            out.push(u8::from(*v));
        }
        Value::Data(bytes) => {
            out.push(TAG_DATA);
            put_u32(out, bytes.len());
            out.extend_from_slice(bytes);
        }
        Value::Date(v) => {
            out.push(TAG_DATE);
            out.extend_from_slice(&v.to_bits().to_le_bytes());
        }
        Value::Url(text) => {
            out.push(TAG_URL);
            put_u32(out, text.len());
            out.extend_from_slice(text.as_bytes());
        }
        Value::Array(items) => {
            out.push(TAG_ARRAY);
            put_u32(out, items.len());
            for item in items {
                encode_value(out, item);
            }
        }
        Value::Dictionary(pairs) => {
            out.push(TAG_DICTIONARY);
            put_u32(out, pairs.len());
            for (key, value) in pairs {
                put_u32(out, key.len());
                out.extend_from_slice(key.as_bytes());
                encode_value(out, value);
            }
        }
    }
}

struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, len: usize) -> Option<&'a [u8]> {
        let end = self.pos.checked_add(len)?;
        let slice = self.bytes.get(self.pos..end)?;
        self.pos = end;
        Some(slice)
    }

    fn u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }

    fn u32(&mut self) -> Option<usize> {
        let raw = self.take(4)?;
        let mut buf = [0u8; 4];
        buf.copy_from_slice(raw);
        Some(u32::from_le_bytes(buf) as usize)
    }

    fn u64(&mut self) -> Option<u64> {
        let raw = self.take(8)?;
        let mut buf = [0u8; 8];
        buf.copy_from_slice(raw);
        Some(u64::from_le_bytes(buf))
    }

    fn text(&mut self, len: usize) -> Option<String> {
        if len > MAX_STRING {
            return None;
        }
        String::from_utf8(self.take(len)?.to_vec()).ok()
    }

    fn value(&mut self, depth: u32) -> Option<Value> {
        if depth == 0 {
            return None;
        }
        match self.u8()? {
            TAG_STRING => {
                let len = self.u32()?;
                Some(Value::String(self.text(len)?))
            }
            TAG_INTEGER => Some(Value::Integer(self.u64()? as i64)),
            TAG_REAL => Some(Value::Real(f64::from_bits(self.u64()?))),
            TAG_BOOL => Some(Value::Bool(self.u8()? != 0)),
            TAG_DATA => {
                let len = self.u32()?;
                if len > MAX_DATA {
                    return None;
                }
                Some(Value::Data(self.take(len)?.to_vec()))
            }
            TAG_DATE => Some(Value::Date(f64::from_bits(self.u64()?))),
            TAG_URL => {
                let len = self.u32()?;
                Some(Value::Url(self.text(len)?))
            }
            TAG_ARRAY => {
                let count = self.u32()?;
                if count > MAX_ITEMS {
                    return None;
                }
                let mut items = Vec::with_capacity(count.min(1024));
                for _ in 0..count {
                    items.push(self.value(depth - 1)?);
                }
                Some(Value::Array(items))
            }
            TAG_DICTIONARY => {
                let count = self.u32()?;
                if count > MAX_ITEMS {
                    return None;
                }
                let mut pairs = Vec::with_capacity(count.min(1024));
                for _ in 0..count {
                    let len = self.u32()?;
                    if len == 0 || len > MAX_KEY {
                        return None;
                    }
                    let key = self.text(len)?;
                    let value = self.value(depth - 1)?;
                    pairs.push((key, value));
                }
                Some(Value::Dictionary(pairs))
            }
            _ => None,
        }
    }
}

/// Encode the persistent domain. Oversized content is refused by returning an
/// empty vector, which the caller reports instead of writing a partial file.
pub fn encode(defaults: &Defaults) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(MAGIC);
    out.push(VERSION);
    put_u32(&mut out, defaults.persistent_entries().count());
    for (key, value) in defaults.persistent_entries() {
        put_u32(&mut out, key.len());
        out.extend_from_slice(key.as_bytes());
        encode_value(&mut out, value);
    }
    if out.len() > MAX_ENCODED {
        return Vec::new();
    }
    out
}

/// Decode a persistent domain. Any malformed, truncated, oversized or
/// version-mismatched payload is rejected as a whole: a defaults file is either
/// read completely or not at all, so a corrupt file can never half-populate the
/// store.
pub fn decode(bytes: &[u8]) -> Option<Vec<(String, Value)>> {
    if bytes.len() > MAX_ENCODED || bytes.get(..4)? != MAGIC || *bytes.get(4)? != VERSION {
        return None;
    }
    let mut reader = Reader { bytes, pos: 5 };
    let count = reader.u32()?;
    if count > MAX_ITEMS {
        return None;
    }
    let mut entries = Vec::with_capacity(count.min(1024));
    for _ in 0..count {
        let len = reader.u32()?;
        if len == 0 || len > MAX_KEY {
            return None;
        }
        let key = reader.text(len)?;
        let value = reader.value(MAX_DEPTH)?;
        entries.push((key, value));
    }
    (reader.pos == bytes.len()).then_some(entries)
}

// ---- Ranked missing-API accounting ---------------------------------------

#[derive(Debug, Clone, Default)]
struct MissingHit {
    calls: u64,
    main_calls: u64,
    first_site: u64,
}

#[derive(Debug, Clone, Default)]
pub struct MissingTally {
    entries: Vec<(String, MissingHit)>,
}

impl MissingTally {
    /// Record one unsupported selector. Returns the ranked line the first time
    /// that selector is seen; later hits only update the counts. Impact uses the
    /// same weights as the shared missing-API log (a call counts once, a
    /// main-thread call four more, and a consumed-or-unknowable result halves
    /// nothing but counts once), so the ranks here are comparable with it.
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
        // Rank every recorded selector by impact, breaking ties by name, then
        // report this selector's position. Only the newest line is emitted, so
        // a storm of one unsupported selector cannot flood the log.
        let mut ranked: Vec<(&str, u64)> = self
            .entries
            .iter()
            .map(|(name, hit)| (name.as_str(), impact(hit)))
            .collect();
        ranked.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
        let rank = ranked.iter().position(|(name, _)| *name == selector)?;
        Some(format!(
            "[wineglass:nsuserdefaults] missing-API rank #{}/{} [class-sel] NSUserDefaults {selector} impact={score} calls={calls} main={main_calls} first_site=0x{first_site:x}",
            rank + 1,
            ranked.len(),
        ))
    }

    pub fn distinct(&self) -> usize {
        self.entries.len()
    }
}

fn impact(hit: &MissingHit) -> u64 {
    // calls + 4 * main-thread calls + 1 * (result always unknowable, so every
    // call may consume a fabricated default).
    hit.calls + hit.main_calls * 4 + hit.calls
}

// ---- Guest-facing dispatch ------------------------------------------------
// Everything below talks to the emulated Objective-C runtime. It is excluded
// when the file is compiled standalone for its unit tests (`--cfg
// wg_standalone_core`), which is how the semantics above are verified without a
// full workspace build.
#[allow(unexpected_cfgs)]
#[cfg(not(wg_standalone_core))]
mod guest {
    use super::*;
    use crate::{bundle_file_manager, FrameworkState, GuestMemory, StubOutcome};
    use std::collections::HashMap;
    use wineglass_objc::ObjcRuntime;
    use wineglass_runtime::stubs::StubArgs;

    const CLASS: &str = "NSUserDefaults";

    /// Selectors this model answers.
    pub(crate) const SELECTORS: &[&str] = &[
        "standardUserDefaults",
        "init",
        "objectForKey:",
        "stringForKey:",
        "arrayForKey:",
        "dictionaryForKey:",
        "dataForKey:",
        "stringArrayForKey:",
        "URLForKey:",
        "integerForKey:",
        "boolForKey:",
        "floatForKey:",
        "doubleForKey:",
        "setObject:forKey:",
        "setBool:forKey:",
        "setInteger:forKey:",
        "setFloat:forKey:",
        "setDouble:forKey:",
        "setURL:forKey:",
        "removeObjectForKey:",
        "registerDefaults:",
        "dictionaryRepresentation",
        "synchronize",
    ];

    /// `NSObject` basics that other layers answer; never counted as missing.
    const IGNORED: &[&str] = &[
        "retain",
        "release",
        "autorelease",
        "class",
        "isKindOfClass:",
        "respondsToSelector:",
    ];

    /// Cap on `NSNumber` objects handed to the guest, so a polling loop cannot
    /// grow the table without bound. Past the cap numeric object reads answer
    /// nil, which is recorded rather than fabricated.
    const MAX_NUMBERS: usize = 4096;

    /// Mutable `NSUserDefaults` standard-set state, owned by `FrameworkState`.
    #[derive(Debug, Default, Clone)]
    pub(crate) struct Store {
        defaults: Defaults,
        /// `NSNumber` objects this module created, mapped to their value, so
        /// `intValue`/`doubleValue` on a value handed to the guest are exact.
        numbers: HashMap<u64, Value>,
        /// The `+standardUserDefaults` instance, created on first use.
        instance: Option<u64>,
        missing: MissingTally,
        /// The on-disk defaults have been consulted once.
        restored: bool,
        /// The numeric-object cap was reported.
        numbers_capped: bool,
    }

    pub(crate) fn register_class(objc: &mut ObjcRuntime) {
        objc.register_class(
            CLASS,
            Some("NSObject"),
            SELECTORS.iter().map(|name| (*name).to_owned()).collect(),
        );
    }

    /// The guest-visible virtual path and host root for the defaults file, or
    /// None when no app container is attached.
    fn persist_target(g: &FrameworkState) -> Option<(std::path::PathBuf, String)> {
        let container = g.container.as_ref()?;
        let mut leaf = String::new();
        for c in container.id.chars() {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                leaf.push(c);
            } else {
                leaf.push('_');
            }
        }
        if leaf.is_empty() {
            leaf.push_str("app");
        }
        leaf.push_str(".plist");
        if leaf.len() > 255 {
            return None;
        }
        Some((
            container.root.clone(),
            format!("/home/Library/Preferences/{leaf}"),
        ))
    }

    fn note(store: &mut Store, selector: &str, a: &StubArgs<'_>) {
        if let Some(line) = store
            .missing
            .record(selector, a.on_main_thread, a.call_site)
        {
            eprintln!("{line}");
        }
    }

    /// Restore the persistent domain once per session. A file that exists but
    /// cannot be decoded is reported and ignored, never partially applied.
    fn ensure_restored(g: &mut FrameworkState, store: &mut Store) {
        if store.restored {
            return;
        }
        store.restored = true;
        let Some((root, path)) = persist_target(g) else {
            return;
        };
        let Ok(bytes) = wineglass_host::app_storage::read(&root, &path) else {
            return;
        };
        match decode(&bytes) {
            Some(entries) => {
                store.defaults.restore(entries);
            }
            None => eprintln!(
                "[wineglass:nsuserdefaults] persisted defaults rejected: {} bytes at {path}",
                bytes.len()
            ),
        }
    }

    /// `synchronize`: persist the application domain when it changed.
    fn flush(g: &FrameworkState, store: &mut Store) {
        if !store.defaults.synchronize() {
            return;
        }
        let Some((root, path)) = persist_target(g) else {
            return;
        };
        let bytes = encode(&store.defaults);
        if bytes.is_empty() {
            eprintln!("[wineglass:nsuserdefaults] defaults not written: encoded size over cap");
            return;
        }
        if let Err(error) = wineglass_host::app_storage::atomic_write(&root, &path, &bytes) {
            eprintln!("[wineglass:nsuserdefaults] defaults not written at {path}: {error}");
        }
    }

    fn key_of(
        g: &FrameworkState,
        a: &StubArgs<'_>,
        mem: &GuestMemory,
        index: usize,
    ) -> Option<String> {
        let text = bundle_file_manager::path_string(g, a, mem, a.args[index])?;
        (text.len() <= MAX_KEY).then(|| text.into_owned())
    }

    fn number(g: &mut FrameworkState, store: &mut Store, value: Value) -> u64 {
        if store.numbers.len() >= MAX_NUMBERS {
            if !store.numbers_capped {
                store.numbers_capped = true;
                eprintln!(
                    "[wineglass:nsuserdefaults] NSNumber table full at {MAX_NUMBERS}; further numeric defaults answered nil"
                );
            }
            return 0;
        }
        let object = g.objc.alloc_object("NSNumber");
        store.numbers.insert(object, value);
        object
    }

    /// Materialize a value as a fresh Foundation object, as the immutable
    /// snapshot `objectForKey:` is documented to return.
    fn object_from_value(
        g: &mut FrameworkState,
        store: &mut Store,
        value: &Value,
        depth: u32,
    ) -> u64 {
        if depth == 0 {
            return 0;
        }
        match value {
            Value::String(text) => {
                if text.len() > MAX_STRING {
                    return 0;
                }
                g.ns_string(text.clone())
            }
            Value::Integer(_) | Value::Real(_) | Value::Bool(_) => number(g, store, value.clone()),
            Value::Data(bytes) => {
                if bytes.len() > MAX_DATA {
                    return 0;
                }
                let object = g.objc.alloc_object("NSData");
                g.data_blobs.insert(object, bytes.clone());
                object
            }
            Value::Date(seconds) => {
                let object = g.objc.alloc_object("NSDate");
                g.dates.insert(object, *seconds);
                object
            }
            Value::Url(text) => {
                let object = g.objc.alloc_object("NSURL");
                g.urls.insert(object, text.clone());
                object
            }
            Value::Array(items) => {
                if items.len() > MAX_ITEMS {
                    return 0;
                }
                let mut values = Vec::with_capacity(items.len());
                for item in items {
                    let element = object_from_value(g, store, item, depth - 1);
                    if element == 0 {
                        return 0;
                    }
                    values.push(element);
                }
                let object = g.objc.alloc_object("NSArray");
                g.arrays.insert(object, values);
                object
            }
            Value::Dictionary(pairs) => {
                if pairs.len() > MAX_ITEMS {
                    return 0;
                }
                let mut entries = Vec::with_capacity(pairs.len());
                for (key, item) in pairs {
                    let element = object_from_value(g, store, item, depth - 1);
                    if element == 0 {
                        return 0;
                    }
                    entries.push((g.ns_string(key.clone()), element));
                }
                let object = g.objc.alloc_object("NSDictionary");
                g.dictionaries.insert(object, entries);
                object
            }
        }
    }

    /// Read a guest Foundation object back into the value model, bounded by the
    /// same caps. Returns None for a class the model does not represent, which
    /// the caller records as an unsupported path.
    fn value_from_object(
        g: &FrameworkState,
        store: &Store,
        object: u64,
        depth: u32,
    ) -> Option<Value> {
        if object == 0 || depth == 0 {
            return None;
        }
        if let Some(value) = store.numbers.get(&object) {
            return Some(value.clone());
        }
        let class = g.objc.object_class(object)?;
        if g.objc.is_subclass_of(class, "NSString") {
            let text = g.get_string(object)?;
            return (text.len() <= MAX_STRING).then(|| Value::String(text.to_owned()));
        }
        if g.objc.is_subclass_of(class, "NSNumber") {
            let text = g.decimals.get(&object)?;
            return text.parse::<f64>().ok().map(Value::Real);
        }
        if g.objc.is_subclass_of(class, "NSArray") {
            let items = g.arrays.get(&object)?;
            if items.len() > MAX_ITEMS {
                return None;
            }
            let mut values = Vec::with_capacity(items.len());
            for item in items {
                values.push(value_from_object(g, store, *item, depth - 1)?);
            }
            return Some(Value::Array(values));
        }
        if g.objc.is_subclass_of(class, "NSDictionary") {
            let pairs = g.dictionaries.get(&object)?;
            if pairs.len() > MAX_ITEMS {
                return None;
            }
            let mut entries = Vec::with_capacity(pairs.len());
            for (key, item) in pairs {
                let name = g.get_string(*key)?.to_owned();
                if name.is_empty() || name.len() > MAX_KEY {
                    return None;
                }
                entries.push((name, value_from_object(g, store, *item, depth - 1)?));
            }
            return Some(Value::Dictionary(entries));
        }
        if g.objc.is_subclass_of(class, "NSData") {
            let bytes = g.data_blobs.get(&object)?;
            return (bytes.len() <= MAX_DATA).then(|| Value::Data(bytes.clone()));
        }
        if g.objc.is_subclass_of(class, "NSDate") {
            return g.dates.get(&object).map(|seconds| Value::Date(*seconds));
        }
        if g.objc.is_subclass_of(class, "NSURL") {
            return g.urls.get(&object).map(|text| Value::Url(text.clone()));
        }
        None
    }

    pub(crate) fn class_message(
        g: &mut FrameworkState,
        class: &str,
        selector: &str,
        a: &StubArgs<'_>,
        mem: &GuestMemory,
    ) -> Option<StubOutcome> {
        if class != CLASS {
            return None;
        }
        let mut store = std::mem::take(&mut g.user_defaults);
        let outcome = class_dispatch(g, &mut store, selector, a, mem);
        g.user_defaults = store;
        outcome
    }

    fn class_dispatch(
        g: &mut FrameworkState,
        store: &mut Store,
        selector: &str,
        a: &StubArgs<'_>,
        _mem: &GuestMemory,
    ) -> Option<StubOutcome> {
        match selector {
            "standardUserDefaults" => {
                ensure_restored(g, store);
                let instance = match store.instance {
                    Some(instance) => instance,
                    None => {
                        // `alloc_object` requires the class to be registered,
                        // which `register_class` does for every session.
                        let object = g.objc.alloc_object(CLASS);
                        store.instance = Some(object);
                        object
                    }
                };
                Some(StubOutcome::Return(instance))
            }
            _ => {
                note(store, selector, a);
                Some(StubOutcome::Return(0))
            }
        }
    }

    pub(crate) fn instance_message(
        g: &mut FrameworkState,
        receiver: u64,
        selector: &str,
        a: &StubArgs<'_>,
        mem: &GuestMemory,
    ) -> Option<StubOutcome> {
        let is_defaults = g.objc.object_class(receiver) == Some(CLASS);
        let is_number = g.user_defaults.numbers.contains_key(&receiver);
        if !is_defaults && !is_number {
            return None;
        }
        let mut store = std::mem::take(&mut g.user_defaults);
        let outcome = if is_number {
            number_dispatch(g, &mut store, receiver, selector)
        } else {
            instance_dispatch(g, &mut store, receiver, selector, a, mem)
        };
        g.user_defaults = store;
        outcome
    }

    fn number_dispatch(
        g: &mut FrameworkState,
        store: &mut Store,
        receiver: u64,
        selector: &str,
    ) -> Option<StubOutcome> {
        let value = store.numbers.get(&receiver)?.clone();
        let as_f64 = match &value {
            Value::Integer(v) => *v as f64,
            Value::Real(v) => *v,
            Value::Bool(v) => f64::from(u8::from(*v)),
            _ => 0.0,
        };
        Some(match selector {
            "intValue" | "integerValue" => StubOutcome::Return(match &value {
                Value::Integer(v) => *v as u64,
                Value::Real(v) => *v as i64 as u64,
                Value::Bool(v) => u64::from(*v),
                _ => 0,
            }),
            "doubleValue" => StubOutcome::ReturnFloat(as_f64.to_bits()),
            "floatValue" => StubOutcome::ReturnFloat(u64::from((as_f64 as f32).to_bits())),
            "boolValue" => StubOutcome::Return(match &value {
                Value::Bool(v) => u64::from(*v),
                Value::Integer(v) => u64::from(*v != 0),
                Value::Real(v) => u64::from(*v != 0.0),
                _ => 0,
            }),
            "stringValue" | "description" => {
                let text = match &value {
                    Value::Integer(v) => v.to_string(),
                    Value::Real(v) => v.to_string(),
                    Value::Bool(v) => i32::from(*v).to_string(),
                    _ => return Some(StubOutcome::Return(0)),
                };
                StubOutcome::Return(g.ns_string(text))
            }
            _ => return None,
        })
    }

    fn instance_dispatch(
        g: &mut FrameworkState,
        store: &mut Store,
        receiver: u64,
        selector: &str,
        a: &StubArgs<'_>,
        mem: &GuestMemory,
    ) -> Option<StubOutcome> {
        ensure_restored(g, store);

        match selector {
            "init" => return Some(StubOutcome::Return(receiver)),
            "objectForKey:" | "stringForKey:" | "arrayForKey:" | "dictionaryForKey:"
            | "dataForKey:" | "stringArrayForKey:" | "URLForKey:" | "integerForKey:"
            | "boolForKey:" | "floatForKey:" | "doubleForKey:" => {}
            "setObject:forKey:"
            | "setBool:forKey:"
            | "setInteger:forKey:"
            | "setFloat:forKey:"
            | "setDouble:forKey:"
            | "setURL:forKey:"
            | "removeObjectForKey:"
            | "registerDefaults:"
            | "dictionaryRepresentation"
            | "synchronize" => {}
            _ if IGNORED.contains(&selector) => return None,
            _ => {
                note(store, selector, a);
                return Some(StubOutcome::Return(0));
            }
        }

        // Getter families.
        if matches!(selector, "integerForKey:" | "boolForKey:") {
            let Some(key) = key_of(g, a, mem, 2) else {
                return Some(StubOutcome::Return(0));
            };
            return Some(StubOutcome::Return(if selector == "integerForKey:" {
                store.defaults.integer(&key) as u64
            } else {
                u64::from(store.defaults.boolean(&key))
            }));
        }
        if matches!(selector, "floatForKey:" | "doubleForKey:") {
            let Some(key) = key_of(g, a, mem, 2) else {
                return Some(StubOutcome::ReturnFloat(0));
            };
            let bits = if selector == "floatForKey:" {
                u64::from(store.defaults.float(&key).to_bits())
            } else {
                store.defaults.double(&key).to_bits()
            };
            return Some(StubOutcome::ReturnFloat(bits));
        }
        if selector == "dictionaryRepresentation" {
            let entries = store.defaults.dictionary_representation();
            let value = Value::Dictionary(entries);
            return Some(StubOutcome::Return(object_from_value(
                g, store, &value, MAX_DEPTH,
            )));
        }
        if selector == "synchronize" {
            flush(g, store);
            return Some(StubOutcome::Return(1));
        }
        if selector == "removeObjectForKey:" {
            let Some(key) = key_of(g, a, mem, 2) else {
                return Some(StubOutcome::Return(0));
            };
            store.defaults.remove(&key);
            return Some(StubOutcome::Return(0));
        }
        if selector == "registerDefaults:" {
            let Some(Value::Dictionary(entries)) =
                value_from_object(g, store, a.args[2], MAX_DEPTH)
            else {
                // `registerDefaults:` with a non-dictionary or nil argument has
                // nothing to register; iOS raises, this runtime reports it.
                note(store, "registerDefaults:(non-dictionary)", a);
                return Some(StubOutcome::Return(0));
            };
            store.defaults.register(&entries);
            return Some(StubOutcome::Return(0));
        }

        // Setter family: the value argument precedes the key.
        if let Some(value_selector) = selector.strip_prefix("set") {
            let Some(key) = key_of(g, a, mem, 3) else {
                return Some(StubOutcome::Return(0));
            };
            let value = match value_selector {
                "Object:forKey:" => match value_from_object(g, store, a.args[2], MAX_DEPTH) {
                    Some(value) => value,
                    None => {
                        // `setObject:nil forKey:` raises on iOS; a value class
                        // this model cannot represent is reported instead.
                        note(store, "setObject:(unsupported value)", a);
                        return Some(StubOutcome::Return(0));
                    }
                },
                "Bool:forKey:" => Value::Bool(a.args[2] & 0xff != 0),
                "Integer:forKey:" => Value::Integer(a.args[2] as i64),
                "Float:forKey:" => Value::Real(f64::from(f32::from_bits(a.fp[0] as u32))),
                "Double:forKey:" => Value::Real(f64::from_bits(a.fp[0])),
                "URL:forKey:" => match value_from_object(g, store, a.args[2], MAX_DEPTH) {
                    Some(Value::Url(text)) => Value::Url(text),
                    Some(Value::String(text)) => Value::Url(text),
                    _ => return Some(StubOutcome::Return(0)),
                },
                _ => return None,
            };
            store.defaults.set(&key, value);
            return Some(StubOutcome::Return(0));
        }

        // Object getters: type-strict, nil when the stored value is another
        // class, exactly as Foundation documents.
        let Some(key) = key_of(g, a, mem, 2) else {
            return Some(StubOutcome::Return(0));
        };
        let value = match selector {
            "objectForKey:" => store.defaults.object(&key).cloned(),
            "stringForKey:" => store.defaults.string(&key).map(|s| Value::String(s.into())),
            "arrayForKey:" => store
                .defaults
                .array(&key)
                .map(|items| Value::Array(items.to_vec())),
            "dictionaryForKey:" => store
                .defaults
                .dictionary(&key)
                .map(|pairs| Value::Dictionary(pairs.to_vec())),
            "dataForKey:" => store
                .defaults
                .data(&key)
                .map(|bytes| Value::Data(bytes.to_vec())),
            "stringArrayForKey:" => store.defaults.string_array(&key).map(|items| {
                Value::Array(items.into_iter().map(|s| Value::String(s.into())).collect())
            }),
            "URLForKey:" => store.defaults.url(&key).map(|s| Value::Url(s.into())),
            _ => None,
        };
        Some(StubOutcome::Return(match value {
            Some(value) => object_from_value(g, store, &value, MAX_DEPTH),
            None => 0,
        }))
    }
}

#[allow(unexpected_cfgs)]
#[cfg(not(wg_standalone_core))]
pub(crate) use guest::{
    class_message, instance_message, register_class, Store as UserDefaultsStore,
};

#[cfg(test)]
mod tests {
    use super::*;

    fn store_with(pairs: &[(&str, Value)]) -> Defaults {
        let mut defaults = Defaults::new();
        for (key, value) in pairs {
            assert!(defaults.set(key, value.clone()), "set {key}");
        }
        defaults
    }

    #[test]
    fn search_order_prefers_application_over_registration_and_removal_restores_it() {
        let mut defaults = Defaults::new();
        defaults.register(&[("volume".to_owned(), Value::Real(0.5))]);
        assert_eq!(defaults.double("volume"), 0.5, "registration is visible");

        assert!(defaults.set("volume", Value::Real(0.25)));
        assert_eq!(defaults.double("volume"), 0.25, "application domain wins");

        assert!(defaults.remove("volume"));
        assert_eq!(
            defaults.double("volume"),
            0.5,
            "removing the application value reveals the registered default"
        );
        assert!(
            !defaults.remove("volume"),
            "removing a missing key does nothing"
        );
        assert_eq!(
            defaults.object("volume"),
            Some(&Value::Real(0.5)),
            "the registered default is still the visible value"
        );
    }

    #[test]
    fn object_getters_are_type_strict_like_foundation() {
        let defaults = store_with(&[
            ("name", Value::String("Ada".into())),
            (
                "tags",
                Value::Array(vec![Value::String("a".into()), Value::String("b".into())]),
            ),
            (
                "mixed",
                Value::Array(vec![Value::String("a".into()), Value::Integer(2)]),
            ),
            (
                "info",
                Value::Dictionary(vec![("k".to_owned(), Value::Bool(true))]),
            ),
            ("blob", Value::Data(vec![1, 2, 3])),
            ("home", Value::Url("https://example.com/".into())),
        ]);
        assert_eq!(defaults.string("name"), Some("Ada"));
        assert_eq!(defaults.array("tags").map(<[Value]>::len), Some(2));
        assert_eq!(defaults.string_array("tags"), Some(vec!["a", "b"]));
        assert_eq!(
            defaults.string_array("mixed"),
            None,
            "stringArrayForKey: is nil when any element is not a string"
        );
        assert_eq!(defaults.dictionary("info").map(<[_]>::len), Some(1));
        assert_eq!(defaults.data("blob"), Some(&[1u8, 2, 3][..]));
        assert_eq!(defaults.url("home"), Some("https://example.com/"));
        assert_eq!(
            defaults.string("home"),
            None,
            "stringForKey: is nil for a stored NSURL"
        );
        assert_eq!(defaults.string("tags"), None, "an array is not a string");
        assert_eq!(defaults.array("name"), None, "a string is not an array");
        assert_eq!(defaults.dictionary("tags"), None);
        assert_eq!(defaults.data("name"), None);
        assert_eq!(defaults.url("name"), None);
    }

    #[test]
    fn integer_coercions_follow_the_documented_parsers() {
        let defaults = store_with(&[
            ("int", Value::Integer(-7)),
            ("real", Value::Real(3.9)),
            ("neg_real", Value::Real(-3.9)),
            ("yes", Value::Bool(true)),
            ("no", Value::Bool(false)),
            ("text", Value::String("  -42abc".into())),
            ("junk", Value::String("abc".into())),
            ("array", Value::Array(vec![Value::Integer(1)])),
        ]);
        assert_eq!(defaults.integer("int"), -7);
        assert_eq!(defaults.integer("real"), 3, "reals truncate toward zero");
        assert_eq!(defaults.integer("neg_real"), -3);
        assert_eq!(defaults.integer("yes"), 1);
        assert_eq!(defaults.integer("no"), 0);
        assert_eq!(
            defaults.integer("text"),
            -42,
            "intValue stops at non-digits"
        );
        assert_eq!(defaults.integer("junk"), 0);
        assert_eq!(
            defaults.integer("array"),
            0,
            "a container has no scalar value"
        );
        assert_eq!(defaults.integer("absent"), 0);
        assert_eq!(int_value("+17"), 17);
        assert_eq!(int_value("007"), 7);
        assert_eq!(int_value("9999999999999999999999"), i64::MAX, "saturates");
        assert_eq!(int_value(""), 0);
    }

    #[test]
    fn bool_coercions_match_the_documented_coercion_rules() {
        let defaults = store_with(&[
            ("one", Value::Integer(1)),
            ("zero", Value::Integer(0)),
            ("f_one", Value::Real(1.0)),
            ("f_zero", Value::Real(0.0)),
            ("t", Value::String("true".into())),
            ("yes", Value::String("YES".into())),
            ("one_text", Value::String("1".into())),
            ("zero_text", Value::String("0".into())),
            ("nine", Value::String(" 9 ignored".into())),
            ("neg", Value::String("-0".into())),
            ("signed_nine", Value::String("+0009".into())),
            ("half", Value::String("0.5".into())),
            ("no", Value::String("no".into())),
            ("date", Value::Date(0.0)),
        ]);
        for key in [
            "one",
            "f_one",
            "t",
            "yes",
            "one_text",
            "nine",
            "signed_nine",
        ] {
            assert!(defaults.boolean(key), "{key} must coerce to true");
        }
        for key in [
            "zero",
            "f_zero",
            "zero_text",
            "neg",
            "half",
            "no",
            "date",
            "absent",
        ] {
            assert!(!defaults.boolean(key), "{key} must coerce to false");
        }
        assert!(bool_value("Y"));
        assert!(bool_value("yES"));
        assert!(bool_value("T"));
        assert!(!bool_value(""));
    }

    #[test]
    fn float_and_double_coercions_follow_the_documented_parsers() {
        let defaults = store_with(&[
            ("pi", Value::Real(3.25)),
            ("int", Value::Integer(4)),
            ("flag", Value::Bool(true)),
            ("text", Value::String("  -1.5e2xyz".into())),
            ("junk", Value::String("x1".into())),
        ]);
        assert_eq!(defaults.double("pi"), 3.25);
        assert_eq!(defaults.double("int"), 4.0);
        assert_eq!(defaults.double("flag"), 1.0);
        assert_eq!(
            defaults.double("text"),
            -150.0,
            "doubleValue takes the prefix"
        );
        assert_eq!(defaults.double("junk"), 0.0);
        assert_eq!(defaults.double("absent"), 0.0);
        assert_eq!(defaults.float("pi"), 3.25f32);
        assert_eq!(double_value("2."), 2.0);
        assert_eq!(double_value(".5"), 0.5);
        assert_eq!(
            double_value("1e"),
            1.0,
            "an incomplete exponent is not consumed"
        );
        assert_eq!(double_value("-0.0"), -0.0);
    }

    #[test]
    fn dictionary_representation_is_the_union_with_the_earliest_domain_winning() {
        let mut defaults = Defaults::new();
        defaults.register(&[
            ("only_registered".to_owned(), Value::Integer(1)),
            ("shared".to_owned(), Value::String("registered".into())),
        ]);
        assert!(defaults.set("only_app", Value::Bool(true)));
        assert!(defaults.set("shared", Value::String("app".into())));

        let representation = defaults.dictionary_representation();
        let lookup = |key: &str| {
            representation
                .iter()
                .find(|(name, _)| name == key)
                .map(|(_, value)| value.clone())
        };
        assert_eq!(lookup("only_registered"), Some(Value::Integer(1)));
        assert_eq!(lookup("only_app"), Some(Value::Bool(true)));
        assert_eq!(
            lookup("shared"),
            Some(Value::String("app".into())),
            "the application domain is earlier in the search list"
        );
        assert_eq!(representation.len(), 3, "a key appears exactly once");
    }

    #[test]
    fn writes_track_the_dirty_flag_and_synchronize_clears_it() {
        let mut defaults = Defaults::new();
        assert!(
            !defaults.needs_write(),
            "a fresh store has nothing to write"
        );
        assert!(
            !defaults.synchronize(),
            "synchronize with no changes writes nothing"
        );

        assert!(defaults.set("k", Value::String("v".into())));
        assert!(defaults.needs_write());
        assert!(defaults.synchronize(), "a changed store reports the write");
        assert!(!defaults.needs_write());

        assert!(defaults.remove("k"));
        assert!(
            defaults.needs_write(),
            "removal is a change worth persisting"
        );
        assert!(defaults.synchronize());

        defaults.register(&[("r".to_owned(), Value::Bool(true))]);
        assert!(
            !defaults.needs_write(),
            "the registration domain is volatile and never persisted"
        );
    }

    #[test]
    fn persistence_round_trips_every_value_kind_and_restores_the_application_domain() {
        let mut defaults = Defaults::new();
        let values = [
            ("string", Value::String("text".into())),
            ("integer", Value::Integer(-9_000)),
            ("real", Value::Real(0.125)),
            ("bool_true", Value::Bool(true)),
            ("bool_false", Value::Bool(false)),
            ("data", Value::Data(vec![0, 255, 7])),
            ("date", Value::Date(700_000_000.5)),
            ("url", Value::Url("https://example.com/a".into())),
            (
                "array",
                Value::Array(vec![
                    Value::String("x".into()),
                    Value::Array(vec![Value::Integer(1)]),
                ]),
            ),
            (
                "dictionary",
                Value::Dictionary(vec![
                    ("inner".to_owned(), Value::Bool(false)),
                    ("list".to_owned(), Value::Array(vec![])),
                ]),
            ),
        ];
        for (key, value) in &values {
            assert!(defaults.set(key, value.clone()), "set {key}");
        }
        defaults.register(&[("volatile".to_owned(), Value::Integer(1))]);

        let encoded = encode(&defaults);
        assert!(!encoded.is_empty(), "encoding produced data");
        assert_eq!(&encoded[..5], b"WGUD\x01", "magic and version");

        let decoded = decode(&encoded).expect("decode own output");
        let mut restored = Defaults::new();
        assert!(restored.restore(decoded));
        for (key, value) in &values {
            assert_eq!(restored.object(key), Some(value), "round trip of {key}");
        }
        assert_eq!(
            restored.object("volatile"),
            None,
            "the registration domain never persists"
        );
        assert_eq!(
            encode(&restored),
            encoded,
            "a restored store re-encodes byte-identically"
        );
    }

    #[test]
    fn corrupt_truncated_or_mismatched_payloads_are_rejected_whole() {
        let mut defaults = Defaults::new();
        assert!(defaults.set("k", Value::String("v".into())));
        let good = encode(&defaults);
        assert!(decode(&good).is_some());

        assert!(decode(&[]).is_none(), "empty payload");
        assert!(decode(b"WGUX\x01").is_none(), "bad magic");
        assert!(decode(b"WGUD\x02").is_none(), "unknown version");
        for cut in 1..good.len() {
            assert!(
                decode(&good[..cut]).is_none(),
                "truncated at {cut} must be rejected"
            );
        }
        let mut trailing = good.clone();
        trailing.push(0);
        assert!(decode(&trailing).is_none(), "trailing bytes are rejected");

        let mut hostile = good.clone();
        hostile[5..9].copy_from_slice(&(MAX_ITEMS as u32 + 1).to_le_bytes());
        assert!(decode(&hostile).is_none(), "entry count above the cap");
    }

    #[test]
    fn caps_reject_oversized_keys_values_and_depth() {
        let mut defaults = Defaults::new();
        let long_key = "k".repeat(MAX_KEY + 1);
        assert!(!defaults.set(&long_key, Value::Integer(1)), "key cap");
        assert!(!defaults.set("", Value::Integer(1)), "empty key");
        assert!(defaults.set(&"k".repeat(MAX_KEY), Value::Integer(1)));

        let mut deep = Value::Integer(0);
        for _ in 0..(MAX_DEPTH + 2) {
            deep = Value::Array(vec![deep]);
        }
        let mut store = Defaults::new();
        assert!(store.set("deep", deep));
        assert!(
            decode(&encode(&store)).is_none(),
            "nesting deeper than the cap cannot be decoded, so it is never trusted"
        );

        let huge_data = Value::Data(vec![0; MAX_ENCODED + 1]);
        assert!(!defaults.set("huge", huge_data), "value cap");
    }

    #[test]
    fn missing_tally_reports_each_selector_once_with_a_rank() {
        let mut tally = MissingTally::default();
        let first = tally
            .record("setVolatileDomain:forName:", true, 0x1234)
            .expect("first line");
        assert!(first.contains("missing-API rank #1/1"), "{first}");
        assert!(
            first.contains("NSUserDefaults setVolatileDomain:forName:"),
            "{first}"
        );
        assert!(first.contains("calls=1"), "{first}");
        assert!(first.contains("main=1"), "{first}");
        assert!(first.contains("first_site=0x1234"), "{first}");
        assert_eq!(
            tally.record("setVolatileDomain:forName:", true, 0x1234),
            None,
            "repeat hits only update counts"
        );

        // The earlier selector was hit twice on the main thread, so it outranks
        // a single main-thread miss.
        let second = tally
            .record("addSuiteNamed:", true, 0x20)
            .expect("second line");
        assert!(second.contains("addSuiteNamed:"), "{second}");
        assert!(second.contains("rank #2/2"), "impact ordering: {second}");

        // More main-thread calls raise impact, so the older selector takes the
        // top rank back and the next new selector lands below both.
        for _ in 0..3 {
            assert_eq!(
                tally.record("setVolatileDomain:forName:", true, 0x1234),
                None
            );
        }
        let third = tally
            .record("removeSuiteNamed:", false, 0x30)
            .expect("third line");
        assert!(third.contains("removeSuiteNamed:"), "{third}");
        assert!(
            third.contains("rank #3/3"),
            "a cold one-off miss ranks below repeated main-thread misses: {third}"
        );
        assert_eq!(tally.distinct(), 3);
    }

    #[test]
    fn absent_keys_report_the_documented_zero_false_and_nil() {
        let defaults = Defaults::new();
        assert_eq!(defaults.object("k"), None);
        assert_eq!(defaults.string("k"), None);
        assert_eq!(defaults.array("k"), None);
        assert_eq!(defaults.dictionary("k"), None);
        assert_eq!(defaults.data("k"), None);
        assert_eq!(defaults.string_array("k"), None);
        assert_eq!(defaults.url("k"), None);
        assert_eq!(defaults.integer("k"), 0);
        assert_eq!(defaults.double("k"), 0.0);
        assert_eq!(defaults.float("k"), 0.0);
        assert!(!defaults.boolean("k"));
        assert!(defaults.dictionary_representation().is_empty());
    }
}
