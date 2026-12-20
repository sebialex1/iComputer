//! NSKeyedArchiver: encodes an object graph into a keyed archive.
//!
//! Documented semantics implemented here (Apple `NSKeyedArchiver` / `NSCoder`):
//! `+archivedDataWithRootObject:`,
//! `+archivedDataWithRootObject:requiringSecureCoding:error:`,
//! `-init`, `-initRequiringSecureCoding:`, `-initForWritingWithMutableData:`,
//! `-requiresSecureCoding` / `-setRequiresSecureCoding:`,
//! `-outputFormat` / `-setOutputFormat:`,
//! `-encodeObject:forKey:`, `-encodeConditionalObject:forKey:`,
//! the `-encode<Scalar>:forKey:` family
//! (`integer`/`int`/`int32`/`int64`/`bool`/`float`/`double`/`bytes:length:`),
//! `-finishEncoding` and `-encodedData`.
//!
//! Archive layout is the documented keyed-archive property list: `$version`
//! 100000, `$archiver` "NSKeyedArchiver", `$top` (key -> UID) and `$objects`
//! (index 0 is `$null`). Instances carry `$class` -> UID of a
//! `$classname`/`$classes` dictionary; Foundation types encode with
//! `NS.objects` (arrays), `NS.keys` + `NS.objects` (dictionaries), `NS.string`
//! (strings), `NS.data` (data) and `NS.time` (dates, seconds since 2001-01-01).
//! Values produced by the `-encode<Scalar>:forKey:` family live directly in
//! `$objects` as plain plist scalars, which the format allows for numbers.
//!
//! Anything outside that set (notably a guest class that implements
//! `encodeWithCoder:`, which would need guest code to run re-entrantly from a
//! stub) is refused: the archive fails, `archivedData...` returns nil, and a
//! ranked missing-API line is logged. Nothing is silently substituted.

use plist::{Dictionary as PlistDictionary, Integer, Uid, Value};
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};

const ARCHIVE_VERSION: u64 = 100_000;
const ARCHIVER: &str = "NSKeyedArchiver";
/// `NSPropertyListXMLFormat_v1_0`.
const XML_FORMAT: u64 = 100;
/// `NSPropertyListBinaryFormat_v1_0`.
const BINARY_FORMAT: u64 = 200;
/// Seconds between the Unix epoch and the Core Foundation epoch (2001-01-01).
const APPLE_EPOCH_SECONDS: f64 = 978_307_200.0;
const MAX_DEPTH: usize = 64;
const MAX_OBJECTS: usize = 1 << 20;
const MAX_ENCODED_BYTES: usize = 64 * 1024 * 1024;
const MAX_ARCHIVES: usize = 32;
const LOG_LIMIT: usize = 256;
const MISSING_TOP: usize = 8;
/// `NSPropertyListWriteInvalidError` (3852), the Cocoa error Foundation reports
/// when an object graph cannot be written as a property list.
const WRITE_INVALID_ERROR: i64 = 3852;

/// Always-on (not trace-gated) diagnostic for failing encode paths.
fn log(message: String) {
    static LOGS: AtomicUsize = AtomicUsize::new(0);
    if LOGS.fetch_add(1, Ordering::Relaxed) < LOG_LIMIT {
        eprintln!("[wineglass:nskeyedarchiver] {message}");
    }
}

thread_local! {
    /// Unsupported selector/encode paths, deduplicated and counted so the log
    /// line can be ranked by call count.
    static MISSING: RefCell<HashMap<String, u64>> = RefCell::new(HashMap::new());
}

fn missing(path: &str) {
    MISSING.with(|cell| {
        let mut hits = cell.borrow_mut();
        let count = {
            let entry = hits.entry(path.to_owned()).or_insert(0);
            *entry += 1;
            *entry
        };
        if count != 1 {
            return;
        }
        let mut ranked: Vec<(String, u64)> = hits.iter().map(|(k, v)| (k.clone(), *v)).collect();
        ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let total: u64 = ranked.iter().map(|(_, calls)| *calls).sum();
        let top: Vec<String> = ranked
            .iter()
            .take(MISSING_TOP)
            .enumerate()
            .map(|(i, (name, calls))| format!("{i}. \"{name}\" calls={calls}"))
            .collect();
        log(format!(
            "missing API summary: {} distinct, {total} calls (showing top {}): {}",
            ranked.len(),
            top.len(),
            top.join("; ")
        ));
    })
}

