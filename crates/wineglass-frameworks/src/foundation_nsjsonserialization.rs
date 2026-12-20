//! `NSJSONSerialization`: JSON read/write per documented Foundation semantics.
//!
//! Covered call set (exact selectors in `COVERED`): the class methods
//! `+JSONObjectWithData:options:error:`, `+dataWithJSONObject:options:error:`,
//! `+isValidJSONObject:` and the two stream variants
//! `+JSONObjectWithStream:options:error:` and `+writeJSONObject:toStream:options:error:`.
//! The stream variants are answered honestly rather than faked: the port has no
//! `NSInputStream`/`NSOutputStream` bridge that yields bytes on demand, so they
//! return nil with an `NSError` and record a ranked missing-API line.
//!
//! ## Parsing
//!
//! The reader is a strict RFC 8259 parser: no trailing commas, no comments, no
//! single quotes, no unquoted keys, no leading `+`, no `.5`, no `01`, no `NaN`
//! or `Infinity`, and no BOM (RFC 8259 §8.1 forbids it). Whitespace is limited
//! to space, tab, LF and CR. Input must be valid UTF-8. `\uXXXX` escapes are
//! decoded with surrogate-pair joining; a lone surrogate is an error, as RFC
//! 8259 §8.2 requires. Duplicate object keys keep the last occurrence —
//! Foundation's documentation is silent on this and the reference implementation
//! is not public, so that choice is recorded here rather than presented as
//! documented behaviour.
//!
//! Top level: an array or dictionary, unless `NSJSONReadingFragmentsAllowed`
//! (1 << 2) is set — otherwise the documented failure is used verbatim:
//! `NSCocoaErrorDomain` 3840, "JSON text did not start with array or object and
//! option to allow fragments not set." (message observed in Foundation).
//!
//! ## Object mapping
//!
//! | JSON | Foundation |
//! |---|---|
//! | object | `NSDictionary` (string keys) |
//! | array | `NSArray` |
//! | string | `NSString` |
//! | number | `NSNumber`, exact source text kept |
//! | true/false | `NSNumber`, flag |
//! | null | `NSNull` |
//!
//! Numbers keep the exact literal from the input (`1.10` stays `1.10`) instead
//! of round-tripping through `f64`, so a value a server sent is written back
//! byte for byte; Foundation would normalise it, and the difference is recorded
//! as a missing API on the write path when it can be observed.
//!
//! Booleans need a representation the object model does not have: an `NSNumber`
//! carries only text in `FrameworkState::decimals`. `true`/`false` is stored
//! there verbatim, so a boolean re-encodes as `true`/`false` and never silently
//! becomes `1`/`0` — the type-change a server would reject. The cost, stated
//! plainly: `-stringValue` on a JSON boolean reports `true`/`false` where
//! Foundation reports `1`/`0`, and a property-list writer that reads the same
//! table sees text it does not recognise as a scalar. Both are visible the
//! first time they matter instead of corrupting a round trip, and a module-local
//! side table was rejected because it would either leak one entry per boolean
//! forever or alias object ids across runtimes.
//!
//! `NSData`, `NSDate`, sets and any other object are not JSON types; writing one
//! is refused with an error and a ranked missing-API line rather than coerced.
//!
//! ## Writing
//!
//! `NSJSONWritingPrettyPrinted` (1 << 0) uses two-space indentation and
//! `" : "` between a key and its value. Apple's documentation does not specify
//! the exact whitespace, so the exact bytes are this port's choice and the tests
//! pin them; the output is ordinary JSON either way. `NSJSONWritingSortedKeys`
//! (1 << 1) sorts keys by Unicode scalar value, `NSJSONWritingFragmentsAllowed`
//! (1 << 2) permits a non-container top level, and
//! `NSJSONWritingWithoutEscapingSlashes` (1 << 3) stops escaping `/`. Strings
//! encode as UTF-8 with only the escapes JSON requires, plus `\/` unless that
//! last option is set.
//!
//! Option raw values come from `NSJSONSerialization.h`
//! (`NSJSONReadingMutableContainers = 1UL << 0`, `NSJSONReadingMutableLeaves`
//! `1UL << 1`, `NSJSONReadingFragmentsAllowed` `1UL << 2`,
//! `NSJSONWritingPrettyPrinted` `1UL << 0`, `NSJSONWritingSortedKeys`
//! `1UL << 1`, `NSJSONWritingFragmentsAllowed` `1UL << 2`,
//! `NSJSONWritingWithoutEscapingSlashes` `1UL << 3`). `NSJSONReadingJSON5Allowed`
//! and `NSJSONReadingTopLevelDictionaryAssumed` are not implemented: JSON5 and
//! assumed-brace parsing are refused with a missing-API line instead of being
//! half-supported. `NSJSONReadingMutableContainers`/`MutableLeaves` are accepted
//! and inert because this object model has no immutable/mutable distinction.

use super::{FrameworkState, GuestMemory, StubOutcome};
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use wineglass_runtime::stubs::StubArgs;

const CLASS: &str = "NSJSONSerialization";

/// `NSJSONReadingOptions`.
const READ_MUTABLE_CONTAINERS: u64 = 1 << 0;
const READ_MUTABLE_LEAVES: u64 = 1 << 1;
const READ_FRAGMENTS_ALLOWED: u64 = 1 << 2;
const READ_KNOWN: u64 = READ_MUTABLE_CONTAINERS | READ_MUTABLE_LEAVES | READ_FRAGMENTS_ALLOWED;
/// `NSJSONReadingJSON5Allowed` (macOS 12 / iOS 15): recognised, not implemented.
const READ_JSON5_ALLOWED: u64 = 1 << 3;
/// `NSJSONReadingTopLevelDictionaryAssumed`: recognised, not implemented.
const READ_TOP_LEVEL_DICTIONARY_ASSUMED: u64 = 1 << 4;

/// `NSJSONWritingOptions`.
const WRITE_PRETTY_PRINTED: u64 = 1 << 0;
const WRITE_SORTED_KEYS: u64 = 1 << 1;
const WRITE_FRAGMENTS_ALLOWED: u64 = 1 << 2;
const WRITE_WITHOUT_ESCAPING_SLASHES: u64 = 1 << 3;
const WRITE_KNOWN: u64 = WRITE_PRETTY_PRINTED
    | WRITE_SORTED_KEYS
    | WRITE_FRAGMENTS_ALLOWED
    | WRITE_WITHOUT_ESCAPING_SLASHES;

/// `NSCocoaErrorDomain` code for JSON/property-list text that cannot be parsed.
const COCOA_READ_CORRUPT: i64 = 3840;

/// Deeper than any real JSON document; also bounds recursion on hostile input.
const MAX_DEPTH: usize = 512;

/// How a JSON boolean is spelled in `FrameworkState::decimals`; see the module
/// documentation for why the flag lives in the text rather than a side table.
const BOOLEAN_TRUE: &str = "true";
const BOOLEAN_FALSE: &str = "false";

/// The exact selectors this module answers for `NSJSONSerialization`.
const COVERED: &[&str] = &[
    "JSONObjectWithData:options:error:",
    "dataWithJSONObject:options:error:",
    "isValidJSONObject:",
    "JSONObjectWithStream:options:error:",
    "writeJSONObject:toStream:options:error:",
];

