//! `NSKeyedUnarchiver`: reads keyed archives written by `NSKeyedArchiver`.
//!
//! Apple documents the keyed-archive container as a property list whose
//! `$archiver` string is `"NSKeyedArchiver"`, whose `$version` is `100000`,
//! whose `$objects` array holds every encoded object and whose `$top`
//! dictionary names the root object(s) by an index into `$objects`
//! (<https://developer.apple.com/documentation/foundation/nskeyedarchiver>).
//! The public decoder contract is that `+unarchiveObjectWithData:` and
//! `+unarchiveTopLevelObjectWithData:error:` answer the archived root object,
//! `-initForReadingWithData:` plus `-decodeObjectForKey:` answer one value of a
//! root dictionary, `-containsValueForKey:` answers whether that key is
//! present, `-finishDecoding` ends the read, and the primitive decoders answer
//! 0 / `NO` / 0.0 for a key that is absent or holds another type
//! (<https://developer.apple.com/documentation/foundation/nskeyedunarchiver>).
//!
//! Representation: the property list is parsed into a [`Value`] tree and the
//! guest-visible objects are materialised with the same Foundation classes the
//! rest of this bridge uses (`NSString` in `FrameworkState::strings`, `NSData`
//! in `data_blobs`, `NSArray` in `arrays`, `NSDictionary` in `dictionaries`,
//! `NSDate` in `dates`, `NSURL` in `urls`). `NSNumber` has no other model in
//! the bridge, so numbers materialised here are recorded in this module's
//! number table and this module answers their value selectors.
//!
//! Covered call set (selectors this module answers):
//!
//! class: `unarchiveObjectWithData:`, `unarchiveTopLevelObjectWithData:error:`,
//! `unarchiveObjectWithFile:`, `setClass:forClassName:`.
//!
//! `NSKeyedUnarchiver` instance: `initForReadingWithData:`, `decodeObjectForKey:`,
//! `decodeObjectOfClass:forKey:`, `decodeObjectOfClasses:forKey:`,
//! `decodeIntegerForKey:`, `decodeInt32ForKey:`, `decodeInt64ForKey:`,
//! `decodeBoolForKey:`, `decodeDoubleForKey:`, `containsValueForKey:`,
//! `finishDecoding`, `setRequiresSecureCoding:`, `requiresSecureCoding`,
//! `allowsKeyedCoding`, `setDelegate:`, `delegate`.
//!
//! `NSNumber` instances materialised by this module: `intValue`,
//! `integerValue`, `longValue`, `longLongValue`, `boolValue`, `doubleValue`,
//! `stringValue`, `description`.
//!
//! Anything else is answered with the runtime's safe default and recorded as a
//! ranked missing-API entry, deduplicated and ordered by impact by
//! [`MissingApiLog`].
//!
//! Supported archive payload classes: plain property-list values plus the
//! archived `NSString`, `NSNumber`, `NSData`, `NSDate`, `NSArray`,
//! `NSMutableArray`, `NSDictionary`, `NSMutableDictionary`, `NSSet` and
//! `NSURL` shapes, stored under the documented keys `NS.string`, `NS.bytes`,
//! `NS.data`, `NS.time`, `NS.objects`, `NS.keys`, `NS.relative` and `NS.base`
//! (<https://reverseengineering.wiki/index.php/Format:NSKeyedArchiver_archive>,
//! <https://fileformats.org/system/shortcut/plist/binary/>). A custom `NSCoding` class would need its `-initWithCoder:` run on
//! guest code; that is not implemented, so such an object decodes to `nil` and
//! is recorded as a ranked missing-API entry rather than being faked.
use super::FrameworkState;
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use wineglass_objc::missing::MissingApiLog;
use wineglass_runtime::stubs::{StubArgs, StubOutcome};
use wineglass_runtime::GuestMemory;

const CLASS: &str = "NSKeyedUnarchiver";
/// Ranked missing-API entries echoed per first sighting of a selector.
const MISSING_SUMMARY_TOP: usize = 4;

// ---- core-begin (std + plist only; this block is also compiled and tested on
// its own by an offline harness, so it must not reference crate types) ----
use plist::Value as Plist;

/// The only archive layout Apple documents for `NSKeyedArchiver`.
const ARCHIVER_VERSION: i64 = 100_000;

pub const MAX_ARCHIVE_BYTES: usize = 96 * 1024 * 1024;
/// Nesting bound. It also stops a self-referential archive because every level
/// of resolution costs one step of depth.
const MAX_DEPTH: usize = 128;
/// Bound on `$objects` so a corrupt count cannot ask for an unbounded tree.
const MAX_OBJECTS: usize = 1 << 20;
/// Seconds between the Apple reference date (2001-01-01 UTC) and the Unix
/// epoch, the offset `NSDate` archives store their `NS.time` against.
pub const APPLE_EPOCH_OFFSET: f64 = 978_307_200.0;

/// One decoded archive value.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    /// `$null`, which the archiver writes for `nil`.
    Null,
    Bool(bool),
    Int(i64),
    Uint(u64),
    Real(f64),
    Str(String),
    Data(Vec<u8>),
    /// Seconds since the Unix epoch.
    Date(f64),
    Array(Vec<Value>),
    /// Keys sorted, so decoding is deterministic and comparable in tests.
    Dict(Vec<(String, Value)>),
    /// An object that carried a `$class` reference.
    Object {
        class: String,
        fields: Vec<(String, Value)>,
    },
}

impl Value {
    /// Looks a key up in a dictionary or in the fields of a decoded object.
    pub fn field(&self, key: &str) -> Option<&Value> {
        let entries = match self {
            Value::Dict(entries) => entries,
            Value::Object { fields, .. } => fields,
            _ => return None,
        };
        entries.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }

    /// The archived class name, for a decoded object.
    pub fn class_name(&self) -> Option<&str> {
        match self {
            Value::Object { class, .. } => Some(class),
            _ => None,
        }
    }

    /// The integer an `NSNumber`-shaped value carries, when it carries one.
    pub fn as_int(&self) -> Option<i64> {
        match self {
            Value::Int(v) => Some(*v),
            Value::Uint(v) => i64::try_from(*v).ok(),
            Value::Bool(v) => Some(i64::from(*v)),
            Value::Real(v) if v.is_finite() => Some(*v as i64),
            Value::Object { .. } | Value::Dict(_) => {
                if let Some(int) = self.field("NS.intval").and_then(Value::as_int) {
                    return Some(int);
                }
                if let Some(flag) = self.field("NS.boolval").and_then(Value::as_bool) {
                    return Some(i64::from(flag));
                }
                self.field("NS.dblval")
                    .and_then(Value::as_real)
                    .or_else(|| self.field("NS.fval").and_then(Value::as_real))
                    .filter(|value| value.is_finite())
                    .map(|value| value as i64)
            }
            _ => None,
        }
    }

    /// The boolean an `NSNumber`-shaped value carries, when it carries one.
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Value::Bool(v) => Some(*v),
            Value::Int(v) => Some(*v != 0),
            Value::Uint(v) => Some(*v != 0),
            Value::Real(v) => Some(*v != 0.0),
            Value::Object { .. } | Value::Dict(_) => {
                if let Some(flag) = self.field("NS.boolval").and_then(Value::as_bool) {
                    return Some(flag);
                }
                self.field("NS.intval")
                    .and_then(Value::as_int)
                    .map(|v| v != 0)
            }
            _ => None,
        }
    }

    /// The real number an `NSNumber`-shaped value carries, when it carries one.
    pub fn as_real(&self) -> Option<f64> {
        match self {
            Value::Real(v) => Some(*v),
            Value::Int(v) => Some(*v as f64),
            Value::Uint(v) => Some(*v as f64),
            Value::Bool(v) => Some(if *v { 1.0 } else { 0.0 }),
            Value::Object { .. } | Value::Dict(_) => self
                .field("NS.dblval")
                .and_then(Value::as_real)
                .or_else(|| self.field("NS.fval").and_then(Value::as_real))
                .or_else(|| {
                    self.field("NS.intval")
                        .and_then(Value::as_int)
                        .map(|v| v as f64)
                }),
            _ => None,
        }
    }
}