/// Deduplicated hit counts for every unsupported path seen on this thread,
/// highest first. The log line above is the same ranking, printed on the first
/// hit of each path.
pub(super) fn missing_ranked() -> Vec<(String, u64)> {
    MISSING.with(|cell| {
        let hits = cell.borrow();
        let mut ranked: Vec<(String, u64)> = hits.iter().map(|(k, v)| (k.clone(), *v)).collect();
        ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        ranked
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Fail {
    /// A class the archive cannot represent without running guest code.
    Unsupported(String),
    Depth,
    TooLarge,
    Write,
}

impl Fail {
    fn path(&self) -> String {
        match self {
            Self::Unsupported(what) => format!("unsupported {what}"),
            Self::Depth => "nesting deeper than the archive limit".to_owned(),
            Self::TooLarge => "graph larger than the archive limit".to_owned(),
            Self::Write => "property-list serialisation failed".to_owned(),
        }
    }
}

/// Read-only view of the guest object graph the encoder needs. Implemented for
/// the framework state in the glue below, and by a fake graph in the tests.
pub(super) trait Graph {
    fn class_of(&self, object: u64) -> Option<String>;
    fn is_kind(&self, class: &str, target: &str) -> bool;
    fn string(&self, object: u64) -> Option<&str>;
    fn data(&self, object: u64) -> Option<&[u8]>;
    fn date(&self, object: u64) -> Option<f64>;
    fn decimal(&self, object: u64) -> Option<&str>;
    fn array(&self, object: u64) -> Option<&[u64]>;
    fn dictionary(&self, object: u64) -> Option<&[(u64, u64)]>;
}

/// The class name plus its superclass chain, as `$classes` records it.
fn class_chain(name: &str) -> Vec<String> {
    let chain: &[&str] = match name {
        "NSMutableString" => &["NSMutableString", "NSString", "NSObject"],
        "NSMutableData" => &["NSMutableData", "NSData", "NSObject"],
        "NSMutableArray" => &["NSMutableArray", "NSArray", "NSObject"],
        "NSMutableDictionary" => &["NSMutableDictionary", "NSDictionary", "NSObject"],
        _ => &[],
    };
    if chain.is_empty() {
        vec![name.to_owned(), "NSObject".to_owned()]
    } else {
        chain.iter().map(|item| (*item).to_owned()).collect()
    }
}

/// An object instance: `$class` plus the class-specific keys.
fn instance(class_uid: u64, entries: Vec<(&str, Value)>) -> Value {
    let mut dict = PlistDictionary::new();
    dict.insert("$class".to_owned(), Value::Uid(Uid::new(class_uid)));
    for (key, value) in entries {
        dict.insert(key.to_owned(), value);
    }
    Value::Dictionary(dict)
}

/// Rewrites UIDs as the `{"CF$UID": n}` dictionaries XML property lists use.
fn xml_uids(value: &Value) -> Value {
    match value {
        Value::Uid(uid) => {
            let mut dict = PlistDictionary::new();
            dict.insert(
                "CF$UID".to_owned(),
                Value::Integer(Integer::from(uid.get())),
            );
            Value::Dictionary(dict)
        }
        Value::Array(items) => Value::Array(items.iter().map(xml_uids).collect()),
        Value::Dictionary(dict) => {
            let mut out = PlistDictionary::new();
            for (key, value) in dict {
                out.insert(key.clone(), xml_uids(value));
            }
            Value::Dictionary(out)
        }
        other => other.clone(),
    }
}

/// One archive being written. Kept per archiver object so `-encode...` calls
/// accumulate into `-finishEncoding`/`-encodedData`.
pub(super) struct Archive {
    objects: Vec<Value>,
    classes: HashMap<String, u64>,
    /// Guest object id -> `$objects` index, preserving object identity.
    seen: HashMap<u64, u64>,
    top: Vec<(String, u64)>,
    requires_secure_coding: bool,
    output_format: u64,
    failure: Option<Fail>,
    finished: Option<Vec<u8>>,
    /// `-initForWritingWithMutableData:` target.
    target: Option<u64>,
}

impl Archive {
    pub(super) fn new(requires_secure_coding: bool) -> Self {
        Self {
            objects: vec![Value::String("$null".to_owned())],
            classes: HashMap::new(),
            seen: HashMap::new(),
            top: Vec::new(),
            requires_secure_coding,
            output_format: BINARY_FORMAT,
            failure: None,
            finished: None,
            target: None,
        }
    }

    pub(super) fn target(&self) -> Option<u64> {
        self.target
    }

    pub(super) fn set_target(&mut self, target: Option<u64>) {
        self.target = target;
    }

    pub(super) fn requires_secure_coding(&self) -> bool {
        self.requires_secure_coding
    }

    pub(super) fn set_requires_secure_coding(&mut self, value: bool) {
        self.requires_secure_coding = value;
    }

    pub(super) fn output_format(&self) -> u64 {
        self.output_format
    }

    /// Only the two documented `NSPropertyListFormat` values are accepted.
    pub(super) fn set_output_format(&mut self, format: u64) -> bool {
        if matches!(format, XML_FORMAT | BINARY_FORMAT) {
            self.output_format = format;
            true
        } else {
            false
        }
    }

    pub(super) fn fail(&mut self, fail: Fail) {
        self.failure = Some(fail);
    }

    pub(super) fn finished(&self) -> Option<Vec<u8>> {
        self.finished.clone()
    }

    fn push(&mut self, value: Value) -> u64 {
        let index = self.objects.len() as u64;
        self.objects.push(value);
        index
    }

    fn set_top(&mut self, key: &str, index: u64) {
        if let Some(slot) = self.top.iter_mut().find(|(name, _)| name == key) {
            slot.1 = index;
        } else {
            self.top.push((key.to_owned(), index));
        }
    }

    /// Class definition dictionary, emitted once per class name.
    fn class_ref(&mut self, name: &str) -> u64 {
        if let Some(&index) = self.classes.get(name) {
            return index;
        }
        let mut dict = PlistDictionary::new();
        dict.insert("$classname".to_owned(), Value::String(name.to_owned()));
        dict.insert(
            "$classes".to_owned(),
            Value::Array(class_chain(name).into_iter().map(Value::String).collect()),
        );
        let index = self.push(Value::Dictionary(dict));
        self.classes.insert(name.to_owned(), index);
        index
    }

    /// Encodes one guest object into `$objects`, returning its index.
    /// Encodes one graph node, remembering any failure so `-finishEncoding`
    /// can never serialise a partially built archive.
    fn object(&mut self, g: &dyn Graph, object: u64, depth: usize) -> Result<u64, Fail> {
        let result = self.object_node(g, object, depth);
        if let Err(fail) = &result {
            if self.failure.is_none() {
                self.failure = Some(fail.clone());
            }
        }
        result
    }

    fn object_node(&mut self, g: &dyn Graph, object: u64, depth: usize) -> Result<u64, Fail> {
        if let Some(fail) = &self.failure {
            return Err(fail.clone());
        }
        // nil is UID 0, which is the "$null" entry every archive starts with.
        if object == 0 {
            return Ok(0);
        }
        if let Some(&index) = self.seen.get(&object) {
            return Ok(index);
        }
        if depth >= MAX_DEPTH {
            return Err(Fail::Depth);
        }
        if self.objects.len() >= MAX_OBJECTS {
            return Err(Fail::TooLarge);
        }
        let Some(class) = g.class_of(object) else {
            return Err(Fail::Unsupported("object with no class".to_owned()));
        };
        let index = self.push(Value::String(String::new()));
        self.seen.insert(object, index);
        let value = self.value(g, object, &class, depth)?;
        self.objects[index as usize] = value;
        Ok(index)
    }

    fn value(
        &mut self,
        g: &dyn Graph,
        object: u64,
        class: &str,
        depth: usize,
    ) -> Result<Value, Fail> {
        let is = |target: &str| g.is_kind(class, target);
        if is("NSString") {
            let Some(text) = g.string(object) else {
                return Err(Fail::Unsupported(format!("{class} without string storage")));
            };
            let name = if is("NSMutableString") {
                "NSMutableString"
            } else {
                "NSString"
            };
            let class_uid = self.class_ref(name);
            return Ok(instance(
                class_uid,
                vec![("NS.string", Value::String(text.to_owned()))],
            ));
        }
        if is("NSData") {
            let Some(bytes) = g.data(object) else {
                return Err(Fail::Unsupported(format!("{class} without byte storage")));
            };
            let name = if is("NSMutableData") {
                "NSMutableData"
            } else {
                "NSData"
            };
            let class_uid = self.class_ref(name);
            return Ok(instance(
                class_uid,
                vec![("NS.data", Value::Data(bytes.to_vec()))],
            ));
        }
        if is("NSDate") {
            let Some(seconds) = g.date(object) else {
                return Err(Fail::Unsupported("NSDate without a timestamp".to_owned()));
            };
            let class_uid = self.class_ref("NSDate");
            return Ok(instance(
                class_uid,
                vec![("NS.time", Value::Real(seconds - APPLE_EPOCH_SECONDS))],
            ));
        }
        if is("NSDecimalNumber") {
            let Some(text) = g.decimal(object) else {
                return Err(Fail::Unsupported(
                    "NSDecimalNumber without a value".to_owned(),
                ));
            };
            let class_uid = self.class_ref("NSDecimalNumber");
            return Ok(instance(
                class_uid,
                vec![("NS.string", Value::String(text.to_owned()))],
            ));
        }
        if is("NSArray") {
            let Some(items) = g.array(object).map(<[u64]>::to_vec) else {
                return Err(Fail::Unsupported(format!("{class} without elements")));
            };
            let mut refs = Vec::with_capacity(items.len());
            for item in items {
                let index = self.object(g, item, depth + 1)?;
                refs.push(Value::Uid(Uid::new(index)));
            }
            let name = if is("NSMutableArray") {
                "NSMutableArray"
            } else {
                "NSArray"
            };
            let class_uid = self.class_ref(name);
            return Ok(instance(
                class_uid,
                vec![("NS.objects", Value::Array(refs))],
            ));
        }
        if is("NSDictionary") {
            let Some(pairs) = g.dictionary(object).map(<[(u64, u64)]>::to_vec) else {
                return Err(Fail::Unsupported(format!("{class} without entries")));
            };
            let mut keys = Vec::with_capacity(pairs.len());
            let mut values = Vec::with_capacity(pairs.len());
            for (key, value) in pairs {
                let key_class = g.class_of(key).unwrap_or_default();
                if !g.is_kind(&key_class, "NSString") {
                    return Err(Fail::Unsupported(format!(
                        "dictionary key with class={key_class}"
                    )));
                }
                let key_index = self.object(g, key, depth + 1)?;
                keys.push(Value::Uid(Uid::new(key_index)));
                let value_index = self.object(g, value, depth + 1)?;
                values.push(Value::Uid(Uid::new(value_index)));
            }
            let name = if is("NSMutableDictionary") {
                "NSMutableDictionary"
            } else {
                "NSDictionary"
            };
            let class_uid = self.class_ref(name);
            return Ok(instance(
                class_uid,
                vec![
                    ("NS.keys", Value::Array(keys)),
                    ("NS.objects", Value::Array(values)),
                ],
            ));
        }
        // Guest classes would need their `encodeWithCoder:` to run inside this
        // stub; that is not possible from the framework layer, so refuse
        // instead of writing a partial or invented object.
        Err(Fail::Unsupported(format!(
            "class={class} (NSCoding guest class)"
        )))
    }

    /// `+archivedDataWithRootObject:`: the graph hangs off `$top`/`root`.
    pub(super) fn encode_root(&mut self, g: &dyn Graph, root: u64) -> Result<(), Fail> {
        let index = self.object(g, root, 0)?;
        self.set_top("root", index);
        Ok(())
    }

    pub(super) fn encode_object(
        &mut self,
        g: &dyn Graph,
        object: u64,
        key: &str,
    ) -> Result<(), Fail> {
        let index = self.object(g, object, 0)?;
        self.set_top(key, index);
        Ok(())
    }

    /// `-encodeConditionalObject:forKey:`: an object already in the archive is
    /// written as a back reference, and otherwise the key decodes as `nil`.
    /// Apple documents this as the supported way to express shared references
    /// that must not force the object into the archive.
    pub(super) fn encode_conditional(
        &mut self,
        g: &dyn Graph,
        object: u64,
        key: &str,
    ) -> Result<(), Fail> {
        if self.seen.contains_key(&object) {
            return self.encode_object(g, object, key);
        }
        if self.failure.is_some() {
            return Ok(());
        }
        // `$objects[0]` is `$null`, which every decoder turns into nil.
        self.set_top(key, 0);
        Ok(())
    }

    pub(super) fn encode_integer(&mut self, key: &str, value: i64) {
        self.put(key, Value::Integer(Integer::from(value)));
    }

    pub(super) fn encode_bool(&mut self, key: &str, value: bool) {
        self.put(key, Value::Boolean(value));
    }

    pub(super) fn encode_real(&mut self, key: &str, value: f64) {
        self.put(key, Value::Real(value));
    }

    pub(super) fn encode_data(&mut self, key: &str, bytes: Vec<u8>) {
        let class_uid = self.class_ref("NSData");
        self.put(
            key,
            instance(class_uid, vec![("NS.data", Value::Data(bytes))]),
        );
    }

    fn put(&mut self, key: &str, value: Value) {
        if self.failure.is_some() {
            return;
        }
        let index = self.push(value);
        self.set_top(key, index);
    }

    /// `-finishEncoding`: serialises the graph in the requested format.
    pub(super) fn finish(&mut self) -> Result<Vec<u8>, Fail> {
        if let Some(fail) = &self.failure {
            return Err(fail.clone());
        }
        let mut top = PlistDictionary::new();
        for (key, index) in &self.top {
            top.insert(key.clone(), Value::Uid(Uid::new(*index)));
        }
        let mut root = PlistDictionary::new();
        root.insert(
            "$version".to_owned(),
            Value::Integer(Integer::from(ARCHIVE_VERSION)),
        );
        root.insert("$archiver".to_owned(), Value::String(ARCHIVER.to_owned()));
        root.insert("$top".to_owned(), Value::Dictionary(top));
        root.insert("$objects".to_owned(), Value::Array(self.objects.clone()));
        let root = Value::Dictionary(root);
        let mut bytes = Vec::new();
        if self.output_format == XML_FORMAT {
            xml_uids(&root)
                .to_writer_xml(&mut bytes)
                .map_err(|_| Fail::Write)?;
        } else {
            root.to_writer_binary(&mut bytes).map_err(|_| Fail::Write)?;
        }
        if bytes.len() > MAX_ENCODED_BYTES {
            return Err(Fail::TooLarge);
        }
        self.finished = Some(bytes.clone());
        Ok(bytes)
    }
}

thread_local! {
    /// Archiver object id -> in-progress archive. Guest code runs on one
    /// thread, and every archive starts with an init selector, so a reused
    /// object id can never observe another archive's state.
    static ARCHIVES: RefCell<HashMap<u64, Archive>> = RefCell::new(HashMap::new());
}

fn open_archive(id: u64, archive: Archive) {
    ARCHIVES.with(|cell| {
        let mut map = cell.borrow_mut();
        if !map.contains_key(&id) && map.len() >= MAX_ARCHIVES {
            if let Some(&oldest) = map.keys().min() {
                map.remove(&oldest);
                log(format!(
                    "evicted unfinished archive 0x{oldest:x} (limit reached)"
                ));
            }
        }
        map.insert(id, archive);
    });
}

fn with_archive<R>(id: u64, edit: impl FnOnce(&mut Archive) -> R) -> Option<R> {
    ARCHIVES.with(|cell| {
        let mut map = cell.borrow_mut();
        map.get_mut(&id).map(edit)
    })
}

/// Applies one encode step, reporting a missing archive or a refused path.
fn apply(
    g: &dyn Graph,
    receiver: u64,
    what: &str,
    edit: impl FnOnce(&dyn Graph, &mut Archive) -> Result<(), Fail>,
) -> bool {
    let mut outcome: Option<Result<(), Fail>> = None;
    let open = with_archive(receiver, |archive| {
        outcome = Some(edit(g, archive));
    });
    if open.is_none() {
        missing(&format!("{what} before init"));
        return false;
    }
    match outcome.expect("archive edit ran") {
        Ok(()) => true,
        Err(fail) => {
            missing(&format!("{what} {}", fail.path()));
            with_archive(receiver, |archive| archive.fail(fail));
            false
        }
    }
}

// >>> crate glue: stripped for the standalone rustc harness >>>
use super::FrameworkState;
use wineglass_runtime::memory::GuestMemory;
use wineglass_runtime::stubs::{StubArgs, StubOutcome};

/// The framework's object maps, presented to the encoder.
struct StateGraph<'a>(&'a FrameworkState);

impl Graph for StateGraph<'_> {
    fn class_of(&self, object: u64) -> Option<String> {
        self.0.objc.object_class(object).map(str::to_owned)
    }

    fn is_kind(&self, class: &str, target: &str) -> bool {
        self.0.objc.is_subclass_of(class, target)
    }

    fn string(&self, object: u64) -> Option<&str> {
        self.0.get_string(object)
    }

    fn data(&self, object: u64) -> Option<&[u8]> {
        self.0.data_blobs.get(&object).map(Vec::as_slice)
    }

    fn date(&self, object: u64) -> Option<f64> {
        self.0.dates.get(&object).copied()
    }

    fn decimal(&self, object: u64) -> Option<&str> {
        self.0.decimals.get(&object).map(String::as_str)
    }

    fn array(&self, object: u64) -> Option<&[u64]> {
        self.0.arrays.get(&object).map(Vec::as_slice)
    }

    fn dictionary(&self, object: u64) -> Option<&[(u64, u64)]> {
        self.0.dictionaries.get(&object).map(Vec::as_slice)
    }
}

fn key_text(g: &FrameworkState, object: u64) -> Option<String> {
    if object == 0 {
        return None;
    }
    let class = g.objc.object_class(object)?;
    if !g.objc.is_subclass_of(class, "NSString") {
        return None;
    }
    g.get_string(object).map(str::to_owned)
}

fn data_object(g: &mut FrameworkState, bytes: Vec<u8>) -> u64 {
    let id = g.objc.alloc_object("NSData");
    g.data_blobs.insert(id, bytes);
    id
}

fn error_object(g: &mut FrameworkState, code: i64, description: String) -> u64 {
    let id = g.objc.alloc_object("NSError");
    g.errors.insert(id, (code, description));
    id
}

/// Class-method selectors for NSKeyedArchiver.
pub(super) fn class_message(
    g: &mut FrameworkState,
    class: &str,
    sel: &str,
    args: &StubArgs,
    mem: &mut GuestMemory,
) -> Option<StubOutcome> {
    if !g.objc.is_subclass_of(class, "NSKeyedArchiver") {
        return None;
    }
    match sel {
        "archivedDataWithRootObject:" => {
            let root = args.args[2];
            let mut archive = Archive::new(false);
            let built = archive
                .encode_root(&StateGraph(g), root)
                .and_then(|()| archive.finish());
            match built {
                Ok(bytes) => Some(StubOutcome::Return(data_object(g, bytes))),
                Err(fail) => {
                    missing(&format!("{sel} {}", fail.path()));
                    Some(StubOutcome::Return(0))
                }
            }
        }
        "archivedDataWithRootObject:requiringSecureCoding:error:" => {
            let root = args.args[2];
            let requires_secure_coding = args.args[3] != 0;
            let error_pointer = args.args[4];
            let mut archive = Archive::new(requires_secure_coding);
            let built = archive
                .encode_root(&StateGraph(g), root)
                .and_then(|()| archive.finish());
            match built {
                Ok(bytes) => {
                    // Foundation clears the caller's error on success.
                    if error_pointer != 0 && mem.write_u64(error_pointer, 0).is_err() {
                        log(format!(
                            "error out-parameter 0x{error_pointer:x} is not writable"
                        ));
                    }
                    Some(StubOutcome::Return(data_object(g, bytes)))
                }
                Err(fail) => {
                    missing(&format!("{sel} {}", fail.path()));
                    if error_pointer != 0 {
                        let description = format!("archive could not be written: {}", fail.path());
                        let error = error_object(g, WRITE_INVALID_ERROR, description);
                        if mem.write_u64(error_pointer, error).is_err() {
                            log(format!(
                                "error out-parameter 0x{error_pointer:x} is not writable"
                            ));
                        }
                    }
                    Some(StubOutcome::Return(0))
                }
            }
        }
        // File-system variants need the sandbox write path; refusing is honest
        // and visible instead of writing a wrong file.
        "archiveRootObject:toFile:" => {
            missing(&format!("{sel} needs the sandbox write path"));
            Some(StubOutcome::Return(0))
        }
        "classNameForClass:" | "setClassName:forClass:" => {
            missing(&format!("{sel} class renaming"));
            Some(StubOutcome::Return(0))
        }
        _ => None,
    }
}

/// Instance selectors for NSKeyedArchiver (the concrete NSCoder behaviour).
pub(super) fn instance_message(
    g: &mut FrameworkState,
    receiver: u64,
    sel: &str,
    args: &StubArgs,
    mem: &GuestMemory,
) -> Option<StubOutcome> {
    let class = g.objc.object_class(receiver)?.to_owned();
    if !g.objc.is_subclass_of(&class, "NSKeyedArchiver") {
        return None;
    }
    let ret = |value: u64| Some(StubOutcome::Return(value));
    match sel {
        "init" | "initRequiringSecureCoding:" | "initForWritingWithMutableData:" => {
            let requires_secure_coding = sel == "initRequiringSecureCoding:" && args.args[2] != 0;
            let target = if sel == "initForWritingWithMutableData:" {
                Some(args.args[2])
            } else {
                None
            };
            let mut archive = Archive::new(requires_secure_coding);
            archive.set_target(target);
            open_archive(receiver, archive);
            ret(receiver)
        }
        "setRequiresSecureCoding:" => {
            let value = args.args[2] != 0;
            if with_archive(receiver, |archive| {
                archive.set_requires_secure_coding(value)
            })
            .is_none()
            {
                missing("setRequiresSecureCoding: before init");
            }
            ret(0)
        }
        "requiresSecureCoding" => {
            ret(
                with_archive(receiver, |archive| archive.requires_secure_coding()).unwrap_or(false)
                    as u64,
            )
        }
        "setOutputFormat:" => {
            let format = args.args[2];
            let stored = with_archive(receiver, |archive| archive.set_output_format(format));
            match stored {
                Some(true) => {}
                Some(false) => missing(&format!("setOutputFormat: unsupported format={format}")),
                None => missing("setOutputFormat: before init"),
            }
            ret(0)
        }
        "outputFormat" => {
            ret(with_archive(receiver, |archive| archive.output_format()).unwrap_or(0))
        }
        "encodeObject:forKey:" => {
            let object = args.args[2];
            let Some(key) = key_text(g, args.args[3]) else {
                missing("encodeObject:forKey: key is not an NSString");
                return ret(0);
            };
            let graph = StateGraph(&*g);
            apply(&graph, receiver, sel, |graph, archive| {
                archive.encode_object(graph, object, &key)
            });
            ret(0)
        }
        "encodeConditionalObject:forKey:" => {
            let object = args.args[2];
            let Some(key) = key_text(g, args.args[3]) else {
                missing("encodeConditionalObject:forKey: key is not an NSString");
                return ret(0);
            };
            let graph = StateGraph(&*g);
            apply(&graph, receiver, sel, |graph, archive| {
                archive.encode_conditional(graph, object, &key)
            });
            ret(0)
        }
        "encodeInteger:forKey:" | "encodeInt64:forKey:" => {
            let value = args.args[2] as i64;
            encode_scalar(g, receiver, sel, args, |archive, key| {
                archive.encode_integer(key, value);
            });
            ret(0)
        }
        "encodeInt:forKey:" | "encodeInt32:forKey:" => {
            let value = (args.args[2] as u32 as i32) as i64;
            encode_scalar(g, receiver, sel, args, |archive, key| {
                archive.encode_integer(key, value);
            });
            ret(0)
        }
        "encodeBool:forKey:" => {
            let value = args.args[2] != 0;
            encode_scalar(g, receiver, sel, args, |archive, key| {
                archive.encode_bool(key, value);
            });
            ret(0)
        }
        "encodeFloat:forKey:" => {
            let value = f32::from_bits(args.fp[0] as u32) as f64;
            encode_scalar(g, receiver, sel, args, |archive, key| {
                archive.encode_real(key, value);
            });
            ret(0)
        }
        "encodeDouble:forKey:" => {
            let value = f64::from_bits(args.fp[0]);
            encode_scalar(g, receiver, sel, args, |archive, key| {
                archive.encode_real(key, value);
            });
            ret(0)
        }
        "encodeBytes:length:forKey:" => {
            let pointer = args.args[2];
            let length = args.args[3] as usize;
            let Some(key) = key_text(g, args.args[4]) else {
                missing("encodeBytes:length:forKey: key is not an NSString");
                return ret(0);
            };
            let Ok(bytes) = mem.read_bytes(pointer, length) else {
                missing("encodeBytes:length:forKey: unreadable buffer");
                return ret(0);
            };
            let graph = StateGraph(&*g);
            apply(&graph, receiver, sel, |_, archive| {
                archive.encode_data(&key, bytes.clone());
                Ok(())
            });
            ret(0)
        }
        "finishEncoding" => {
            let mut finished: Option<Vec<u8>> = None;
            let mut failure: Option<Fail> = None;
            let mut target: Option<u64> = None;
            let open = with_archive(receiver, |archive| {
                target = archive.target();
                match archive.finish() {
                    Ok(bytes) => finished = Some(bytes),
                    Err(fail) => {
                        archive.fail(fail.clone());
                        failure = Some(fail);
                    }
                }
            });
            if open.is_none() {
                missing("finishEncoding before init");
                return ret(0);
            }
            if let Some(fail) = failure {
                missing(&format!("{sel} {}", fail.path()));
            } else if let (Some(bytes), Some(target)) = (finished, target) {
                match g.data_blobs.get_mut(&target) {
                    Some(buffer) => buffer.extend_from_slice(&bytes),
                    None => log(format!(
                        "initForWritingWithMutableData: target 0x{target:x} has no byte storage"
                    )),
                }
            }
            ret(0)
        }
        "encodedData" => {
            let bytes = with_archive(receiver, |archive| archive.finished()).flatten();
            match bytes {
                Some(bytes) => ret(data_object(g, bytes)),
                None => {
                    missing("encodedData before finishEncoding");
                    ret(0)
                }
            }
        }
        // Non-keyed encoding has no keys to record, so it is refused rather
        // than given a key of our invention.
        "encodeObject:" => {
            missing(&format!("{sel} without a key"));
            ret(0)
        }
        _ => None,
    }
}

fn encode_scalar(
    g: &FrameworkState,
    receiver: u64,
    what: &str,
    args: &StubArgs,
    edit: impl FnOnce(&mut Archive, &str),
) {
    let Some(key) = key_text(g, args.args[3]) else {
        missing(&format!("{what} key is not an NSString"));
        return;
    };
    let graph = StateGraph(&*g);
    apply(&graph, receiver, what, |_, archive| {
        edit(archive, &key);
        Ok(())
    });
}
// <<< crate glue <<<

#[cfg(test)]
mod tests {
    use super::*;

    /// Minimal object graph with the same shape the framework state exposes.
    #[derive(Default)]
    struct Fake {
        classes: HashMap<u64, String>,
        strings: HashMap<u64, String>,
        data: HashMap<u64, Vec<u8>>,
        dates: HashMap<u64, f64>,
        decimals: HashMap<u64, String>,
        arrays: HashMap<u64, Vec<u64>>,
        dictionaries: HashMap<u64, Vec<(u64, u64)>>,
        next: u64,
        superclasses: Vec<(&'static str, &'static str)>,
    }

    impl Fake {
        fn new() -> Self {
            Self {
                next: 0x100,
                ..Self::default()
            }
        }

        fn object(&mut self, class: &str) -> u64 {
            let id = self.next;
            self.next += 8;
            self.classes.insert(id, class.to_owned());
            id
        }

        fn add_string(&mut self, text: &str) -> u64 {
            let id = self.object("NSString");
            self.strings.insert(id, text.to_owned());
            id
        }

        fn add_array(&mut self, items: Vec<u64>) -> u64 {
            let id = self.object("NSArray");
            self.arrays.insert(id, items);
            id
        }

        fn add_dictionary(&mut self, pairs: Vec<(u64, u64)>) -> u64 {
            let id = self.object("NSDictionary");
            self.dictionaries.insert(id, pairs);
            id
        }

        fn add_data(&mut self, bytes: Vec<u8>) -> u64 {
            let id = self.object("NSData");
            self.data.insert(id, bytes);
            id
        }

        fn add_date(&mut self, unix_seconds: f64) -> u64 {
            let id = self.object("NSDate");
            self.dates.insert(id, unix_seconds);
            id
        }
    }

    impl Graph for Fake {
        fn class_of(&self, object: u64) -> Option<String> {
            self.classes.get(&object).cloned()
        }

        fn is_kind(&self, class: &str, target: &str) -> bool {
            let mut current = Some(class.to_owned());
            for _ in 0..16 {
                let Some(name) = current else { return false };
                if name == target {
                    return true;
                }
                current = self
                    .superclasses
                    .iter()
                    .find(|(child, _)| *child == name)
                    .map(|(_, parent)| (*parent).to_owned());
            }
            false
        }

        fn string(&self, object: u64) -> Option<&str> {
            self.strings.get(&object).map(String::as_str)
        }

        fn data(&self, object: u64) -> Option<&[u8]> {
            self.data.get(&object).map(Vec::as_slice)
        }

        fn date(&self, object: u64) -> Option<f64> {
            self.dates.get(&object).copied()
        }

        fn decimal(&self, object: u64) -> Option<&str> {
            self.decimals.get(&object).map(String::as_str)
        }

        fn array(&self, object: u64) -> Option<&[u64]> {
            self.arrays.get(&object).map(Vec::as_slice)
        }

        fn dictionary(&self, object: u64) -> Option<&[(u64, u64)]> {
            self.dictionaries.get(&object).map(Vec::as_slice)
        }
    }

    fn archive_of(g: &Fake, root: u64) -> Value {
        let mut archive = Archive::new(false);
        archive.encode_root(g, root).expect("root encodes");
        let bytes = archive.finish().expect("archive serialises");
        decode(&bytes)
    }

    fn decode(bytes: &[u8]) -> Value {
        assert_eq!(&bytes[..8], b"bplist00", "archive must be a binary plist");
        Value::from_reader(std::io::Cursor::new(bytes.to_vec())).expect("valid archive plist")
    }

    fn objects(value: &Value) -> &Vec<Value> {
        value
            .as_dictionary()
            .and_then(|dict| dict.get("$objects"))
            .and_then(Value::as_array)
            .expect("$objects array")
    }

    fn resolve<'a>(value: &'a Value, reference: &Value) -> &'a Value {
        match reference {
            Value::Uid(uid) => &objects(value)[uid.get() as usize],
            other => panic!("expected a UID, got {other:?}"),
        }
    }

    fn class_name(value: &Value, object: &Value) -> String {
        let class = object
            .as_dictionary()
            .and_then(|dict| dict.get("$class"))
            .expect("$class reference");
        resolve(value, class)
            .as_dictionary()
            .and_then(|dict| dict.get("$classname"))
            .and_then(Value::as_string)
            .expect("$classname")
            .to_owned()
    }

    fn top<'a>(archive: &'a Value, key: &str) -> &'a Value {
        archive
            .as_dictionary()
            .and_then(|dict| dict.get("$top"))
            .and_then(Value::as_dictionary)
            .and_then(|top| top.get(key))
            .unwrap_or_else(|| panic!("$top {key}"))
    }

    #[test]
    fn archive_of_a_dictionary_graph_matches_the_documented_layout() {
        let mut g = Fake::new();
        let key = g.add_string("save");
        let shared = g.add_string("level-1");
        let values = g.add_array(vec![shared, shared]);
        let root = g.add_dictionary(vec![(key, values)]);
        let archive = archive_of(&g, root);

        let dict = archive.as_dictionary().expect("archive dictionary");
        assert_eq!(
            dict.get("$archiver").and_then(Value::as_string),
            Some("NSKeyedArchiver")
        );
        assert_eq!(
            dict.get("$version").and_then(Value::as_unsigned_integer),
            Some(100_000)
        );
        assert_eq!(objects(&archive)[0], Value::String("$null".to_owned()));

        let root_object = resolve(&archive, top(&archive, "root"));
        assert_eq!(class_name(&archive, root_object), "NSDictionary");
        let entries = root_object.as_dictionary().expect("dictionary instance");
        let keys = entries
            .get("NS.keys")
            .and_then(Value::as_array)
            .expect("NS.keys");
        let values = entries
            .get("NS.objects")
            .and_then(Value::as_array)
            .expect("NS.objects");
        assert_eq!(keys.len(), 1, "keys and values stay parallel");
        assert_eq!(values.len(), 1);

        let key_object = resolve(&archive, &keys[0]);
        assert_eq!(class_name(&archive, key_object), "NSString");
        assert_eq!(
            key_object
                .as_dictionary()
                .and_then(|dict| dict.get("NS.string"))
                .and_then(Value::as_string),
            Some("save")
        );

        // The same NSString twice keeps one archive entry: NSKeyedArchiver
        // preserves object identity through its object table.
        let array_object = resolve(&archive, &values[0]);
        assert_eq!(class_name(&archive, array_object), "NSArray");
        let items = array_object
            .as_dictionary()
            .and_then(|dict| dict.get("NS.objects"))
            .and_then(Value::as_array)
            .expect("array elements");
        match (&items[0], &items[1]) {
            (Value::Uid(a), Value::Uid(b)) => assert_eq!(a, b, "shared object keeps one UID"),
            other => panic!("array elements must be UIDs, got {other:?}"),
        }
    }

    #[test]
    fn nil_root_archives_as_the_null_entry() {
        let mut g = Fake::new();
        let archive = archive_of(&g, 0);
        assert_eq!(top(&archive, "root"), &Value::Uid(Uid::new(0)));
        assert_eq!(objects(&archive)[0], Value::String("$null".to_owned()));
        g.next += 8; // keep the fake object counter honest across reuse
    }

    #[test]
    fn date_data_and_decimal_objects_use_their_documented_keys() {
        let mut g = Fake::new();
        let date = g.add_date(1_000_000_000.0);
        let data = g.add_data(vec![1, 2, 3]);
        let decimal = g.object("NSDecimalNumber");
        g.decimals.insert(decimal, "12.5".to_owned());
        let key_a = g.add_string("date");
        let key_b = g.add_string("blob");
        let key_c = g.add_string("price");
        let root = g.add_dictionary(vec![(key_a, date), (key_b, data), (key_c, decimal)]);
        let archive = archive_of(&g, root);

        let entries = resolve(&archive, top(&archive, "root"))
            .as_dictionary()
            .cloned()
            .expect("dictionary instance");
        let values = entries
            .get("NS.objects")
            .and_then(Value::as_array)
            .cloned()
            .expect("NS.objects");
        let date_object = resolve(&archive, &values[0]);
        let seconds = date_object
            .as_dictionary()
            .and_then(|dict| dict.get("NS.time"))
            .and_then(Value::as_real)
            .expect("NS.time");
        // Seconds since 2001-01-01, not the Unix timestamp.
        assert!((seconds - (1_000_000_000.0 - APPLE_EPOCH_SECONDS)).abs() < 1e-6);
        let data_object = resolve(&archive, &values[1]);
        assert_eq!(
            data_object
                .as_dictionary()
                .and_then(|dict| dict.get("NS.data"))
                .and_then(Value::as_data),
            Some(&[1u8, 2, 3][..])
        );
        assert_eq!(class_name(&archive, data_object), "NSData");
        assert_eq!(
            class_name(&archive, resolve(&archive, &values[2])),
            "NSDecimalNumber"
        );
    }

    #[test]
    fn scalar_encoders_write_plain_plist_values_under_their_keys() {
        let mut g = Fake::new();
        let mut archive = Archive::new(true);
        archive.encode_integer("count", 42);
        archive.encode_integer("negative", -7);
        archive.encode_bool("flag", true);
        archive.encode_real("ratio", 2.5);
        archive.encode_data("blob", vec![9, 8]);
        let bytes = archive.finish().expect("archive serialises");
        let value = decode(&bytes);

        assert_eq!(top(&value, "count").as_unsigned_integer(), None);
        assert_eq!(
            resolve(&value, top(&value, "count")).as_signed_integer(),
            Some(42)
        );
        assert_eq!(
            resolve(&value, top(&value, "negative")).as_signed_integer(),
            Some(-7)
        );
        assert_eq!(
            resolve(&value, top(&value, "flag")).as_boolean(),
            Some(true)
        );
        assert_eq!(resolve(&value, top(&value, "ratio")).as_real(), Some(2.5));
        let blob = resolve(&value, top(&value, "blob"));
        assert_eq!(class_name(&value, blob), "NSData");
        assert_eq!(
            blob.as_dictionary()
                .and_then(|dict| dict.get("NS.data"))
                .and_then(Value::as_data),
            Some(&[9u8, 8][..])
        );
        let _ = &mut g;
    }

    #[test]
    fn conditional_encoding_only_writes_back_references() {
        let mut g = Fake::new();
        let text = g.add_string("shared");
        let pending = g.add_string("never encoded");
        let mut archive = Archive::new(false);
        // Not yet in the archive: the key decodes as nil, which is what Apple
        // documents for `-encodeConditionalObject:forKey:`.
        archive
            .encode_conditional(&g, pending, "pending")
            .expect("conditional encode of an unseen object succeeds");
        archive
            .encode_object(&g, text, "text")
            .expect("unconditional encode");
        archive
            .encode_conditional(&g, text, "again")
            .expect("conditional encode of a known object succeeds");
        let bytes = archive.finish().expect("archive serialises");
        let value = decode(&bytes);

        assert_eq!(
            top(&value, "pending").as_uid().map(|uid| uid.get()),
            Some(0),
            "an unseen conditional object is written as the $null reference"
        );
        assert_eq!(
            resolve(&value, top(&value, "pending")).as_string(),
            Some("$null")
        );
        assert_eq!(
            top(&value, "again"),
            top(&value, "text"),
            "a known conditional object reuses its existing entry"
        );
        assert_eq!(
            class_name(&value, resolve(&value, top(&value, "again"))),
            "NSString"
        );
        let encoded_strings = objects(&value)
            .iter()
            .filter(|object| {
                object
                    .as_dictionary()
                    .and_then(|dict| dict.get("NS.string"))
                    .and_then(Value::as_string)
                    == Some("never encoded")
            })
            .count();
        assert_eq!(
            encoded_strings, 0,
            "the conditional object must not be added to $objects"
        );
    }

    #[test]
    fn output_format_xml_writes_cfuid_dictionaries() {
        let mut g = Fake::new();
        let date = g.add_date(1_000_000_000.0);
        let mut archive = Archive::new(false);
        assert!(
            archive.set_output_format(XML_FORMAT),
            "XML is a documented format"
        );
        assert_eq!(archive.output_format(), XML_FORMAT);
        archive
            .encode_object(&g, date, "when")
            .expect("date encodes");
        let bytes = archive.finish().expect("XML archive serialises");
        let text = String::from_utf8(bytes).expect("XML plist is UTF-8");
        assert!(
            text.starts_with("<?xml"),
            "XML header: {}",
            &text[..40.min(text.len())]
        );
        assert!(text.contains("CF$UID"), "XML archives spell UIDs as CF$UID");
        assert!(text.contains("NS.time"), "dates encode with NS.time");
        assert!(
            !archive.set_output_format(1234),
            "unknown formats are refused, not guessed"
        );
    }

    #[test]
    fn unsupported_classes_refuse_the_whole_archive() {
        let mut g = Fake::new();
        let guest = g.object("MyGameSave");
        let key = g.add_string("state");
        let root = g.add_dictionary(vec![(key, guest)]);
        let mut archive = Archive::new(true);
        let refusal = archive.encode_root(&g, root);
        assert_eq!(
            refusal,
            Err(Fail::Unsupported(
                "class=MyGameSave (NSCoding guest class)".to_owned()
            )),
            "a guest NSCoding class cannot be encoded without running guest code"
        );
        assert_eq!(
            archive.finish(),
            Err(Fail::Unsupported(
                "class=MyGameSave (NSCoding guest class)".to_owned()
            )),
            "a refused encode must not produce bytes"
        );
        assert!(archive.finished().is_none());
    }

    #[test]
    fn non_string_dictionary_keys_and_unknown_objects_are_refused() {
        let mut g = Fake::new();
        let bad_key = g.object("NSNumber");
        let value = g.add_string("x");
        let root = g.add_dictionary(vec![(bad_key, value)]);
        let mut archive = Archive::new(false);
        assert_eq!(
            archive.encode_root(&g, root),
            Err(Fail::Unsupported(
                "dictionary key with class=NSNumber".to_owned()
            ))
        );

        let mut archive = Archive::new(false);
        assert_eq!(
            archive.encode_root(&g, 0xdead),
            Err(Fail::Unsupported("object with no class".to_owned())),
            "an id with no class is not silently dropped"
        );
    }

    #[test]
    fn failure_is_sticky_and_bounds_are_enforced() {
        let mut g = Fake::new();
        let mut nested = g.add_string("leaf");
        for _ in 0..MAX_DEPTH + 2 {
            nested = g.add_array(vec![nested]);
        }
        let mut archive = Archive::new(false);
        assert_eq!(archive.encode_root(&g, nested), Err(Fail::Depth));

        // Once refused, later encodes cannot resurrect the archive.
        let key = g.add_string("k");
        let value = g.add_string("v");
        let ok_root = g.add_dictionary(vec![(key, value)]);
        let mut archive = Archive::new(false);
        let _ = archive.encode_root(&g, ok_root);
        let mut poisoning = Archive::new(false);
        poisoning.fail(Fail::Write);
        assert_eq!(poisoning.encode_root(&g, ok_root), Err(Fail::Write));
        assert_eq!(poisoning.finish(), Err(Fail::Write));
    }

    #[test]
    fn unsupported_paths_are_ranked_missing_api_entries() {
        missing("archivedDataWithRootObject: unsupported class=MyGameSave");
        missing("archivedDataWithRootObject: unsupported class=MyGameSave");
        missing("encodeObject: without a key");
        let ranked = missing_ranked();
        assert_eq!(ranked.len(), 2, "identical paths collapse: {ranked:?}");
        assert_eq!(ranked[0].1, 2, "the repeated path carries its call count");
        assert!(
            ranked[0].0.contains("archivedDataWithRootObject:"),
            "highest count ranks first: {ranked:?}"
        );
        assert!(
            ranked.windows(2).all(|w| w[0].1 >= w[1].1),
            "entries are ranked by call count"
        );
    }

    #[test]
    fn sessions_are_per_archiver_and_evict_the_oldest() {
        for id in 0..(MAX_ARCHIVES as u64 + 4) {
            open_archive(id, Archive::new(false));
        }
        assert!(
            ARCHIVES.with(|cell| cell.borrow().len()) <= MAX_ARCHIVES,
            "unfinished archives are capped"
        );
        let retained: bool = with_archive(3, |_| ()).is_some();
        assert!(!retained, "the oldest archives are evicted first");
    }
}