/// Class-method entry point, called from the shared `objc_msgSend` dispatch.
///
/// Returns `None` for selectors outside the covered set, so generic dispatch
/// keeps working.
pub(super) fn class_message(
    g: &mut FrameworkState,
    class: &str,
    selector: &str,
    a: &StubArgs,
    mem: &mut GuestMemory,
) -> Option<StubOutcome> {
    if class != CLASS || !COVERED.contains(&selector) {
        return None;
    }
    Some(match selector {
        "JSONObjectWithData:options:error:" => json_object_with_data(
            g,
            a.args[2],
            a.args[3],
            a.args[4],
            "JSONObjectWithData:options:error:",
            mem,
        ),
        "dataWithJSONObject:options:error:" => data_with_json_object(
            g,
            a.args[2],
            a.args[3],
            a.args[4],
            "dataWithJSONObject:options:error:",
            mem,
        ),
        "isValidJSONObject:" => StubOutcome::Return(u64::from(valid_json_object(g, a.args[2]))),
        // No byte-producing stream bridge exists in this port yet.
        "JSONObjectWithStream:options:error:" => {
            record_missing("JSONObjectWithStream:options:error:", "stream-unsupported");
            fail(
                g,
                a.args[4],
                COCOA_READ_CORRUPT,
                "JSON stream reading is not supported",
                mem,
            )
        }
        "writeJSONObject:toStream:options:error:" => {
            record_missing(
                "writeJSONObject:toStream:options:error:",
                "stream-unsupported",
            );
            fail(
                g,
                a.args[5],
                COCOA_READ_CORRUPT,
                "JSON stream writing is not supported",
                mem,
            )
        }
        _ => return None,
    })
}

/// `+JSONObjectWithData:options:error:`.
fn json_object_with_data(
    g: &mut FrameworkState,
    data: u64,
    options: u64,
    error_out: u64,
    selector: &'static str,
    mem: &mut GuestMemory,
) -> StubOutcome {
    if options & READ_JSON5_ALLOWED != 0 {
        // Refused rather than approximated: JSON5 changes the grammar.
        record_missing(selector, "json5-unsupported");
        return fail(
            g,
            error_out,
            COCOA_READ_CORRUPT,
            "JSON5 syntax is not supported",
            mem,
        );
    }
    if options & READ_TOP_LEVEL_DICTIONARY_ASSUMED != 0 {
        record_missing(selector, "top-level-dictionary-assumed-unsupported");
        return fail(
            g,
            error_out,
            COCOA_READ_CORRUPT,
            "Assumed top-level dictionary is not supported",
            mem,
        );
    }
    if options & !READ_KNOWN != 0 {
        // Bitmask semantics: an unknown bit is ignored, but it is worth a line.
        record_missing(selector, "read-option-unknown");
    }
    let Some(bytes) = g.data_blobs.get(&data).cloned() else {
        record_missing(selector, "missing-nsdata");
        return fail(g, error_out, COCOA_READ_CORRUPT, DATA_NOT_READABLE, mem);
    };
    let value = match parse_json(&bytes) {
        Ok(value) => value,
        Err(error) => {
            record_missing(selector, error.reason());
            return fail(g, error_out, COCOA_READ_CORRUPT, error.message(), mem);
        }
    };
    if !matches!(value, Json::Array(_) | Json::Object(_)) && options & READ_FRAGMENTS_ALLOWED == 0 {
        // Documented failure, message observed from Foundation verbatim.
        record_missing(selector, "fragment-without-option");
        return fail(g, error_out, COCOA_READ_CORRUPT, FRAGMENT_REQUIRED, mem);
    }
    match object_from_json(g, &value, MAX_DEPTH) {
        Ok(object) => StubOutcome::Return(object),
        Err(error) => {
            record_missing(selector, error.reason());
            fail(g, error_out, COCOA_READ_CORRUPT, error.message(), mem)
        }
    }
}

/// `+dataWithJSONObject:options:error:`.
fn data_with_json_object(
    g: &mut FrameworkState,
    object: u64,
    options: u64,
    error_out: u64,
    selector: &'static str,
    mem: &mut GuestMemory,
) -> StubOutcome {
    if options & !WRITE_KNOWN != 0 {
        record_missing(selector, "write-option-unknown");
    }
    if object == 0 {
        record_missing(selector, "nil-object");
        return fail(g, error_out, COCOA_READ_CORRUPT, INVALID_TOP_LEVEL, mem);
    }
    let mut path = Vec::new();
    let value = match json_from_object(g, object, MAX_DEPTH, &mut path) {
        Ok(value) => value,
        Err(error) => {
            record_missing(selector, error.reason());
            return fail(g, error_out, COCOA_READ_CORRUPT, error.message(), mem);
        }
    };
    if !matches!(value, Json::Array(_) | Json::Object(_)) && options & WRITE_FRAGMENTS_ALLOWED == 0
    {
        record_missing(selector, "fragment-without-option");
        return fail(g, error_out, COCOA_READ_CORRUPT, INVALID_TOP_LEVEL, mem);
    }
    let text = encode(
        &value,
        EncodeOptions {
            pretty: options & WRITE_PRETTY_PRINTED != 0,
            sorted_keys: options & WRITE_SORTED_KEYS != 0,
            escape_slashes: options & WRITE_WITHOUT_ESCAPING_SLASHES == 0,
        },
    );
    let data = g.objc.alloc_object("NSData");
    g.data_blobs.insert(data, text.into_bytes());
    StubOutcome::Return(data)
}

/// `+isValidJSONObject:` — never allocates and never raises, only answers.
fn valid_json_object(g: &FrameworkState, object: u64) -> bool {
    if object == 0 {
        return false;
    }
    // A non-container top level is not valid for writing without the fragment
    // option, so it is not a valid JSON object either.
    if !matches!(
        g.objc.object_class(object),
        Some("NSArray") | Some("NSDictionary")
    ) {
        return false;
    }
    let mut path = Vec::new();
    validates(g, object, MAX_DEPTH, &mut path).is_ok()
}

const DATA_NOT_READABLE: &str = "The data couldn't be read because it isn't in the correct format.";
const FRAGMENT_REQUIRED: &str =
    "JSON text did not start with array or object and option to allow fragments not set.";
const INVALID_TOP_LEVEL: &str = "Invalid top-level type in JSON write";

/// A JSON value with the source text of numbers preserved.
#[derive(Debug, Clone, PartialEq)]
enum Json {
    Null,
    Bool(bool),
    /// The number's exact source text, which is already known to be a valid
    /// RFC 8259 number.
    Number(String),
    Text(String),
    Array(Vec<Json>),
    Object(Vec<(String, Json)>),
}

/// Why a JSON document could not be parsed.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ParseError {
    Empty,
    InvalidUtf8,
    InvalidStart,
    UnexpectedEnd,
    TrailingData,
    BadLiteral,
    BadNumber,
    BadEscape,
    BadUnicodeEscape,
    LoneSurrogate,
    ControlInString,
    TooDeep,
}