/// Why an archive could not be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArchiveError {
    TooLarge,
    Unreadable,
    NotDictionary,
    NotKeyedArchive,
    UnsupportedVersion(i64),
    MissingObjects,
    ObjectsNotArray,
    MissingTop,
    BadReference(u64),
    BadClassName,
    DepthLimit,
}

impl std::fmt::Display for ArchiveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ArchiveError::TooLarge => write!(f, "archive too large"),
            ArchiveError::Unreadable => write!(f, "not a property list"),
            ArchiveError::NotDictionary => write!(f, "top level is not a dictionary"),
            ArchiveError::NotKeyedArchive => write!(f, "$archiver is not NSKeyedArchiver"),
            ArchiveError::UnsupportedVersion(v) => write!(f, "$version {v} is not 100000"),
            ArchiveError::MissingObjects => write!(f, "$objects is missing"),
            ArchiveError::ObjectsNotArray => write!(f, "$objects is not an array"),
            ArchiveError::MissingTop => write!(f, "$top is missing"),
            ArchiveError::BadReference(index) => write!(f, "reference {index} is out of range"),
            ArchiveError::BadClassName => write!(f, "object $class does not name a class"),
            ArchiveError::DepthLimit => write!(f, "nesting exceeds {MAX_DEPTH}"),
        }
    }
}

/// Where a decoded value came from, for the class-substitution map: archives
/// name the class that wrote the object, and a caller may ask for another
/// class to stand in for it.
pub fn substitute_class(map: &HashMap<String, String>, archived: &str) -> String {
    map.get(archived)
        .cloned()
        .unwrap_or_else(|| archived.to_string())
}

/// Converts an archived `NSDate` (`NS.time`, seconds since 2001-01-01 UTC) to
/// seconds since the Unix epoch.
pub fn apple_time_to_unix(apple_time: f64) -> f64 {
    APPLE_EPOCH_OFFSET + apple_time
}

fn unix_seconds(time: &plist::Date) -> f64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    let system: SystemTime = (*time).into();
    match system.duration_since(UNIX_EPOCH) {
        Ok(after) => after.as_secs_f64(),
        Err(before) => -before.duration().as_secs_f64(),
    }
}

/// Reads an object reference.
///
/// A binary property list carries references as UIDs. Apple's XML property
/// list has no UID type, so the same reference is written as a one-entry
/// dictionary `{"CF$UID": n}`; `plist` surfaces that as an ordinary
/// dictionary, so both shapes are decoded here
/// (<https://developer.apple.com/documentation/foundation/nskeyedarchiver>).
fn uid_of(value: &Plist) -> Option<u64> {
    if let Some(uid) = value.as_uid() {
        return Some(uid.get());
    }
    if let Plist::Dictionary(dict) = value {
        if dict.len() == 1 {
            if let Some(inner) = dict.get("CF$UID") {
                return inner.as_unsigned_integer().or_else(|| {
                    inner
                        .as_signed_integer()
                        .and_then(|n| u64::try_from(n).ok())
                });
            }
        }
    }
    None
}

/// A parsed `NSKeyedArchiver` property list.
#[derive(Debug, Clone, PartialEq)]
pub struct KeyedArchive {
    objects: Vec<Plist>,
    /// `$top` entries, sorted by key.
    top: Vec<(String, Plist)>,
}

impl KeyedArchive {
    /// Parses an `NSKeyedArchiver` property list (binary or XML).
    pub fn parse(bytes: &[u8]) -> Result<KeyedArchive, ArchiveError> {
        if bytes.len() > MAX_ARCHIVE_BYTES {
            return Err(ArchiveError::TooLarge);
        }
        if bytes.is_empty() {
            return Err(ArchiveError::Unreadable);
        }
        let root = Plist::from_reader(std::io::Cursor::new(bytes))
            .map_err(|_| ArchiveError::Unreadable)?;
        let dict = match root {
            Plist::Dictionary(dict) => dict,
            _ => return Err(ArchiveError::NotDictionary),
        };
        match dict.get("$archiver") {
            Some(Plist::String(name)) if name == "NSKeyedArchiver" => {}
            _ => return Err(ArchiveError::NotKeyedArchive),
        }
        if let Some(version) = dict.get("$version") {
            let version = version
                .as_signed_integer()
                .ok_or(ArchiveError::Unreadable)?;
            if version != ARCHIVER_VERSION {
                return Err(ArchiveError::UnsupportedVersion(version));
            }
        }
        let objects = dict.get("$objects").ok_or(ArchiveError::MissingObjects)?;
        let objects = match objects {
            Plist::Array(items) => items.clone(),
            _ => return Err(ArchiveError::ObjectsNotArray),
        };
        if objects.len() > MAX_OBJECTS {
            return Err(ArchiveError::TooLarge);
        }
        let top = dict.get("$top").ok_or(ArchiveError::MissingTop)?;
        let top = match top {
            Plist::Dictionary(entries) => entries
                .iter()
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect::<Vec<_>>(),
            _ => return Err(ArchiveError::MissingTop),
        };
        let mut top = top;
        top.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(KeyedArchive { objects, top })
    }

    pub fn object_count(&self) -> usize {
        self.objects.len()
    }

    pub fn top_keys(&self) -> Vec<String> {
        self.top.iter().map(|(key, _)| key.clone()).collect()
    }

    /// The value of one `$top` entry.
    pub fn top(&self, key: &str) -> Result<Option<Value>, ArchiveError> {
        match self.top.iter().find(|(name, _)| name == key) {
            Some((_, value)) => self.resolve(value, 0).map(Some),
            None => Ok(None),
        }
    }

    /// The archived root object: `$top["root"]`, or the only `$top` entry.
    pub fn root(&self) -> Result<Value, ArchiveError> {
        if let Ok(Some(root)) = self.top("root") {
            return Ok(root);
        }
        match self.top.as_slice() {
            [(_, value)] => self.resolve(value, 0),
            [] => Err(ArchiveError::MissingTop),
            _ => Err(ArchiveError::MissingTop),
        }
    }