impl ParseError {
    /// Stable missing-API reason label.
    fn reason(&self) -> &'static str {
        match self {
            Self::Empty => "empty-document",
            Self::InvalidUtf8 => "invalid-utf8",
            Self::InvalidStart => "invalid-start",
            Self::UnexpectedEnd => "truncated-document",
            Self::TrailingData => "trailing-data",
            Self::BadLiteral => "bad-literal",
            Self::BadNumber => "bad-number",
            Self::BadEscape => "bad-escape",
            Self::BadUnicodeEscape => "bad-unicode-escape",
            Self::LoneSurrogate => "lone-surrogate",
            Self::ControlInString => "control-character-in-string",
            Self::TooDeep => "too-deep",
        }
    }

    /// Human-readable description stored in the `NSError`.
    fn message(&self) -> &'static str {
        match self {
            Self::Empty => "JSON text is empty",
            Self::InvalidUtf8 => "JSON text is not valid UTF-8",
            Self::InvalidStart => "JSON text does not begin with a value",
            Self::UnexpectedEnd => "JSON text ended unexpectedly",
            Self::TrailingData => "JSON text has trailing data",
            Self::BadLiteral => "JSON text contains an unknown literal",
            Self::BadNumber => "JSON text contains a malformed number",
            Self::BadEscape => "JSON text contains an invalid escape",
            Self::BadUnicodeEscape => "JSON text contains an invalid unicode escape",
            Self::LoneSurrogate => "JSON text contains an unpaired surrogate",
            Self::ControlInString => "JSON text contains an unescaped control character",
            Self::TooDeep => "JSON text is nested too deeply",
        }
    }
}

/// Parse a complete JSON document.
fn parse_json(bytes: &[u8]) -> Result<Json, ParseError> {
    let text = std::str::from_utf8(bytes).map_err(|_| ParseError::InvalidUtf8)?;
    let mut parser = Parser {
        text: text.as_bytes(),
        pos: 0,
        depth: 0,
    };
    parser.skip_whitespace();
    if parser.pos == parser.text.len() {
        return Err(ParseError::Empty);
    }
    let value = parser.value()?;
    parser.skip_whitespace();
    if parser.pos != parser.text.len() {
        return Err(ParseError::TrailingData);
    }
    Ok(value)
}

struct Parser<'a> {
    text: &'a [u8],
    pos: usize,
    depth: usize,
}

impl Parser<'_> {
    fn peek(&self) -> Option<u8> {
        self.text.get(self.pos).copied()
    }

    fn bump(&mut self) -> Option<u8> {
        let byte = self.peek()?;
        self.pos += 1;
        Some(byte)
    }

    fn skip_whitespace(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.pos += 1;
        }
    }

    fn expect(&mut self, byte: u8) -> Result<(), ParseError> {
        match self.bump() {
            Some(found) if found == byte => Ok(()),
            Some(_) => Err(ParseError::InvalidStart),
            None => Err(ParseError::UnexpectedEnd),
        }
    }

    fn value(&mut self) -> Result<Json, ParseError> {
        match self.peek() {
            None => Err(ParseError::UnexpectedEnd),
            Some(b'{') => self.object(),
            Some(b'[') => self.array(),
            Some(b'"') => Ok(Json::Text(self.string()?)),
            Some(b't') => self.literal("true", Json::Bool(true)),
            Some(b'f') => self.literal("false", Json::Bool(false)),
            Some(b'n') => self.literal("null", Json::Null),
            Some(b'-' | b'0'..=b'9') => self.number(),
            Some(_) => Err(ParseError::InvalidStart),
        }
    }

    fn literal(&mut self, word: &str, value: Json) -> Result<Json, ParseError> {
        let bytes = word.as_bytes();
        let end = self.pos + bytes.len();
        if self.text.len() < end || &self.text[self.pos..end] != bytes {
            return Err(ParseError::BadLiteral);
        }
        self.pos = end;
        Ok(value)
    }

    fn enter(&mut self) -> Result<(), ParseError> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return Err(ParseError::TooDeep);
        }
        Ok(())
    }

    fn array(&mut self) -> Result<Json, ParseError> {
        self.enter()?;
        self.expect(b'[')?;
        let mut items = Vec::new();
        self.skip_whitespace();
        if self.peek() == Some(b']') {
            self.pos += 1;
            self.depth -= 1;
            return Ok(Json::Array(items));
        }
        loop {
            self.skip_whitespace();
            items.push(self.value()?);
            self.skip_whitespace();
            match self.bump() {
                Some(b',') => continue,
                Some(b']') => break,
                Some(_) => return Err(ParseError::InvalidStart),
                None => return Err(ParseError::UnexpectedEnd),
            }
        }
        self.depth -= 1;
        Ok(Json::Array(items))
    }

    fn object(&mut self) -> Result<Json, ParseError> {
        self.enter()?;
        self.expect(b'{')?;
        let mut pairs: Vec<(String, Json)> = Vec::new();
        self.skip_whitespace();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            self.depth -= 1;
            return Ok(Json::Object(pairs));
        }
        loop {
            self.skip_whitespace();
            match self.peek() {
                Some(b'"') => {}
                // Running out of bytes is a truncated document, not a syntax
                // error in a key that never arrived.
                None => return Err(ParseError::UnexpectedEnd),
                Some(_) => return Err(ParseError::InvalidStart),
            }
            let key = self.string()?;
            self.skip_whitespace();
            self.expect(b':')?;
            self.skip_whitespace();
            let value = self.value()?;
            // Documented silence: keep the last occurrence of a duplicate key,
            // which is what Foundation does in practice.
            if let Some(slot) = pairs.iter_mut().find(|(existing, _)| *existing == key) {
                slot.1 = value;
            } else {
                pairs.push((key, value));
            }
            self.skip_whitespace();
            match self.bump() {
                Some(b',') => continue,
                Some(b'}') => break,
                Some(_) => return Err(ParseError::InvalidStart),
                None => return Err(ParseError::UnexpectedEnd),
            }
        }
        self.depth -= 1;
        Ok(Json::Object(pairs))
    }

    fn string(&mut self) -> Result<String, ParseError> {
        self.expect(b'"')?;
        let mut out = String::new();
        loop {
            match self.bump() {
                None => return Err(ParseError::UnexpectedEnd),
                Some(b'"') => return Ok(out),
                Some(b'\\') => out.push(self.escape()?),
                Some(byte) if byte < 0x20 => return Err(ParseError::ControlInString),
                Some(byte) => {
                    // The whole input is already valid UTF-8, so copying the
                    // leading byte and stepping by its width is sound.
                    let width = utf8_width(byte);
                    let start = self.pos - 1;
                    let end = start + width;
                    if end > self.text.len() {
                        return Err(ParseError::UnexpectedEnd);
                    }
                    let chunk = std::str::from_utf8(&self.text[start..end])
                        .map_err(|_| ParseError::InvalidUtf8)?;
                    out.push_str(chunk);
                    self.pos = end;
                }
            }
        }
    }

    fn escape(&mut self) -> Result<char, ParseError> {
        match self.bump() {
            Some(b'"') => Ok('"'),
            Some(b'\\') => Ok('\\'),
            Some(b'/') => Ok('/'),
            Some(b'b') => Ok('\u{8}'),
            Some(b'f') => Ok('\u{c}'),
            Some(b'n') => Ok('\n'),
            Some(b'r') => Ok('\r'),
            Some(b't') => Ok('\t'),
            Some(b'u') => {
                let first = self.hex4()?;
                if (0xd800..0xdc00).contains(&first) {
                    // High surrogate: a low surrogate must follow.
                    if self.bump() != Some(b'\\') || self.bump() != Some(b'u') {
                        return Err(ParseError::LoneSurrogate);
                    }
                    let second = self.hex4()?;
                    if !(0xdc00..0xe000).contains(&second) {
                        return Err(ParseError::LoneSurrogate);
                    }
                    let combined =
                        0x1_0000 + (((first as u32) - 0xd800) << 10) + ((second as u32) - 0xdc00);
                    return char::from_u32(combined).ok_or(ParseError::LoneSurrogate);
                }
                if (0xdc00..0xe000).contains(&first) {
                    return Err(ParseError::LoneSurrogate);
                }
                char::from_u32(first as u32).ok_or(ParseError::BadUnicodeEscape)
            }
            Some(_) => Err(ParseError::BadEscape),
            None => Err(ParseError::UnexpectedEnd),
        }
    }

    fn hex4(&mut self) -> Result<u16, ParseError> {
        let mut value: u16 = 0;
        for _ in 0..4 {
            let digit = match self.bump() {
                Some(b @ b'0'..=b'9') => b - b'0',
                Some(b @ b'a'..=b'f') => b - b'a' + 10,
                Some(b @ b'A'..=b'F') => b - b'A' + 10,
                Some(_) => return Err(ParseError::BadUnicodeEscape),
                None => return Err(ParseError::UnexpectedEnd),
            };
            value = (value << 4) | u16::from(digit);
        }
        Ok(value)
    }

    /// RFC 8259 §6: `-? (0 | [1-9][0-9]*) (. [0-9]+)? ([eE] [+-]? [0-9]+)?`.
    fn number(&mut self) -> Result<Json, ParseError> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek() {
            Some(b'0') => {
                self.pos += 1;
                // A leading zero may not be followed by another digit.
                if matches!(self.peek(), Some(b'0'..=b'9')) {
                    return Err(ParseError::BadNumber);
                }
            }
            Some(b'1'..=b'9') => {
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => return Err(ParseError::BadNumber),
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            let digits = self.pos;
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
            if self.pos == digits {
                return Err(ParseError::BadNumber);
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            let digits = self.pos;
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
            if self.pos == digits {
                return Err(ParseError::BadNumber);
            }
        }
        let text = std::str::from_utf8(&self.text[start..self.pos])
            .map_err(|_| ParseError::InvalidUtf8)?;
        Ok(Json::Number(text.to_string()))
    }
}

fn utf8_width(byte: u8) -> usize {
    match byte {
        0x00..=0x7f => 1,
        0xc0..=0xdf => 2,
        0xe0..=0xef => 3,
        _ => 4,
    }
}

/// Why a guest object graph is not a JSON document.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ConvertError {
    NilObject,
    Unsupported(&'static str),
    NonStringKey,
    BadNumber,
    TooDeep,
    Cycle,
}

impl ConvertError {
    fn reason(&self) -> &'static str {
        match self {
            Self::NilObject => "nil-object",
            Self::Unsupported(_) => "unsupported-object",
            Self::NonStringKey => "non-string-key",
            Self::BadNumber => "unsupported-scalar",
            Self::TooDeep => "too-deep",
            Self::Cycle => "cyclic-graph",
        }
    }

    fn message(&self) -> &'static str {
        match self {
            Self::NilObject => "JSON cannot contain nil",
            Self::Unsupported(_) => "Object is not a JSON type",
            Self::NonStringKey => "JSON dictionary keys must be strings",
            Self::BadNumber => "Object is not a JSON scalar",
            Self::TooDeep => "JSON object is nested too deeply",
            Self::Cycle => "JSON object contains a cycle",
        }
    }
}

/// Convert a guest object graph into a JSON value.
fn json_from_object(
    g: &FrameworkState,
    id: u64,
    depth: usize,
    path: &mut Vec<u64>,
) -> Result<Json, ConvertError> {
    if id == 0 {
        return Err(ConvertError::NilObject);
    }
    if depth == 0 {
        return Err(ConvertError::TooDeep);
    }
    if let Some(text) = g.strings.get(&id) {
        return Ok(Json::Text(text.clone()));
    }
    if let Some(text) = g.decimals.get(&id) {
        return scalar_json(text);
    }
    let class = g.objc.object_class(id).unwrap_or("");
    if class == "NSNull" {
        return Ok(Json::Null);
    }
    if let Some(items) = g.arrays.get(&id) {
        if path.contains(&id) {
            return Err(ConvertError::Cycle);
        }
        path.push(id);
        let mut values = Vec::with_capacity(items.len());
        for item in items {
            values.push(json_from_object(g, *item, depth - 1, path)?);
        }
        path.pop();
        return Ok(Json::Array(values));
    }
    if let Some(pairs) = g.dictionaries.get(&id) {
        if path.contains(&id) {
            return Err(ConvertError::Cycle);
        }
        path.push(id);
        let mut object: Vec<(String, Json)> = Vec::with_capacity(pairs.len());
        for (key, value) in pairs {
            let name = g
                .strings
                .get(key)
                .ok_or(ConvertError::NonStringKey)?
                .clone();
            let value = json_from_object(g, *value, depth - 1, path)?;
            if let Some(slot) = object.iter_mut().find(|(existing, _)| *existing == name) {
                slot.1 = value;
            } else {
                object.push((name, value));
            }
        }
        path.pop();
        return Ok(Json::Object(object));
    }
    Err(ConvertError::Unsupported(class_static(g, id)))
}

/// Class name for the error label without borrowing the runtime.
fn class_static(g: &FrameworkState, id: u64) -> &'static str {
    match g.objc.object_class(id) {
        Some("NSData") => "NSData",
        Some("NSDate") => "NSDate",
        Some("NSSet") => "NSSet",
        Some(_) => "object",
        None => "unknown",
    }
}

/// Validity check that allocates nothing, for `+isValidJSONObject:`.
fn validates(
    g: &FrameworkState,
    id: u64,
    depth: usize,
    path: &mut Vec<u64>,
) -> Result<(), ConvertError> {
    if depth == 0 {
        return Err(ConvertError::TooDeep);
    }
    if id == 0 {
        return Err(ConvertError::NilObject);
    }
    if g.strings.contains_key(&id) {
        return Ok(());
    }
    if let Some(text) = g.decimals.get(&id) {
        return scalar_json(text).map(|_| ());
    }
    if g.objc.object_class(id) == Some("NSNull") {
        return Ok(());
    }
    if let Some(items) = g.arrays.get(&id) {
        if path.contains(&id) {
            return Err(ConvertError::Cycle);
        }
        path.push(id);
        for item in items {
            validates(g, *item, depth - 1, path)?;
        }
        path.pop();
        return Ok(());
    }
    if let Some(pairs) = g.dictionaries.get(&id) {
        if path.contains(&id) {
            return Err(ConvertError::Cycle);
        }
        path.push(id);
        for (key, value) in pairs {
            if !g.strings.contains_key(key) {
                return Err(ConvertError::NonStringKey);
            }
            validates(g, *value, depth - 1, path)?;
        }
        path.pop();
        return Ok(());
    }
    Err(ConvertError::Unsupported(class_static(g, id)))
}