    /// One key of the root object, which is how `-decodeObjectForKey:` reads a
    /// `NSKeyedUnarchiver` opened with `-initForReadingWithData:`.
    pub fn root_field(&self, key: &str) -> Result<Option<Value>, ArchiveError> {
        let root = self.root()?;
        match &root {
            Value::Dict(entries)
            | Value::Object {
                fields: entries, ..
            } => Ok(entries
                .iter()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.clone())),
            _ => Ok(None),
        }
    }

    /// Resolves one property-list value, following `$objects` references.
    fn resolve(&self, value: &Plist, depth: usize) -> Result<Value, ArchiveError> {
        if depth > MAX_DEPTH {
            return Err(ArchiveError::DepthLimit);
        }
        // Every `NSKeyedArchiver` reference is a UID, or the `CF$UID`
        // dictionary an XML property list uses in its place.
        if let Some(index) = uid_of(value) {
            return self.object(index, depth + 1);
        }
        match value {
            Plist::Boolean(flag) => Ok(Value::Bool(*flag)),
            Plist::Integer(number) => Ok(match number.as_signed() {
                Some(signed) => Value::Int(signed),
                None => Value::Uint(number.as_unsigned().unwrap_or(0)),
            }),
            Plist::Real(number) => Ok(Value::Real(*number)),
            Plist::String(text) => Ok(if text == "$null" {
                Value::Null
            } else {
                Value::Str(text.clone())
            }),
            Plist::Data(bytes) => Ok(Value::Data(bytes.clone())),
            Plist::Date(date) => Ok(Value::Date(unix_seconds(date))),
            Plist::Array(items) => {
                let mut out = Vec::with_capacity(items.len().min(4096));
                for item in items {
                    out.push(self.resolve(item, depth + 1)?);
                }
                Ok(Value::Array(out))
            }
            Plist::Dictionary(entries) => {
                if entries.contains_key("$class") {
                    return self.object_body(entries, depth);
                }
                let mut out = Vec::with_capacity(entries.len());
                for (key, item) in entries {
                    out.push((key.clone(), self.resolve(item, depth + 1)?));
                }
                out.sort_by(|a, b| a.0.cmp(&b.0));
                Ok(Value::Dict(out))
            }
            _ => Ok(Value::Null),
        }
    }

    /// Resolves `$objects[index]`. Index 0 is the archiver's `"$null"` string,
    /// which stands for `nil`.
    fn object(&self, index: u64, depth: usize) -> Result<Value, ArchiveError> {
        if depth > MAX_DEPTH {
            return Err(ArchiveError::DepthLimit);
        }
        let Some(value) = self.objects.get(index as usize) else {
            return Err(ArchiveError::BadReference(index));
        };
        if index == 0 {
            return Ok(Value::Null);
        }
        match value {
            Plist::String(text) if text == "$null" => Ok(Value::Null),
            Plist::Dictionary(entries) if entries.contains_key("$class") => {
                self.object_body(entries, depth)
            }
            other => self.resolve(other, depth + 1),
        }
    }

    /// Decodes an encoded object: `$class` names its class, every other key is
    /// one of its encoded fields.
    fn object_body(
        &self,
        entries: &plist::Dictionary,
        depth: usize,
    ) -> Result<Value, ArchiveError> {
        let class_index = entries
            .get("$class")
            .and_then(uid_of)
            .ok_or(ArchiveError::BadClassName)?;
        let class_entry = self
            .objects
            .get(class_index as usize)
            .ok_or(ArchiveError::BadClassName)?;
        let class = match class_entry {
            Plist::Dictionary(class_dict) => class_dict
                .get("$classname")
                .and_then(|name| name.as_string())
                .ok_or(ArchiveError::BadClassName)?
                .to_string(),
            _ => return Err(ArchiveError::BadClassName),
        };
        let mut fields = Vec::with_capacity(entries.len().saturating_sub(1));
        for (key, item) in entries {
            if key == "$class" {
                continue;
            }
            fields.push((key.clone(), self.resolve(item, depth + 1)?));
        }
        fields.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(Value::Object { class, fields })
    }
}
// ---- core-end ----

#[derive(Clone, Copy, Debug, PartialEq)]
enum Number {
    Bool(bool),
    Int(i64),
    Real(f64),
}

impl Number {
    fn int(self) -> i64 {
        match self {
            Number::Bool(flag) => i64::from(flag),
            Number::Int(value) => value,
            Number::Real(value) => value as i64,
        }
    }

    fn real(self) -> f64 {
        match self {
            Number::Bool(flag) => {
                if flag {
                    1.0
                } else {
                    0.0
                }
            }
            Number::Int(value) => value as f64,
            Number::Real(value) => value,
        }
    }

    fn flag(self) -> bool {
        self.int() != 0
    }

    fn text(self) -> String {
        match self {
            // Apple prints `BOOL` numbers as 1 and 0.
            Number::Bool(flag) => i64::from(flag).to_string(),
            Number::Int(value) => value.to_string(),
            Number::Real(value) => format!("{value}"),
        }
    }
}

/// One `NSKeyedUnarchiver` opened with `-initForReadingWithData:`.
struct Reader {
    archive: KeyedArchive,
    secure: bool,
}

fn missing_log() -> &'static Mutex<MissingApiLog> {
    static LOG: OnceLock<Mutex<MissingApiLog>> = OnceLock::new();
    LOG.get_or_init(|| Mutex::new(MissingApiLog::new()))
}

fn numbers() -> &'static Mutex<HashMap<u64, Number>> {
    static NUMBERS: OnceLock<Mutex<HashMap<u64, Number>>> = OnceLock::new();
    NUMBERS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn readers() -> &'static Mutex<HashMap<u64, Reader>> {
    static READERS: OnceLock<Mutex<HashMap<u64, Reader>>> = OnceLock::new();
    READERS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn class_aliases() -> &'static Mutex<HashMap<String, String>> {
    static ALIASES: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    ALIASES.get_or_init(|| Mutex::new(HashMap::new()))
}

fn note_missing(class: Option<&str>, sel: &str, is_class_method: bool, a: &StubArgs) {
    let mut log = missing_log().lock().unwrap_or_else(|p| p.into_inner());
    let first = log.record_selector(class, sel, is_class_method, a.on_main_thread, a.call_site);
    if first {
        let summary = log.summary(MISSING_SUMMARY_TOP).replace('\n', " | ");
        eprintln!("[wineglass:missing-api] {summary}");
    }
}

fn log(message: String) {
    eprintln!("[wineglass:foundation-archive] {message}");
}

/// Materialises a decoded value as the Foundation object the guest can use.
/// Unsupported classes answer `nil` and are recorded as missing APIs.
fn materialize(
    g: &mut FrameworkState,
    aliases: &HashMap<String, String>,
    value: &Value,
    depth: usize,
    a: &StubArgs,
) -> u64 {
    if depth > MAX_DEPTH {
        log("decode stopped at the nesting limit".to_string());
        return 0;
    }
    match value {
        Value::Null => 0,
        Value::Bool(flag) => new_number(g, Number::Bool(*flag)),
        Value::Int(value) => new_number(g, Number::Int(*value)),
        Value::Uint(value) => match i64::try_from(*value) {
            Ok(signed) => new_number(g, Number::Int(signed)),
            Err(_) => new_number(g, Number::Real(*value as f64)),
        },
        Value::Real(value) => new_number(g, Number::Real(*value)),
        Value::Str(text) => g.ns_string(text.clone()),
        Value::Data(bytes) => {
            let object = g.objc.alloc_object("NSData");
            g.data_blobs.insert(object, bytes.clone());
            object
        }
        Value::Date(unix) => {
            let object = g.objc.alloc_object("NSDate");
            g.dates.insert(object, *unix);
            object
        }
        Value::Array(items) => {
            let object = g.objc.alloc_object("NSArray");
            let values = items
                .iter()
                .map(|item| materialize(g, aliases, item, depth + 1, a))
                .collect();
            g.arrays.insert(object, values);
            object
        }
        Value::Dict(entries) => {
            let object = g.objc.alloc_object("NSDictionary");
            let pairs = entries
                .iter()
                .map(|(key, item)| {
                    let key = g.ns_string(key.clone());
                    (key, materialize(g, aliases, item, depth + 1, a))
                })
                .collect();
            g.dictionaries.insert(object, pairs);
            object
        }
        Value::Object { class, fields } => {
            let name = substitute_class(aliases, class);
            materialize_object(g, aliases, &name, fields, depth, a)
        }
    }
}