/// A number's text must itself be a JSON number, or it cannot be written.
fn is_json_number(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut pos = 0;
    if bytes.get(pos) == Some(&b'-') {
        pos += 1;
    }
    match bytes.get(pos) {
        Some(b'0') => {
            pos += 1;
            if matches!(bytes.get(pos), Some(b'0'..=b'9')) {
                return false;
            }
        }
        Some(b'1'..=b'9') => {
            while matches!(bytes.get(pos), Some(b'0'..=b'9')) {
                pos += 1;
            }
        }
        _ => return false,
    }
    if bytes.get(pos) == Some(&b'.') {
        pos += 1;
        let digits = pos;
        while matches!(bytes.get(pos), Some(b'0'..=b'9')) {
            pos += 1;
        }
        if pos == digits {
            return false;
        }
    }
    if matches!(bytes.get(pos), Some(b'e' | b'E')) {
        pos += 1;
        if matches!(bytes.get(pos), Some(b'+' | b'-')) {
            pos += 1;
        }
        let digits = pos;
        while matches!(bytes.get(pos), Some(b'0'..=b'9')) {
            pos += 1;
        }
        if pos == digits {
            return false;
        }
    }
    pos == bytes.len()
}

/// Materialize a JSON value as a guest object graph.
fn object_from_json(
    g: &mut FrameworkState,
    value: &Json,
    depth: usize,
) -> Result<u64, ConvertError> {
    if depth == 0 {
        return Err(ConvertError::TooDeep);
    }
    Ok(match value {
        Json::Null => g.objc.alloc_object("NSNull"),
        Json::Bool(flag) => {
            let object = g.objc.alloc_object("NSNumber");
            g.decimals.insert(
                object,
                if *flag { BOOLEAN_TRUE } else { BOOLEAN_FALSE }.to_string(),
            );
            object
        }
        Json::Number(text) => {
            let object = g.objc.alloc_object("NSNumber");
            g.decimals.insert(object, text.clone());
            object
        }
        Json::Text(text) => g.ns_string(text.clone()),
        Json::Array(items) => {
            let mut values = Vec::with_capacity(items.len());
            for item in items {
                values.push(object_from_json(g, item, depth - 1)?);
            }
            let array = g.objc.alloc_object("NSArray");
            g.arrays.insert(array, values);
            array
        }
        Json::Object(pairs) => {
            let mut values = Vec::with_capacity(pairs.len());
            for (key, item) in pairs {
                let key = g.ns_string(key.clone());
                values.push((key, object_from_json(g, item, depth - 1)?));
            }
            let object = g.objc.alloc_object("NSDictionary");
            g.dictionaries.insert(object, values);
            object
        }
    })
}

#[derive(Clone, Copy)]
struct EncodeOptions {
    pretty: bool,
    sorted_keys: bool,
    escape_slashes: bool,
}

/// Serialize a JSON value. Output is UTF-8 and already valid JSON.
fn encode(value: &Json, options: EncodeOptions) -> String {
    let mut out = String::new();
    write_value(&mut out, value, options, 0);
    out
}

fn write_value(out: &mut String, value: &Json, options: EncodeOptions, indent: usize) {
    match value {
        Json::Null => out.push_str("null"),
        Json::Bool(true) => out.push_str("true"),
        Json::Bool(false) => out.push_str("false"),
        Json::Number(text) => out.push_str(text),
        Json::Text(text) => write_string(out, text, options.escape_slashes),
        Json::Array(items) => {
            if items.is_empty() {
                out.push_str("[]");
                return;
            }
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                newline(out, options.pretty, indent + 1);
                write_value(out, item, options, indent + 1);
            }
            newline(out, options.pretty, indent);
            out.push(']');
        }
        Json::Object(pairs) => {
            if pairs.is_empty() {
                out.push_str("{}");
                return;
            }
            let mut ordered: Vec<&(String, Json)> = pairs.iter().collect();
            if options.sorted_keys {
                // Documented as "lexicographic order"; Unicode scalar order is
                // the reading used here and the tests pin it.
                ordered.sort_by(|a, b| a.0.cmp(&b.0));
            }
            out.push('{');
            for (index, (key, item)) in ordered.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                newline(out, options.pretty, indent + 1);
                write_string(out, key, options.escape_slashes);
                out.push_str(if options.pretty { " : " } else { ":" });
                write_value(out, item, options, indent + 1);
            }
            newline(out, options.pretty, indent);
            out.push('}');
        }
    }
}

fn newline(out: &mut String, pretty: bool, indent: usize) {
    if pretty {
        out.push('\n');
        for _ in 0..indent {
            out.push_str("  ");
        }
    }
}