fn materialize_object(
    g: &mut FrameworkState,
    aliases: &HashMap<String, String>,
    class: &str,
    fields: &[(String, Value)],
    depth: usize,
    a: &StubArgs,
) -> u64 {
    let field = |key: &str| {
        fields
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value)
    };
    match class {
        // `NSDate` archives `NS.time`, seconds since the Apple reference date.
        "NSDate" => match field("NS.time").and_then(Value::as_real) {
            Some(apple_time) => {
                let object = g.objc.alloc_object("NSDate");
                g.dates.insert(object, apple_time_to_unix(apple_time));
                object
            }
            None => 0,
        },
        // `NSData` archives `NS.data`; a mutable string or data may instead
        // carry raw `NS.bytes` (UTF-8 for strings).
        "NSData" | "NSMutableData" => match (field("NS.data"), field("NS.bytes")) {
            (Some(Value::Data(bytes)), _) | (_, Some(Value::Data(bytes))) => {
                let object = g.objc.alloc_object("NSData");
                g.data_blobs.insert(object, bytes.clone());
                object
            }
            _ => 0,
        },
        "NSString" | "NSMutableString" => match (field("NS.string"), field("NS.bytes")) {
            (Some(Value::Str(text)), _) => g.ns_string(text.clone()),
            (_, Some(Value::Data(bytes))) => match std::str::from_utf8(bytes) {
                Ok(text) => g.ns_string(text.to_string()),
                Err(_) => {
                    log("NS.bytes is not UTF-8".to_string());
                    0
                }
            },
            _ => 0,
        },
        "NSNumber" => match field("NS.number") {
            Some(value) => materialize(g, aliases, value, depth + 1, a),
            None => {
                if let Some(value) = field("NS.intval").and_then(Value::as_int) {
                    new_number(g, Number::Int(value))
                } else if let Some(value) = field("NS.boolval").and_then(Value::as_bool) {
                    new_number(g, Number::Bool(value))
                } else if let Some(value) = field("NS.dblval").and_then(Value::as_real) {
                    new_number(g, Number::Real(value))
                } else {
                    0
                }
            }
        },
        "NSArray" | "NSMutableArray" | "NSSet" | "NSMutableSet" | "NSOrderedSet" => {
            match field("NS.objects") {
                Some(Value::Array(items)) => {
                    let object = g.objc.alloc_object("NSArray");
                    let values = items
                        .iter()
                        .map(|item| materialize(g, aliases, item, depth + 1, a))
                        .collect();
                    g.arrays.insert(object, values);
                    object
                }
                _ => 0,
            }
        }
        "NSDictionary" | "NSMutableDictionary" => {
            let (Some(Value::Array(keys)), Some(Value::Array(values))) =
                (field("NS.keys"), field("NS.objects"))
            else {
                return 0;
            };
            if keys.len() != values.len() {
                log(format!(
                    "NSDictionary archive has {} keys and {} values",
                    keys.len(),
                    values.len()
                ));
                return 0;
            }
            let object = g.objc.alloc_object("NSDictionary");
            let pairs = keys
                .iter()
                .zip(values)
                .map(|(key, value)| {
                    let key = materialize(g, aliases, key, depth + 1, a);
                    (key, materialize(g, aliases, value, depth + 1, a))
                })
                .collect();
            g.dictionaries.insert(object, pairs);
            object
        }
        // `NSURL` archives `NS.relative` plus an optional `NS.base`.
        "NSURL" => {
            let Some(relative) = field("NS.relative").and_then(|value| match value {
                Value::Str(text) => Some(text.clone()),
                _ => None,
            }) else {
                return 0;
            };
            let raw = match field("NS.base").and_then(|value| match value {
                Value::Str(text) => Some(text.clone()),
                _ => None,
            }) {
                Some(base) if !base.is_empty() => format!("{base}{relative}"),
                _ => relative,
            };
            let object = g.objc.alloc_object("NSURL");
            g.urls.insert(object, raw);
            object
        }
        _ => {
            // A custom `NSCoding` class needs its `-initWithCoder:` run on guest
            // code, which this bridge does not do. Answer nil instead of a
            // half-built object and record the class, ranked by impact.
            note_missing(Some(CLASS), &format!("decodeOfClass:{class}"), false, a);
            0
        }
    }
}

fn new_number(g: &mut FrameworkState, value: Number) -> u64 {
    let object = g.objc.alloc_object("NSNumber");
    numbers()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(object, value);
    object
}

/// Parses the archive held by a live `NSData` object and answers its root.
fn decode(data_id: u64, g: &mut FrameworkState, a: &StubArgs) -> u64 {
    let parsed = {
        let Some(bytes) = g.data_blobs.get(&data_id) else {
            log(format!("decode of data {data_id:#x} that holds no bytes"));
            return 0;
        };
        KeyedArchive::parse(bytes)
    };
    let archive = match parsed {
        Ok(archive) => archive,
        Err(error) => {
            log(format!("{error}"));
            return 0;
        }
    };
    match archive.root() {
        Ok(root) => {
            let aliases = aliases_snapshot();
            materialize(g, &aliases, &root, 0, a)
        }
        Err(error) => {
            log(format!("root object: {error}"));
            0
        }
    }
}

fn aliases_snapshot() -> HashMap<String, String> {
    class_aliases()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone()
}

fn archived_data(g: &FrameworkState, object: u64) -> Option<u64> {
    g.data_blobs.contains_key(&object).then_some(object)
}

fn nserror(g: &mut FrameworkState, code: i64, description: String) -> u64 {
    let object = g.objc.alloc_object("NSError");
    g.errors.insert(object, (code, description));
    object
}

fn class_name_arg(g: &FrameworkState, handle: u64) -> Option<String> {
    g.objc
        .class_name_for_handle(handle)
        .map(|name| name.to_string())
}

/// One key of an open reader's root dictionary. `None` means the receiver was
/// never opened with `-initForReadingWithData:`.
fn reader_field(reader: u64, key: &str) -> Option<Result<Option<Value>, ArchiveError>> {
    let readers = readers().lock().unwrap_or_else(|p| p.into_inner());
    readers
        .get(&reader)
        .map(|entry| entry.archive.root_field(key))
}

/// Materialises one key of an open reader's root dictionary.
fn decode_key(g: &mut FrameworkState, reader: u64, key: &str, a: &StubArgs) -> u64 {
    let value = match reader_field(reader, key) {
        Some(Ok(value)) => value,
        Some(Err(error)) => {
            log(format!("decodeObjectForKey: {key}: {error}"));
            return 0;
        }
        None => {
            log(format!(
                "decode on {reader:#x} that was never opened for reading"
            ));
            return 0;
        }
    };
    let Some(value) = value else {
        return 0;
    };
    let aliases = aliases_snapshot();
    materialize(g, &aliases, &value, 0, a)
}

/// Reads one keyed value without materialising it, for the primitive decoders
/// and for the class-restricted decoder.
fn read_field(reader: u64, key: &str) -> Option<Value> {
    match reader_field(reader, key) {
        Some(Ok(value)) => value,
        Some(Err(error)) => {
            log(format!("decode {key}: {error}"));
            None
        }
        None => None,
    }
}

pub(super) fn class_message(
    g: &mut FrameworkState,
    class: &str,
    sel: &str,
    a: &StubArgs,
    mem: &mut GuestMemory,
) -> Option<StubOutcome> {
    if class != CLASS {
        return None;
    }
    let result = match sel {
        "unarchiveObjectWithData:" => match archived_data(g, a.args[2]) {
            Some(data) => decode(data, g, a),
            None => {
                log(format!(
                    "unarchiveObjectWithData: of {:#x} is not data",
                    a.args[2]
                ));
                0
            }
        },
        // `+unarchiveTopLevelObjectWithData:error:` answers nil and fills the
        // error out-parameter when the data is not a keyed archive.
        "unarchiveTopLevelObjectWithData:error:" => {
            let parsed = match archived_data(g, a.args[2]) {
                Some(data) => {
                    KeyedArchive::parse(g.data_blobs.get(&data).map(Vec::as_slice).unwrap_or(&[]))
                }
                None => Err(ArchiveError::NotDictionary),
            };
            match parsed {
                Ok(archive) => match archive.root() {
                    Ok(root) => {
                        let aliases = aliases_snapshot();
                        materialize(g, &aliases, &root, 0, a)
                    }
                    Err(error) => {
                        log(format!("unarchiveTopLevelObjectWithData: {error}"));
                        let error = nserror(g, 4864, error.to_string());
                        if a.args[3] != 0 {
                            let _ = mem.write_u64(a.args[3], error);
                        }
                        0
                    }
                },
                Err(error) => {
                    log(format!("unarchiveTopLevelObjectWithData: {error}"));
                    let error = nserror(g, 4864, error.to_string());
                    if a.args[3] != 0 {
                        let _ = mem.write_u64(a.args[3], error);
                    }
                    0
                }
            }
        }
        "unarchiveObjectWithFile:" => {
            let path = match super::bundle_file_manager::path_string(g, a, mem, a.args[2]) {
                Some(path) => path.into_owned(),
                None => {
                    log("unarchiveObjectWithFile: without a readable path".to_string());
                    return Some(StubOutcome::Return(0));
                }
            };
            let parsed = match g
                .container
                .as_ref()
                .and_then(|container| super::nsdata_storage::read(container, &path))
            {
                Some(bytes) => KeyedArchive::parse(&bytes),
                None => {
                    log(format!("unarchiveObjectWithFile: {path} is not readable"));
                    return Some(StubOutcome::Return(0));
                }
            };
            match parsed {
                Ok(archive) => match archive.root() {
                    Ok(root) => {
                        let aliases = aliases_snapshot();
                        materialize(g, &aliases, &root, 0, a)
                    }
                    Err(error) => {
                        log(format!("unarchiveObjectWithFile: {path}: {error}"));
                        0
                    }
                },
                Err(error) => {
                    log(format!("unarchiveObjectWithFile: {path}: {error}"));
                    0
                }
            }
        }
        // `+setClass:forClassName:` makes a later decode build the substitute
        // class for objects the archive recorded under `forClassName`.
        "setClass:forClassName:" => {
            let replacement = class_name_arg(g, a.args[2]);
            let archived = g.get_string(a.args[3]).map(|name| name.to_string());
            match (replacement, archived) {
                (Some(replacement), Some(archived)) => {
                    class_aliases()
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .insert(archived, replacement);
                }
                _ => log("setClass:forClassName: without two class names".to_string()),
            }
            0
        }
        _ => {
            note_missing(Some(CLASS), sel, true, a);
            return None;
        }
    };
    Some(StubOutcome::Return(result))
}

pub(super) fn instance_message(
    g: &mut FrameworkState,
    object: u64,
    sel: &str,
    a: &StubArgs,
    mem: &mut GuestMemory,
) -> Option<StubOutcome> {
    if g.objc.object_class(object) == Some(CLASS) {
        return reader_message(g, object, sel, a, mem);
    }
    let number = numbers()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(&object)
        .copied()?;
    let outcome = match sel {
        "intValue" | "integerValue" | "longValue" | "longLongValue" => {
            StubOutcome::Return(number.int() as u64)
        }
        "boolValue" => StubOutcome::Return(u64::from(number.flag())),
        "doubleValue" => StubOutcome::ReturnFloat(number.real().to_bits()),
        "stringValue" | "description" => StubOutcome::Return(g.ns_string(number.text())),
        _ => return None,
    };
    Some(outcome)
}

fn reader_message(
    g: &mut FrameworkState,
    reader: u64,
    sel: &str,
    a: &StubArgs,
    mem: &mut GuestMemory,
) -> Option<StubOutcome> {
    let value = match sel {
        "initForReadingWithData:" => {
            let parsed = match archived_data(g, a.args[2]) {
                Some(data) => {
                    KeyedArchive::parse(g.data_blobs.get(&data).map(Vec::as_slice).unwrap_or(&[]))
                }
                None => {
                    log(format!(
                        "initForReadingWithData: of {:#x} is not data",
                        a.args[2]
                    ));
                    return Some(StubOutcome::Return(0));
                }
            };
            match parsed {
                Ok(archive) => {
                    readers().lock().unwrap_or_else(|p| p.into_inner()).insert(
                        reader,
                        Reader {
                            archive,
                            secure: false,
                        },
                    );
                    reader
                }
                Err(error) => {
                    log(format!("initForReadingWithData: {error}"));
                    0
                }
            }
        }
        "decodeObjectForKey:" => {
            let key = g.resolve_string_arg(a.args[2], mem);
            decode_key(g, reader, &key, a)
        }
        // The class argument narrows what the archive may hold; a value of
        // another class answers nil, as the documented decoder does.
        "decodeObjectOfClass:forKey:" => {
            let key = g.resolve_string_arg(a.args[3], mem);
            let requested = class_name_arg(g, a.args[2]);
            match read_field(reader, &key) {
                Some(value) => {
                    if let (Some(requested), Some(archived)) =
                        (requested.as_deref(), value.class_name())
                    {
                        let aliases = aliases_snapshot();
                        let archived = substitute_class(&aliases, archived);
                        if archived != requested {
                            log(format!(
                                "decodeObjectOfClass:{requested} forKey:{key} found {archived}"
                            ));
                            return Some(StubOutcome::Return(0));
                        }
                    }
                    let aliases = aliases_snapshot();
                    materialize(g, &aliases, &value, 0, a)
                }
                None => 0,
            }
        }
        // The `NSSet` of permitted classes is not modelled, so the archive is
        // decoded without that restriction rather than refusing real data; the
        // gap stays visible in the log.
        "decodeObjectOfClasses:forKey:" => {
            let key = g.resolve_string_arg(a.args[3], mem);
            log(format!(
                "decodeObjectOfClasses:forKey:{key} decoded without a class filter"
            ));
            decode_key(g, reader, &key, a)
        }
        "decodeIntegerForKey:" | "decodeInt64ForKey:" | "decodeInt32ForKey:" => {
            let key = g.resolve_string_arg(a.args[2], mem);
            read_field(reader, &key)
                .and_then(|value| value.as_int())
                .unwrap_or(0) as u64
        }
        "decodeBoolForKey:" => {
            let key = g.resolve_string_arg(a.args[2], mem);
            u64::from(
                read_field(reader, &key)
                    .and_then(|value| value.as_bool())
                    .unwrap_or(false),
            )
        }
        "decodeDoubleForKey:" => {
            let key = g.resolve_string_arg(a.args[2], mem);
            let value = read_field(reader, &key)
                .and_then(|value| value.as_real())
                .unwrap_or(0.0);
            return Some(StubOutcome::ReturnFloat(value.to_bits()));
        }
        "containsValueForKey:" => {
            let key = g.resolve_string_arg(a.args[2], mem);
            u64::from(read_field(reader, &key).is_some())
        }
        "finishDecoding" => {
            readers()
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&reader);
            0
        }
        "setRequiresSecureCoding:" => {
            let secure = a.args[2] != 0;
            if let Some(entry) = readers()
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get_mut(&reader)
            {
                entry.secure = secure;
            }
            0
        }
        "requiresSecureCoding" => {
            let secure = readers()
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(&reader)
                .is_some_and(|entry| entry.secure);
            u64::from(secure)
        }
        // A keyed archive is always read through keys, and no decision this
        // module makes consults a delegate.
        "allowsKeyedCoding" => 1,
        "setDelegate:" => 0,
        "delegate" => 0,
        _ => {
            note_missing(Some(CLASS), sel, false, a);
            return None;
        }
    };
    Some(StubOutcome::Return(value))
}

#[cfg(test)]
mod core_tests {
    use super::*;

    fn uid(value: u64) -> Plist {
        Plist::Uid(plist::Uid::new(value))
    }

    fn dictionary(entries: Vec<(&str, Plist)>) -> Plist {
        let mut dict = plist::Dictionary::new();
        for (key, value) in entries {
            dict.insert(key.to_string(), value);
        }
        Plist::Dictionary(dict)
    }

    /// An archive with `$objects` and `$top` in the documented layout.
    fn archive(objects: Vec<Plist>, top: Vec<(&str, Plist)>) -> Vec<u8> {
        let root = dictionary(vec![
            ("$archiver", Plist::String("NSKeyedArchiver".into())),
            ("$version", Plist::Integer(100_000.into())),
            ("$objects", Plist::Array(objects)),
            ("$top", dictionary(top)),
        ]);
        let mut bytes = Vec::new();
        root.to_writer_binary(&mut bytes)
            .expect("writes a binary plist");
        bytes
    }