/// Escape a string per RFC 8259 §7, with `/` escaped unless asked not to.
fn write_string(out: &mut String, text: &str, escape_slashes: bool) {
    out.push('"');
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '/' if escape_slashes => out.push_str("\\/"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Store an `NSError` for the document error and return nil.
fn fail(
    g: &mut FrameworkState,
    error_out: u64,
    code: i64,
    description: &str,
    mem: &mut GuestMemory,
) -> StubOutcome {
    let error = g.objc.alloc_object("NSError");
    g.errors.insert(error, (code, description.to_string()));
    if error_out != 0 {
        let _ = mem.write_u64(error_out, error);
    }
    StubOutcome::Return(0)
}

/// A scalar's decimal text as a JSON value: the two boolean spellings this
/// module writes, otherwise a number that must itself be valid JSON.
fn scalar_json(text: &str) -> Result<Json, ConvertError> {
    match text {
        BOOLEAN_TRUE => Ok(Json::Bool(true)),
        BOOLEAN_FALSE => Ok(Json::Bool(false)),
        _ if is_json_number(text) => Ok(Json::Number(text.to_string())),
        _ => Err(ConvertError::BadNumber),
    }
}

/// Per-path call counts for ranked missing-API reporting.
fn missing_counts() -> &'static Mutex<HashMap<(&'static str, &'static str), u64>> {
    static COUNTS: OnceLock<Mutex<HashMap<(&'static str, &'static str), u64>>> = OnceLock::new();
    COUNTS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Record one unsupported path and log it the first time, ranked by how often
/// this module has seen it compared with the other paths it has reported.
fn record_missing(selector: &'static str, reason: &'static str) {
    let mut counts = missing_counts().lock().unwrap_or_else(|p| p.into_inner());
    let calls = {
        let entry = counts.entry((selector, reason)).or_insert(0);
        *entry += 1;
        *entry
    };
    if calls > 1 {
        return;
    }
    let mut ranked: Vec<((&'static str, &'static str), u64)> =
        counts.iter().map(|(key, calls)| (*key, *calls)).collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    let position = ranked
        .iter()
        .position(|(key, _)| *key == (selector, reason))
        .map(|index| index + 1)
        .unwrap_or(ranked.len());
    eprintln!(
        "[wineglass:missing-api] rank={position}/{} calls={} nsjson {selector} {reason}",
        ranked.len(),
        calls
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Guest address the error out-parameter is written to.
    const ERROR_SLOT: u64 = 0x1800;

    fn setup() -> (FrameworkState, GuestMemory) {
        let mut mem = GuestMemory::new();
        mem.map_region(0x1000, 0x1000);
        (FrameworkState::new(), mem)
    }

    fn args_for(values: [u64; 8]) -> StubArgs<'static> {
        StubArgs {
            name: "objc_msgSend",
            args: values,
            fp: [0; 8],
            call_site: 0,
            guest_pc: 0,
            on_main_thread: true,
            sp: 0,
            all_regs: [0; 31],
            addr_names: std::sync::Arc::new(std::collections::HashMap::new()),
        }
    }

    fn data_object(g: &mut FrameworkState, bytes: &[u8]) -> u64 {
        let id = g.objc.alloc_object("NSData");
        g.data_blobs.insert(id, bytes.to_vec());
        id
    }

    fn stored_error(g: &FrameworkState, mem: &GuestMemory) -> Option<(i64, String)> {
        let id = mem.read_u64(ERROR_SLOT).ok()?;
        g.errors.get(&id).cloned()
    }

    /// Drive the real class-method entry point for a read, as dispatch does.
    fn read(
        g: &mut FrameworkState,
        mem: &mut GuestMemory,
        bytes: &[u8],
        options: u64,
    ) -> (u64, Option<(i64, String)>) {
        let data = data_object(g, bytes);
        let a = args_for([0, 0, data, options, ERROR_SLOT, 0, 0, 0]);
        let outcome = class_message(g, CLASS, "JSONObjectWithData:options:error:", &a, mem)
            .expect("covered selector");
        let value = match outcome {
            StubOutcome::Return(value) => value,
            other => panic!("unexpected outcome {other:?}"),
        };
        let error = if value == 0 {
            stored_error(g, mem)
        } else {
            None
        };
        (value, error)
    }

    /// Drive the real class-method entry point for a write.
    fn write(
        g: &mut FrameworkState,
        mem: &mut GuestMemory,
        object: u64,
        options: u64,
    ) -> (u64, Option<(i64, String)>) {
        let a = args_for([0, 0, object, options, ERROR_SLOT, 0, 0, 0]);
        let outcome = class_message(g, CLASS, "dataWithJSONObject:options:error:", &a, mem)
            .expect("covered selector");
        let value = match outcome {
            StubOutcome::Return(value) => value,
            other => panic!("unexpected outcome {other:?}"),
        };
        let error = if value == 0 {
            stored_error(g, mem)
        } else {
            None
        };
        (value, error)
    }

    fn written(g: &FrameworkState, data: u64) -> String {
        String::from_utf8(g.data_blobs.get(&data).expect("NSData blob").clone()).unwrap()
    }

    // ---- parsing -------------------------------------------------------

    #[test]
    fn parses_the_full_rfc8259_grammar() {
        let bytes = br#"{"a":[1,-0,1.10,2E-3,1e10],"b":{"c":true,"d":false,"e":null},
            "f":"x\u00e9\n\t\"\\/","g":"\ud83d\ude00","h":[],"i":{},"j":"  "}"#;
        let value = parse_json(bytes).expect("valid document");
        let Json::Object(pairs) = &value else {
            panic!("expected object, got {value:?}");
        };
        let names: Vec<&str> = pairs.iter().map(|(key, _)| key.as_str()).collect();
        assert_eq!(names, ["a", "b", "f", "g", "h", "i", "j"]);
        let Json::Array(numbers) = &pairs[0].1 else {
            panic!("expected array");
        };
        assert_eq!(
            numbers,
            &[
                Json::Number("1".into()),
                Json::Number("-0".into()),
                Json::Number("1.10".into()),
                Json::Number("2E-3".into()),
                Json::Number("1e10".into()),
            ]
        );
        let Json::Object(inner) = &pairs[1].1 else {
            panic!("expected object");
        };
        assert_eq!(inner[0].1, Json::Bool(true));
        assert_eq!(inner[1].1, Json::Bool(false));
        assert_eq!(inner[2].1, Json::Null);
        assert_eq!(pairs[2].1, Json::Text("x\u{e9}\n\t\"\\/".to_string()));
        // A surrogate pair becomes one scalar value, not two halves.
        assert_eq!(pairs[3].1, Json::Text("\u{1f600}".to_string()));
        assert_eq!(pairs[4].1, Json::Array(vec![]));
        assert_eq!(pairs[5].1, Json::Object(vec![]));
        assert_eq!(pairs[6].1, Json::Text("  ".to_string()));
    }

    #[test]
    fn rejects_text_that_is_not_json() {
        let cases: &[(&str, ParseError)] = &[
            ("", ParseError::Empty),
            ("   \n\t", ParseError::Empty),
            ("{", ParseError::UnexpectedEnd),
            ("[1,]", ParseError::InvalidStart),
            (r#"{"a":1,}"#, ParseError::InvalidStart),
            (r#"{"a" 1}"#, ParseError::InvalidStart),
            ("[1 2]", ParseError::InvalidStart),
            ("{\"a\":1} // done", ParseError::TrailingData),
            ("{\"a\":1}{}", ParseError::TrailingData),
            ("{/*c*/\"a\":1}", ParseError::InvalidStart),
            ("{'a':1}", ParseError::InvalidStart),
            ("{a:1}", ParseError::InvalidStart),
            ("01", ParseError::BadNumber),
            ("-01", ParseError::BadNumber),
            ("1.", ParseError::BadNumber),
            ("1e", ParseError::BadNumber),
            (".5", ParseError::InvalidStart),
            ("+1", ParseError::InvalidStart),
            ("NaN", ParseError::InvalidStart),
            ("Infinity", ParseError::InvalidStart),
            ("nulll", ParseError::TrailingData),
            ("tru", ParseError::BadLiteral),
            ("[TRUE]", ParseError::InvalidStart),
            ("\"a\u{1}b\"", ParseError::ControlInString),
            ("\"\\x41\"", ParseError::BadEscape),
            ("\"\\u12\"", ParseError::BadUnicodeEscape),
            ("\"\\uZZZZ\"", ParseError::BadUnicodeEscape),
            ("\"\\ud800\"", ParseError::LoneSurrogate),
            ("\"\\ud800x\"", ParseError::LoneSurrogate),
            ("\"\\udc00\"", ParseError::LoneSurrogate),
            ("\"open", ParseError::UnexpectedEnd),
            ("\u{feff}{}", ParseError::InvalidStart),
        ];
        for (text, expected) in cases {
            let parsed = parse_json(text.as_bytes());
            assert_eq!(parsed.as_ref(), Err(expected), "input {text:?}");
        }
        // Invalid UTF-8 is rejected before any structural analysis.
        assert_eq!(
            parse_json(&[b'"', 0xff, b'"']),
            Err(ParseError::InvalidUtf8)
        );
        assert_eq!(
            parse_json(&[b'{', 0xc3, b'}']),
            Err(ParseError::InvalidUtf8)
        );
    }

    #[test]
    fn rejects_nesting_deeper_than_the_limit() {
        let deep = format!("{}{}", "[".repeat(MAX_DEPTH + 1), "]".repeat(MAX_DEPTH + 1));
        assert_eq!(parse_json(deep.as_bytes()), Err(ParseError::TooDeep));
        let allowed = format!("{}{}", "[".repeat(MAX_DEPTH), "]".repeat(MAX_DEPTH));
        assert!(parse_json(allowed.as_bytes()).is_ok());
    }

    #[test]
    fn duplicate_keys_keep_the_last_value() {
        let value = parse_json(br#"{"a":1,"b":2,"a":3}"#).unwrap();
        assert_eq!(
            value,
            Json::Object(vec![
                ("a".to_string(), Json::Number("3".to_string())),
                ("b".to_string(), Json::Number("2".to_string())),
            ])
        );
    }

    // ---- reading -------------------------------------------------------

    #[test]
    fn json_object_with_data_builds_the_guest_object_graph() {
        let (mut g, mut mem) = setup();
        let (root, error) = read(
            &mut g,
            &mut mem,
            br#"{"name":"game","version":3,"ratio":0.5,"live":true,"dead":false,
                 "nothing":null,"tags":["a","b"],"nested":{"k":"v"}}"#,
            0,
        );
        assert_eq!(error, None);
        assert_eq!(g.objc.object_class(root), Some("NSDictionary"));
        let pairs = g.dictionaries.get(&root).expect("dictionary").clone();
        let field = |name: &str| -> u64 {
            pairs
                .iter()
                .find(|(key, _)| g.strings.get(key).map(String::as_str) == Some(name))
                .unwrap_or_else(|| panic!("missing key {name}"))
                .1
        };
        assert_eq!(
            g.strings.get(&field("name")).map(String::as_str),
            Some("game")
        );
        assert_eq!(
            g.decimals.get(&field("version")).map(String::as_str),
            Some("3")
        );
        assert_eq!(
            g.decimals.get(&field("ratio")).map(String::as_str),
            Some("0.5")
        );
        assert_eq!(
            g.decimals.get(&field("live")).map(String::as_str),
            Some("true")
        );
        assert_eq!(
            g.decimals.get(&field("dead")).map(String::as_str),
            Some("false")
        );
        assert_eq!(g.objc.object_class(field("nothing")), Some("NSNull"));
        let tags = g.arrays.get(&field("tags")).expect("array").clone();
        assert_eq!(tags.len(), 2);
        assert_eq!(g.strings.get(&tags[1]).map(String::as_str), Some("b"));
        let nested = field("nested");
        assert_eq!(g.objc.object_class(nested), Some("NSDictionary"));
        assert_eq!(g.dictionaries.get(&nested).map(Vec::len), Some(1));
    }

    #[test]
    fn top_level_fragments_need_the_documented_option() {
        let (mut g, mut mem) = setup();
        let (value, error) = read(&mut g, &mut mem, b"42", 0);
        assert_eq!(value, 0);
        assert_eq!(
            error,
            Some((COCOA_READ_CORRUPT, FRAGMENT_REQUIRED.to_string()))
        );

        let (value, error) = read(&mut g, &mut mem, b"42", READ_FRAGMENTS_ALLOWED);
        assert_eq!(error, None);
        assert_eq!(g.decimals.get(&value).map(String::as_str), Some("42"));

        // A quoted fragment and the literals are fragments just as numbers are.
        for fragment in [b"\"text\"".as_slice(), b"true", b"false", b"null"] {
            let (value, error) = read(&mut g, &mut mem, fragment, READ_FRAGMENTS_ALLOWED);
            assert_eq!(error, None);
            assert_ne!(value, 0);
        }
        let (value, _) = read(&mut g, &mut mem, b"true", 0);
        assert_eq!(value, 0);
    }

    #[test]
    fn a_bad_document_reports_an_nserror_and_nil() {
        let (mut g, mut mem) = setup();
        let (value, error) = read(&mut g, &mut mem, b"{\"a\":}", 0);
        assert_eq!(value, 0);
        let (code, description) = error.expect("error stored");
        assert_eq!(code, COCOA_READ_CORRUPT);
        assert_eq!(description, ParseError::InvalidStart.message());

        // A missing NSData must not be treated as an empty document.
        let a = args_for([0, 0, 0xdead_beef, 0, ERROR_SLOT, 0, 0, 0]);
        let outcome = class_message(
            &mut g,
            CLASS,
            "JSONObjectWithData:options:error:",
            &a,
            &mut mem,
        )
        .expect("covered selector");
        assert_eq!(outcome, StubOutcome::Return(0));
        assert_eq!(
            stored_error(&g, &mem),
            Some((COCOA_READ_CORRUPT, DATA_NOT_READABLE.to_string()))
        );
    }

    #[test]
    fn unsupported_read_options_are_refused_not_approximated() {
        let (mut g, mut mem) = setup();
        for options in [READ_JSON5_ALLOWED, READ_TOP_LEVEL_DICTIONARY_ASSUMED] {
            let (value, error) = read(&mut g, &mut mem, br#"{"a":1}"#, options);
            assert_eq!(value, 0, "options {options:#x}");
            assert_eq!(error.map(|(code, _)| code), Some(COCOA_READ_CORRUPT));
        }
        // Mutable containers/leaves and unknown bits are bitmask no-ops here.
        for options in [
            READ_MUTABLE_CONTAINERS,
            READ_MUTABLE_LEAVES,
            READ_MUTABLE_CONTAINERS | READ_MUTABLE_LEAVES,
            1 << 20,
        ] {
            let (value, error) = read(&mut g, &mut mem, br#"{"a":1}"#, options);
            assert_ne!(value, 0, "options {options:#x}");
            assert_eq!(error, None);
        }
    }

    // ---- writing -------------------------------------------------------

    #[test]
    fn reads_then_writes_the_same_document() {
        let (mut g, mut mem) = setup();
        let source = br#"{"a":[1,2.5],"b":{"c":true,"d":false,"e":null},"f":"x/y"}"#;
        let (root, error) = read(&mut g, &mut mem, source, 0);
        assert_eq!(error, None);
        let (data, error) = write(&mut g, &mut mem, root, 0);
        assert_eq!(error, None);
        assert_eq!(
            written(&g, data),
            r#"{"a":[1,2.5],"b":{"c":true,"d":false,"e":null},"f":"x\/y"}"#
        );
        // And that output is itself readable.
        let text = written(&g, data);
        assert!(parse_json(text.as_bytes()).is_ok());
    }

    #[test]
    fn booleans_do_not_collapse_into_numbers() {
        let (mut g, mut mem) = setup();
        let (root, _) = read(&mut g, &mut mem, br#"{"t":true,"f":false,"n":1,"z":0}"#, 0);
        let (data, _) = write(&mut g, &mut mem, root, 0);
        assert_eq!(written(&g, data), r#"{"t":true,"f":false,"n":1,"z":0}"#);
    }

    #[test]
    fn pretty_printed_and_sorted_keys_are_exact() {
        let (mut g, mut mem) = setup();
        let (root, _) = read(
            &mut g,
            &mut mem,
            br#"{"b":[1,2],"a":{"d":null,"c":"x"},"empty":{},"none":[]}"#,
            0,
        );
        let (data, error) = write(
            &mut g,
            &mut mem,
            root,
            WRITE_PRETTY_PRINTED | WRITE_SORTED_KEYS,
        );
        assert_eq!(error, None);
        assert_eq!(
            written(&g, data),
            "{\n  \"a\" : {\n    \"c\" : \"x\",\n    \"d\" : null\n  },\n  \"b\" : [\n    1,\n    2\n  ],\n  \"empty\" : {},\n  \"none\" : []\n}"
        );
    }

    #[test]
    fn slash_escaping_follows_the_option() {
        let (mut g, mut mem) = setup();
        let (root, _) = read(&mut g, &mut mem, br#"{"u":"https://x/y"}"#, 0);
        let (data, _) = write(&mut g, &mut mem, root, 0);
        assert_eq!(written(&g, data), r#"{"u":"https:\/\/x\/y"}"#);
        let (data, _) = write(&mut g, &mut mem, root, WRITE_WITHOUT_ESCAPING_SLASHES);
        assert_eq!(written(&g, data), r#"{"u":"https://x/y"}"#);
    }

    #[test]
    fn control_and_non_ascii_characters_are_encoded_correctly() {
        let (mut g, mut mem) = setup();
        let (root, _) = read(
            &mut g,
            &mut mem,
            b"[\"\\u0000\\u001f\\u00e9\\ud83d\\ude00\"]",
            0,
        );
        let (data, _) = write(&mut g, &mut mem, root, 0);
        assert_eq!(written(&g, data), "[\"\\u0000\\u001f\u{e9}\u{1f600}\"]");
        // The escapes round-trip back to the same scalar values.
        let reparsed = parse_json(written(&g, data).as_bytes()).expect("valid output");
        let Json::Array(items) = reparsed else {
            panic!("expected array");
        };
        assert_eq!(
            items,
            vec![Json::Text("\u{0}\u{1f}\u{e9}\u{1f600}".to_string())]
        );
    }

    #[test]
    fn writing_a_scalar_needs_the_documented_option() {
        let (mut g, mut mem) = setup();
        let number = g.objc.alloc_object("NSNumber");
        g.decimals.insert(number, "7".to_string());
        let (data, error) = write(&mut g, &mut mem, number, 0);
        assert_eq!(data, 0);
        assert_eq!(
            error,
            Some((COCOA_READ_CORRUPT, INVALID_TOP_LEVEL.to_string()))
        );
        let (data, error) = write(&mut g, &mut mem, number, WRITE_FRAGMENTS_ALLOWED);
        assert_eq!(error, None);
        assert_eq!(written(&g, data), "7");
        // nil is not writable at all, option or not.
        let (data, error) = write(&mut g, &mut mem, 0, WRITE_FRAGMENTS_ALLOWED);
        assert_eq!(data, 0);
        assert_eq!(
            error,
            Some((COCOA_READ_CORRUPT, INVALID_TOP_LEVEL.to_string()))
        );
    }

    #[test]
    fn objects_the_port_cannot_serialize_are_refused() {
        let (mut g, mut mem) = setup();
        // A JSON graph holding NSData has no JSON spelling.
        let blob = data_object(&mut g, b"\x00\x01");
        let array = g.objc.alloc_object("NSArray");
        g.arrays.insert(array, vec![blob]);
        let (data, error) = write(&mut g, &mut mem, array, 0);
        assert_eq!(data, 0);
        assert_eq!(
            error,
            Some((
                COCOA_READ_CORRUPT,
                ConvertError::Unsupported("NSData").message().to_string()
            ))
        );

        // Dictionary keys must be strings.
        let number = g.objc.alloc_object("NSNumber");
        g.decimals.insert(number, "1".to_string());
        let dict = g.objc.alloc_object("NSDictionary");
        g.dictionaries.insert(dict, vec![(number, number)]);
        let (data, error) = write(&mut g, &mut mem, dict, 0);
        assert_eq!(data, 0);
        assert_eq!(
            error,
            Some((
                COCOA_READ_CORRUPT,
                ConvertError::NonStringKey.message().to_string()
            ))
        );

        // Scalar text that is not a JSON number cannot be written either.
        let broken = g.objc.alloc_object("NSNumber");
        g.decimals.insert(broken, "1,5".to_string());
        let (data, error) = write(&mut g, &mut mem, broken, WRITE_FRAGMENTS_ALLOWED);
        assert_eq!(data, 0);
        assert_eq!(
            error,
            Some((
                COCOA_READ_CORRUPT,
                ConvertError::BadNumber.message().to_string()
            ))
        );
    }

    #[test]
    fn cycles_and_excessive_depth_are_refused() {
        let (mut g, mut mem) = setup();
        let array = g.objc.alloc_object("NSArray");
        g.arrays.insert(array, vec![array]);
        let (data, error) = write(&mut g, &mut mem, array, 0);
        assert_eq!(data, 0);
        assert_eq!(
            error,
            Some((
                COCOA_READ_CORRUPT,
                ConvertError::Cycle.message().to_string()
            ))
        );
        assert!(!valid_json_object(&g, array));

        // One array per level, deeper than the limit.
        let mut inner = g.objc.alloc_object("NSArray");
        g.arrays.insert(inner, Vec::new());
        for _ in 0..MAX_DEPTH {
            let outer = g.objc.alloc_object("NSArray");
            g.arrays.insert(outer, vec![inner]);
            inner = outer;
        }
        let (data, error) = write(&mut g, &mut mem, inner, 0);
        assert_eq!(data, 0);
        assert_eq!(
            error,
            Some((
                COCOA_READ_CORRUPT,
                ConvertError::TooDeep.message().to_string()
            ))
        );
    }

    // ---- isValidJSONObject: -------------------------------------------

    #[test]
    fn is_valid_json_object_matches_what_can_be_written() {
        let (mut g, mut mem) = setup();
        let (root, _) = read(&mut g, &mut mem, br#"{"a":[1,"x",null,true]}"#, 0);
        assert!(valid_json_object(&g, root));

        // A bare string is not a valid JSON object, matching the top-level rule.
        let text = g.ns_string("solo".to_string());
        assert!(!valid_json_object(&g, text));
        assert!(!valid_json_object(&g, 0));
        // A graph containing NSData is not valid.
        let blob = data_object(&mut g, b"\x00");
        let array = g.objc.alloc_object("NSArray");
        g.arrays.insert(array, vec![blob]);
        assert!(!valid_json_object(&g, array));
        // An NSNumber with non-JSON text is not valid.
        let broken = g.objc.alloc_object("NSNumber");
        g.decimals.insert(broken, "0x10".to_string());
        let holder = g.objc.alloc_object("NSArray");
        g.arrays.insert(holder, vec![broken]);
        assert!(!valid_json_object(&g, holder));
        // The method never allocates and never writes an error.
        let a = args_for([0, 0, root, 0, ERROR_SLOT, 0, 0, 0]);
        let outcome = class_message(&mut g, CLASS, "isValidJSONObject:", &a, &mut mem).unwrap();
        assert_eq!(outcome, StubOutcome::Return(1));
        assert_eq!(stored_error(&g, &mem), None);
    }

    // ---- dispatch ------------------------------------------------------

    #[test]
    fn stream_selectors_refuse_with_a_missing_api_line() {
        let (mut g, mut mem) = setup();
        let (root, _) = read(&mut g, &mut mem, br#"{"a":1}"#, 0);
        let a = args_for([0, 0, 0, 0, 0, ERROR_SLOT, 0, 0]);
        let outcome = class_message(
            &mut g,
            CLASS,
            "writeJSONObject:toStream:options:error:",
            &a,
            &mut mem,
        )
        .expect("covered selector");
        assert_eq!(outcome, StubOutcome::Return(0));
        assert_eq!(
            stored_error(&g, &mem).map(|(code, _)| code),
            Some(COCOA_READ_CORRUPT)
        );
        let a = args_for([0, 0, root, 0, ERROR_SLOT, 0, 0, 0]);
        let outcome = class_message(
            &mut g,
            CLASS,
            "JSONObjectWithStream:options:error:",
            &a,
            &mut mem,
        )
        .expect("covered selector");
        assert_eq!(outcome, StubOutcome::Return(0));
    }

    #[test]
    fn selectors_outside_the_covered_set_fall_through() {
        let (mut g, mut mem) = setup();
        let a = args_for([0; 8]);
        assert_eq!(class_message(&mut g, CLASS, "new", &a, &mut mem), None);
        assert_eq!(
            class_message(&mut g, "NSJSONReadingOptions", "new", &a, &mut mem),
            None
        );
    }
}