    #[test]
    fn binary_archive_resolves_strings_numbers_and_nesting() {
        let bytes = archive(
            vec![
                Plist::String("$null".into()),
                Plist::String("Game".into()),
                Plist::Integer(7.into()),
                Plist::Real(1.5),
                Plist::Array(vec![uid(1), uid(2)]),
                dictionary(vec![("name", uid(1)), ("level", uid(2)), ("list", uid(4))]),
            ],
            vec![("root", uid(5))],
        );
        let parsed = KeyedArchive::parse(&bytes).expect("parses");
        assert_eq!(parsed.object_count(), 6);
        let root = parsed.root().expect("root resolves");
        assert_eq!(
            root,
            Value::Dict(vec![
                ("level".into(), Value::Int(7)),
                (
                    "list".into(),
                    Value::Array(vec![Value::Str("Game".into()), Value::Int(7)])
                ),
                ("name".into(), Value::Str("Game".into())),
            ])
        );
        assert_eq!(root.field("level").and_then(Value::as_int), Some(7));
        assert_eq!(root.field("level").and_then(Value::as_real), Some(7.0));
    }

    #[test]
    fn null_object_and_null_string_decode_to_nil() {
        let bytes = archive(
            vec![
                Plist::String("$null".into()),
                dictionary(vec![("a", uid(0))]),
            ],
            vec![("root", uid(1))],
        );
        let parsed = KeyedArchive::parse(&bytes).expect("parses");
        assert_eq!(
            parsed.root().expect("root resolves"),
            Value::Dict(vec![("a".into(), Value::Null)])
        );
        assert_eq!(
            parsed.top("root").expect("top reads"),
            Some(Value::Dict(vec![("a".into(), Value::Null)]))
        );
        assert_eq!(parsed.top("absent").expect("top reads"), None);
    }

    #[test]
    fn nsdate_archive_keeps_apple_time_and_converts_to_unix() {
        let bytes = archive(
            vec![
                Plist::String("$null".into()),
                dictionary(vec![("$classname", Plist::String("NSDate".into()))]),
                dictionary(vec![("$class", uid(1)), ("NS.time", Plist::Real(0.0))]),
            ],
            vec![("root", uid(2))],
        );
        let parsed = KeyedArchive::parse(&bytes).expect("parses");
        let root = parsed.root().expect("root resolves");
        assert_eq!(root.class_name(), Some("NSDate"));
        let apple_time = root.field("NS.time").and_then(Value::as_real).unwrap();
        assert_eq!(apple_time_to_unix(apple_time), APPLE_EPOCH_OFFSET);
        // 2026-12-20T20:00:00Z is 820_000_000 seconds after the Apple epoch.
        assert_eq!(apple_time_to_unix(820_000_000.0), 1_798_307_200.0);
    }

    #[test]
    fn nsdata_and_nsstring_archives_keep_their_payload() {
        let bytes = archive(
            vec![
                Plist::String("$null".into()),
                dictionary(vec![("$classname", Plist::String("NSData".into()))]),
                dictionary(vec![
                    ("$class", uid(1)),
                    ("NS.data", Plist::Data(vec![1, 2, 3])),
                ]),
                dictionary(vec![("$classname", Plist::String("NSString".into()))]),
                dictionary(vec![
                    ("$class", uid(3)),
                    ("NS.string", Plist::String("save".into())),
                ]),
            ],
            vec![("root", uid(2)), ("name", uid(4))],
        );
        let parsed = KeyedArchive::parse(&bytes).expect("parses");
        assert_eq!(
            parsed.root().expect("root resolves"),
            Value::Object {
                class: "NSData".into(),
                fields: vec![("NS.data".into(), Value::Data(vec![1, 2, 3]))],
            }
        );
        assert_eq!(
            parsed.top("name").expect("top reads"),
            Some(Value::Object {
                class: "NSString".into(),
                fields: vec![("NS.string".into(), Value::Str("save".into()))],
            })
        );
    }

    #[test]
    fn custom_class_object_keeps_class_name_and_fields() {
        let bytes = archive(
            vec![
                Plist::String("$null".into()),
                dictionary(vec![
                    ("$classname", Plist::String("PlayerState".into())),
                    // `$classes` is the informational hierarchy; it is ignored.
                    (
                        "$classes",
                        Plist::Array(vec![
                            Plist::String("PlayerState".into()),
                            Plist::String("NSObject".into()),
                        ]),
                    ),
                ]),
                dictionary(vec![
                    ("$class", uid(1)),
                    ("health", Plist::Integer(3.into())),
                ]),
            ],
            vec![("root", uid(2))],
        );
        let parsed = KeyedArchive::parse(&bytes).expect("parses");
        let root = parsed.root().expect("root resolves");
        assert_eq!(root.class_name(), Some("PlayerState"));
        assert_eq!(root.field("health").and_then(Value::as_int), Some(3));
        assert_eq!(root.field("$classes"), None);
    }

    #[test]
    fn reader_decodes_one_root_dictionary_key() {
        let bytes = archive(
            vec![
                Plist::String("$null".into()),
                Plist::Integer(42.into()),
                Plist::String("Ada".into()),
                dictionary(vec![("score", uid(1)), ("name", uid(2))]),
            ],
            vec![("root", uid(3))],
        );
        let parsed = KeyedArchive::parse(&bytes).expect("parses");
        assert_eq!(
            parsed.root_field("score").expect("reads"),
            Some(Value::Int(42))
        );
        assert_eq!(parsed.root_field("absent").expect("reads"), None);
        assert_eq!(parsed.top_keys(), vec!["root".to_string()]);
    }

    #[test]
    fn primitive_views_read_the_archived_primitive_shapes() {
        let bytes = archive(
            vec![
                Plist::String("$null".into()),
                dictionary(vec![("NS.intval", Plist::Integer(9.into()))]),
                dictionary(vec![("NS.boolval", Plist::Boolean(true))]),
                dictionary(vec![("NS.dblval", Plist::Real(2.5))]),
                dictionary(vec![("i", uid(1)), ("b", uid(2)), ("d", uid(3))]),
            ],
            vec![("root", uid(4))],
        );
        let parsed = KeyedArchive::parse(&bytes).expect("parses");
        let root = parsed.root().expect("root resolves");
        assert_eq!(root.field("i").and_then(Value::as_int), Some(9));
        assert_eq!(root.field("b").and_then(Value::as_bool), Some(true));
        assert_eq!(root.field("d").and_then(Value::as_real), Some(2.5));
        assert_eq!(root.field("b").and_then(Value::as_int), Some(1));
        assert_eq!(root.field("i").and_then(Value::as_bool), Some(true));
        // A string payload is not a number, so the typed readers answer None and
        // the callers fall back to the documented 0 / NO / 0.0.
        assert_eq!(Value::Str("9".into()).as_int(), None);
    }

    #[test]
    fn xml_keyed_archive_resolves_cf_uid_references() {
        // An XML property list has no UID type, so a keyed archive writes every
        // object reference as {"CF$UID": n} instead of a binary UID. Both forms
        // have to resolve to the same objects.
        let xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>$archiver</key><string>NSKeyedArchiver</string>
  <key>$version</key><integer>100000</integer>
  <key>$objects</key>
  <array>
    <string>$null</string>
    <string>xml</string>
    <dict>
      <key>name</key>
      <dict><key>CF$UID</key><integer>1</integer></dict>
    </dict>
  </array>
  <key>$top</key>
  <dict>
    <key>root</key>
    <dict><key>CF$UID</key><integer>2</integer></dict>
  </dict>
</dict>
</plist>"#;
        let parsed = KeyedArchive::parse(xml).expect("parses");
        let root = parsed.root().expect("root resolves");
        assert_eq!(root.field("name"), Some(&Value::Str("xml".into())));
        // A one-entry CF$UID dictionary is a reference; anything else is not.
        let reference = dictionary(vec![("CF$UID", Plist::Integer(2.into()))]);
        assert_eq!(uid_of(&reference), Some(2));
        assert_eq!(uid_of(&Plist::String("2".into())), None);
        assert_eq!(
            uid_of(&dictionary(vec![("other", Plist::Integer(2.into()))])),
            None
        );
    }

    #[test]
    fn wrong_archiver_and_bad_layout_are_rejected() {
        let wrong = dictionary(vec![
            ("$archiver", Plist::String("NSKeyedUnarchiver".into())),
            (
                "$objects",
                Plist::Array(vec![Plist::String("$null".into())]),
            ),
            ("$top", dictionary(vec![("root", uid(0))])),
        ]);
        let mut bytes = Vec::new();
        wrong.to_writer_binary(&mut bytes).expect("writes");
        assert_eq!(
            KeyedArchive::parse(&bytes),
            Err(ArchiveError::NotKeyedArchive)
        );

        let no_objects = dictionary(vec![
            ("$archiver", Plist::String("NSKeyedArchiver".into())),
            ("$top", dictionary(vec![("root", uid(0))])),
        ]);
        let mut bytes = Vec::new();
        no_objects.to_writer_binary(&mut bytes).expect("writes");
        assert_eq!(
            KeyedArchive::parse(&bytes),
            Err(ArchiveError::MissingObjects)
        );

        let future = dictionary(vec![
            ("$archiver", Plist::String("NSKeyedArchiver".into())),
            ("$version", Plist::Integer(200_000.into())),
            (
                "$objects",
                Plist::Array(vec![Plist::String("$null".into())]),
            ),
            ("$top", dictionary(vec![("root", uid(0))])),
        ]);
        let mut bytes = Vec::new();
        future.to_writer_binary(&mut bytes).expect("writes");
        assert_eq!(
            KeyedArchive::parse(&bytes),
            Err(ArchiveError::UnsupportedVersion(200_000))
        );

        assert_eq!(
            KeyedArchive::parse(b"not a property list"),
            Err(ArchiveError::Unreadable)
        );
        assert_eq!(KeyedArchive::parse(b""), Err(ArchiveError::Unreadable));
    }

    #[test]
    fn object_reference_out_of_range_is_an_error() {
        let bytes = archive(vec![Plist::String("$null".into())], vec![("root", uid(9))]);
        let parsed = KeyedArchive::parse(&bytes).expect("parses");
        assert_eq!(parsed.root(), Err(ArchiveError::BadReference(9)));
    }

    #[test]
    fn self_referential_archive_stops_at_the_depth_limit() {
        let bytes = archive(
            vec![Plist::String("$null".into()), Plist::Array(vec![uid(1)])],
            vec![("root", uid(1))],
        );
        let parsed = KeyedArchive::parse(&bytes).expect("parses");
        assert_eq!(parsed.root(), Err(ArchiveError::DepthLimit));
    }

    #[test]
    fn class_substitution_maps_archived_names() {
        let mut map = HashMap::new();
        map.insert("OldPlayer".to_string(), "NewPlayer".to_string());
        assert_eq!(substitute_class(&map, "OldPlayer"), "NewPlayer");
        assert_eq!(substitute_class(&map, "NSData"), "NSData");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::install_framework_stubs;
    use std::sync::Arc;

    fn args(a2: u64, a3: u64) -> StubArgs<'static> {
        StubArgs {
            name: "objc_msgSend",
            args: [0, 0, a2, a3, 0, 0, 0, 0],
            fp: [0; 8],
            call_site: 0x1000,
            guest_pc: 0,
            on_main_thread: true,
            sp: 0,
            all_regs: [0; 31],
            addr_names: Arc::new(Default::default()),
        }
    }

    fn returned(outcome: Option<StubOutcome>) -> u64 {
        match outcome {
            Some(StubOutcome::Return(value)) => value,
            other => panic!("expected a value, got {other:?}"),
        }
    }

    fn uid(value: u64) -> Plist {
        Plist::Uid(plist::Uid::new(value))
    }

    fn dictionary(entries: Vec<(&str, Plist)>) -> Plist {
        let mut dict = plist::Dictionary::new();
        for (key, value) in entries {
            dict.insert(key.to_string(), value);
        }
        Plist::Dictionary(dict)
    }

    /// A save file shaped like `NSKeyedArchiver` output: a root dictionary with
    /// a name, a score, some data and a date.
    fn save_archive() -> Vec<u8> {
        let root = dictionary(vec![
            ("$archiver", Plist::String("NSKeyedArchiver".into())),
            ("$version", Plist::Integer(100_000.into())),
            (
                "$objects",
                Plist::Array(vec![
                    Plist::String("$null".into()),
                    Plist::String("Ada".into()),
                    Plist::Integer(42.into()),
                    Plist::Data(vec![7, 8, 9]),
                    dictionary(vec![("$classname", Plist::String("NSDate".into()))]),
                    dictionary(vec![("$class", uid(4)), ("NS.time", Plist::Real(0.0))]),
                    dictionary(vec![
                        ("name", uid(1)),
                        ("score", uid(2)),
                        ("blob", uid(3)),
                        ("when", uid(5)),
                    ]),
                ]),
            ),
            ("$top", dictionary(vec![("root", uid(6))])),
        ]);
        let mut bytes = Vec::new();
        root.to_writer_binary(&mut bytes).expect("writes");
        bytes
    }

    fn data_object(g: &mut FrameworkState, bytes: Vec<u8>) -> u64 {
        let object = g.objc.alloc_object("NSData");
        g.data_blobs.insert(object, bytes);
        object
    }

    #[test]
    fn unarchive_object_with_data_answers_the_root_dictionary() {
        let mut g = FrameworkState::new();
        let mut mem = GuestMemory::default();
        let data = data_object(&mut g, save_archive());
        let a = args(data, 0);
        let root = returned(class_message(
            &mut g,
            CLASS,
            "unarchiveObjectWithData:",
            &a,
            &mut mem,
        ));
        assert_ne!(root, 0);
        let pairs = g
            .dictionaries
            .get(&root)
            .expect("root is a dictionary")
            .clone();
        let value = |key: &str| {
            pairs
                .iter()
                .find(|(k, _)| g.strings.get(k).map(String::as_str) == Some(key))
                .map(|(_, v)| *v)
                .unwrap_or(0)
        };
        assert_eq!(
            g.strings.get(&value("name")).map(String::as_str),
            Some("Ada")
        );
        assert_eq!(number_of(&g, value("score")), Some(Number::Int(42)));
        assert_eq!(
            g.data_blobs.get(&value("blob")).map(Vec::as_slice),
            Some([7u8, 8, 9].as_slice())
        );
        assert_eq!(g.dates.get(&value("when")), Some(&APPLE_EPOCH_OFFSET));
    }

    fn number_of(g: &FrameworkState, object: u64) -> Option<Number> {
        assert_eq!(g.objc.object_class(object), Some("NSNumber"));
        numbers()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&object)
            .copied()
    }

    #[test]
    fn unarchive_top_level_with_error_reports_a_bad_archive() {
        let mut g = FrameworkState::new();
        let mut mem = GuestMemory::default();
        let scratch = mem.allocate_scratch(8).expect("scratch");
        let data = data_object(&mut g, b"not a plist".to_vec());
        let a = args(data, scratch);
        assert_eq!(
            returned(class_message(
                &mut g,
                CLASS,
                "unarchiveTopLevelObjectWithData:error:",
                &a,
                &mut mem
            )),
            0
        );
        let error = mem.read_u64(scratch).expect("error is written");
        assert_ne!(error, 0);
        assert_eq!(g.objc.object_class(error), Some("NSError"));
        assert!(g.errors.contains_key(&error));
    }

    #[test]
    fn reader_decodes_objects_primitives_and_presence() {
        let mut g = FrameworkState::new();
        let mut mem = GuestMemory::default();
        let data = data_object(&mut g, save_archive());
        let reader = g.objc.alloc_object(CLASS);

        let a = args(data, 0);
        assert_eq!(
            returned(instance_message(
                &mut g,
                reader,
                "initForReadingWithData:",
                &a,
                &mut mem
            )),
            reader
        );

        let name_key = g.ns_string("name".to_string());
        let a = args(name_key, 0);
        let name = returned(instance_message(
            &mut g,
            reader,
            "decodeObjectForKey:",
            &a,
            &mut mem,
        ));
        assert_eq!(g.strings.get(&name).map(String::as_str), Some("Ada"));

        let score_key = g.ns_string("score".to_string());
        let a = args(score_key, 0);
        assert_eq!(
            returned(instance_message(
                &mut g,
                reader,
                "decodeInt64ForKey:",
                &a,
                &mut mem
            )),
            42
        );

        let missing_key = g.ns_string("absent".to_string());
        let a = args(missing_key, 0);
        assert_eq!(
            returned(instance_message(
                &mut g,
                reader,
                "containsValueForKey:",
                &a,
                &mut mem
            )),
            0
        );
        assert_eq!(
            returned(instance_message(
                &mut g,
                reader,
                "decodeBoolForKey:",
                &a,
                &mut mem
            )),
            0
        );
        assert_eq!(
            returned(instance_message(
                &mut g,
                reader,
                "decodeObjectForKey:",
                &a,
                &mut mem
            )),
            0
        );

        let secure = args(1, 0);
        assert_eq!(
            returned(instance_message(
                &mut g,
                reader,
                "setRequiresSecureCoding:",
                &secure,
                &mut mem
            )),
            0
        );
        assert_eq!(
            returned(instance_message(
                &mut g,
                reader,
                "requiresSecureCoding",
                &secure,
                &mut mem
            )),
            1
        );
        assert_eq!(
            returned(instance_message(
                &mut g,
                reader,
                "allowsKeyedCoding",
                &secure,
                &mut mem
            )),
            1
        );
        assert_eq!(
            returned(instance_message(
                &mut g,
                reader,
                "finishDecoding",
                &secure,
                &mut mem
            )),
            0
        );
        assert_eq!(
            returned(instance_message(
                &mut g,
                reader,
                "containsValueForKey:",
                &a,
                &mut mem
            )),
            0
        );
    }

    #[test]
    fn unsupported_class_decodes_to_nil_and_is_recorded() {
        let mut g = FrameworkState::new();
        let mut mem = GuestMemory::default();
        let root = dictionary(vec![
            ("$archiver", Plist::String("NSKeyedArchiver".into())),
            ("$version", Plist::Integer(100_000.into())),
            (
                "$objects",
                Plist::Array(vec![
                    Plist::String("$null".into()),
                    dictionary(vec![("$classname", Plist::String("CustomState".into()))]),
                    dictionary(vec![("$class", uid(1)), ("hp", Plist::Integer(1.into()))]),
                ]),
            ),
            ("$top", dictionary(vec![("root", uid(2))])),
        ]);
        let mut bytes = Vec::new();
        root.to_writer_binary(&mut bytes).expect("writes");
        let data = data_object(&mut g, bytes);
        let a = args(data, 0);
        assert_eq!(
            returned(class_message(
                &mut g,
                CLASS,
                "unarchiveObjectWithData:",
                &a,
                &mut mem
            )),
            0
        );
        let log = missing_log().lock().unwrap_or_else(|p| p.into_inner());
        assert!(log
            .ranked()
            .iter()
            .any(|entry| entry.name.contains("CustomState")));
    }

    #[test]
    fn number_selectors_answer_the_archived_value() {
        let mut g = FrameworkState::new();
        let mut mem = GuestMemory::default();
        let number = new_number(&mut g, Number::Int(-7));
        let a = args(0, 0);
        assert_eq!(
            returned(instance_message(&mut g, number, "intValue", &a, &mut mem)) as i64,
            -7
        );
        assert_eq!(
            returned(instance_message(&mut g, number, "boolValue", &a, &mut mem)),
            1
        );
        assert_eq!(
            instance_message(&mut g, number, "doubleValue", &a, &mut mem),
            Some(StubOutcome::ReturnFloat((-7.0f64).to_bits()))
        );
        let flag = new_number(&mut g, Number::Bool(false));
        assert_eq!(
            returned(instance_message(&mut g, flag, "intValue", &a, &mut mem)),
            0
        );
        let real = new_number(&mut g, Number::Real(2.5));
        assert_eq!(
            instance_message(&mut g, real, "doubleValue", &a, &mut mem),
            Some(StubOutcome::ReturnFloat(2.5f64.to_bits()))
        );
    }

    /// Drives the real `objc_msgSend` dispatch installed by
    /// `install_framework_stubs`, so this covers the wiring and not only the
    /// module's own entry points.
    fn dispatch(
        registry: &wineglass_runtime::stubs::StubRegistry,
        receiver: u64,
        selector: u64,
        a2: u64,
        a3: u64,
        mem: &mut GuestMemory,
    ) -> StubOutcome {
        let handler = registry
            .registered_handler("objc_msgSend")
            .expect("objc_msgSend is installed");
        let a = StubArgs {
            name: "objc_msgSend",
            args: [receiver, selector, a2, a3, 0, 0, 0, 0],
            fp: [0; 8],
            call_site: 0x1000,
            guest_pc: 0,
            on_main_thread: true,
            sp: 0,
            all_regs: [0; 31],
            addr_names: Arc::new(Default::default()),
        };
        let mut out = Vec::new();
        let mut handler = handler.lock().unwrap_or_else(|p| p.into_inner());
        (&mut *handler)(&a, mem, &mut out)
    }

    #[test]
    fn unarchive_through_the_registered_dispatch_answers_a_dictionary() {
        use std::sync::Mutex;
        use wineglass_runtime::stubs::StubRegistry;

        let state = Arc::new(Mutex::new(FrameworkState::new()));
        let mut registry = StubRegistry::new();
        install_framework_stubs(&mut registry, state.clone());

        let (class, selector, data) = {
            let mut g = state.lock().unwrap();
            let data = g.objc.alloc_object("NSData");
            g.data_blobs.insert(data, save_archive());
            let _ = g.objc.alloc_object(CLASS);
            let class = g.objc.class_handle(CLASS).expect("class handle");
            let selector = g.objc.intern_selector("unarchiveObjectWithData:");
            (class, selector, data)
        };
        let mut mem = GuestMemory::default();
        let root = match dispatch(&registry, class, selector, data, 0, &mut mem) {
            StubOutcome::Return(value) => value,
            other => panic!("expected a value, got {other:?}"),
        };
        assert_ne!(root, 0);
        let g = state.lock().unwrap();
        assert_eq!(g.objc.object_class(root), Some("NSDictionary"));
        let pairs = g.dictionaries.get(&root).expect("root dictionary");
        assert_eq!(pairs.len(), 4);
    }

    #[test]
    fn unsupported_class_selector_is_ranked_in_the_shared_missing_log() {
        use std::sync::Mutex;
        use wineglass_runtime::stubs::StubRegistry;

        let state = Arc::new(Mutex::new(FrameworkState::new()));
        let mut registry = StubRegistry::new();
        install_framework_stubs(&mut registry, state.clone());
        let (class, selector) = {
            let mut g = state.lock().unwrap();
            let _ = g.objc.alloc_object(CLASS);
            let class = g.objc.class_handle(CLASS).expect("class handle");
            let selector = g.objc.intern_selector("archivedDataWithRootObject:");
            (class, selector)
        };
        let mut mem = GuestMemory::default();
        let _ = dispatch(&registry, class, selector, 0, 0, &mut mem);
        let log = missing_log().lock().unwrap_or_else(|p| p.into_inner());
        assert!(log
            .ranked()
            .iter()
            .any(|entry| entry.name.contains("archivedDataWithRootObject:")));
    }
}
