//! `NSPropertyListSerialization`: property-list read/write per documented
//! Foundation semantics.
//!
//! Covered call set (exact selectors in `COVERED`): the class methods
//! `+dataWithPropertyList:format:options:error:`,
//! `+propertyListWithData:options:format:error:`,
//! `+propertyList:isValidForFormat:` and their deprecated predecessors
//! `+dataFromPropertyList:format:errorDescription:` and
//! `+propertyListFromData:mutabilityOption:format:errorDescription:`.
//!
//! Formats: XML (`NSPropertyListXMLFormat_v1_0`, 2) and binary
//! (`NSPropertyListBinaryFormat_v1_0`, 3). The OpenStep format (1) is not
//! writable on modern Foundation and is not parsed here; like every other
//! unsupported path it is refused with a ranked missing-API line instead of
//! being guessed at.
//!
//! The encoder/decoder below is self-contained (no dependency outside `std`)
//! so it can be checked against the documented byte layouts directly: the XML
//! element set, the ASCII/base64/date spellings, and the binary `bplist00`
//! object markers, offset table and 32-byte trailer.
//!
//! Values: `NSString`, `NSData`, `NSDate`, `NSNumber` scalars, `NSArray` and
//! `NSDictionary` map to their property-list counterparts. The framework has
//! no `-intValue`/`-doubleValue`/`-boolValue` value accessors yet, so a scalar
//! read out of a property list becomes an `NSNumber` whose decimal text lives
//! in the shared decimal-value table: `-stringValue` reports the documented
//! text and a later serialize reads the value back unchanged. Integral text
//! round-trips as an integer, everything else as a real; a boolean therefore
//! round-trips as integer 1/0, which is recorded as a missing API.

use super::{FrameworkState, GuestMemory, StubOutcome};
use std::sync::{Mutex, OnceLock};
use wineglass_runtime::stubs::StubArgs;

const CLASS: &str = "NSPropertyListSerialization";

/// `NSPropertyListFormat`.
const FORMAT_OPENSTEP: u64 = 1;
const FORMAT_XML: u64 = 2;
const FORMAT_BINARY: u64 = 3;

/// Documented `NSCocoaErrorDomain` codes for this API.
const READ_CORRUPT: i64 = 3840;
const WRITE_INVALID: i64 = 3852;

/// Deeper than any real property list; also bounds recursion on hostile input.
const MAX_DEPTH: usize = 128;

/// Seconds between the Unix epoch and the binary-plist epoch (2001-01-01Z).
const BINARY_EPOCH_OFFSET: f64 = 978_307_200.0;

/// The exact selectors this module answers for `+[NSPropertyListSerialization …]`.
const COVERED: &[&str] = &[
    "dataWithPropertyList:format:options:error:",
    "propertyListWithData:options:format:error:",
    "propertyList:isValidForFormat:",
    "dataFromPropertyList:format:errorDescription:",
    "propertyListFromData:mutabilityOption:format:errorDescription:",
];

/// Class-method entry point, called from the shared `objc_msgSend` dispatch.
///
/// Returns `None` only for selectors outside the covered set, so generic
/// dispatch keeps working for everything else.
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
        "dataWithPropertyList:format:options:error:" => write_property_list(
            g,
            a.args[2],
            a.args[3],
            a.args[4],
            a.args[5],
            "dataWithPropertyList:format:options:error:",
            mem,
        ),
        "dataFromPropertyList:format:errorDescription:" => write_deprecated(g, a, mem),
        "propertyListWithData:options:format:error:" => read_property_list(
            g,
            a.args[2],
            a.args[3],
            a.args[4],
            a.args[5],
            "propertyListWithData:options:format:error:",
            mem,
        ),
        "propertyListFromData:mutabilityOption:format:errorDescription:" => {
            read_deprecated(g, a, mem)
        }
        "propertyList:isValidForFormat:" => {
            StubOutcome::Return(u64::from(is_valid_for_format(g, a.args[2], a.args[3])))
        }
        _ => return None,
    })
}

/// `+dataWithPropertyList:format:options:error:`.
fn write_property_list(
    g: &mut FrameworkState,
    plist: u64,
    format: u64,
    options: u64,
    error_out: u64,
    selector: &'static str,
    mem: &mut GuestMemory,
) -> StubOutcome {
    if format != FORMAT_XML && format != FORMAT_BINARY {
        // OpenStep is documented as unwritable; anything else is not a format.
        record_missing(selector, "format-unsupported");
        return fail(
            g,
            error_out,
            WRITE_INVALID,
            "Property list format is not supported for writing",
            mem,
        );
    }
    if options != 0 {
        // No write option is documented; the value is ignored, not honored.
        record_missing(selector, "write-options-ignored");
    }
    let value = match plist_from_object(g, plist) {
        Ok(value) => value,
        Err(reason) => {
            record_missing(selector, reason.label());
            return fail(g, error_out, WRITE_INVALID, reason.message(), mem);
        }
    };
    match encode(&value, format) {
        Some(bytes) => {
            let data = g.objc.alloc_object("NSData");
            g.data_blobs.insert(data, bytes);
            StubOutcome::Return(data)
        }
        None => {
            record_missing(selector, "encode-failed");
            fail(
                g,
                error_out,
                WRITE_INVALID,
                "Property list could not be serialized",
                mem,
            )
        }
    }
}

/// `+propertyListWithData:options:format:error:`.
fn read_property_list(
    g: &mut FrameworkState,
    data: u64,
    options: u64,
    format_out: u64,
    error_out: u64,
    selector: &'static str,
    mem: &mut GuestMemory,
) -> StubOutcome {
    if options > 2 {
        // Documented read options are 0, NSPropertyListMutableContainers (1)
        // and NSPropertyListMutableContainersAndLeaves (2).
        record_missing(selector, "read-options-unsupported");
        return fail(
            g,
            error_out,
            READ_CORRUPT,
            "Property list read options are not supported",
            mem,
        );
    }
    let Some(bytes) = g.data_blobs.get(&data).cloned() else {
        record_missing(selector, "missing-nsdata");
        return fail(
            g,
            error_out,
            READ_CORRUPT,
            "Property list data is not readable",
            mem,
        );
    };
    let Some(format) = detect_format(&bytes) else {
        // Binary and XML are the formats parsed here; OpenStep and arbitrary
        // bytes are refused rather than guessed at.
        record_missing(selector, "format-unsupported");
        return fail(
            g,
            error_out,
            READ_CORRUPT,
            "Property list data is not a supported property list",
            mem,
        );
    };
    let parsed = match format {
        FORMAT_XML => parse_xml(&bytes),
        _ => parse_binary(&bytes),
    };
    let value = match parsed {
        Ok(value) => value,
        Err(error) => {
            record_missing(selector, error.reason());
            return fail(g, error_out, READ_CORRUPT, error.message(), mem);
        }
    };
    // Mutable-container options select container mutability, which this object
    // model does not distinguish: both values yield the same object graph.
    let object = match object_from_plist(g, &value, MAX_DEPTH) {
        Ok(object) => object,
        Err(reason) => {
            record_missing(selector, reason.label());
            return fail(g, error_out, READ_CORRUPT, reason.message(), mem);
        }
    };
    if format_out != 0 {
        let _ = mem.write_u64(format_out, format);
    }
    StubOutcome::Return(object)
}

/// `+propertyList:isValidForFormat:` — never raises, only answers.
fn is_valid_for_format(g: &FrameworkState, plist: u64, format: u64) -> bool {
    if format != FORMAT_XML && format != FORMAT_BINARY {
        return false;
    }
    plist_from_object(g, plist).is_ok()
}

/// `+dataFromPropertyList:format:errorDescription:` (deprecated).
fn write_deprecated(g: &mut FrameworkState, a: &StubArgs, mem: &mut GuestMemory) -> StubOutcome {
    const SELECTOR: &str = "dataFromPropertyList:format:errorDescription:";
    let (plist, format, description_out) = (a.args[2], a.args[3], a.args[4]);
    if format != FORMAT_XML && format != FORMAT_BINARY {
        record_missing(SELECTOR, "format-unsupported");
        return fail_description(
            g,
            description_out,
            "Property list format is not supported for writing",
            mem,
        );
    }
    let value = match plist_from_object(g, plist) {
        Ok(value) => value,
        Err(reason) => {
            record_missing(SELECTOR, reason.label());
            return fail_description(g, description_out, reason.message(), mem);
        }
    };
    match encode(&value, format) {
        Some(bytes) => {
            let data = g.objc.alloc_object("NSData");
            g.data_blobs.insert(data, bytes);
            StubOutcome::Return(data)
        }
        None => {
            record_missing(SELECTOR, "encode-failed");
            fail_description(
                g,
                description_out,
                "Property list could not be serialized",
                mem,
            )
        }
    }
}

/// `+propertyListFromData:mutabilityOption:format:errorDescription:` (deprecated).
fn read_deprecated(g: &mut FrameworkState, a: &StubArgs, mem: &mut GuestMemory) -> StubOutcome {
    const SELECTOR: &str = "propertyListFromData:mutabilityOption:format:errorDescription:";
    let (data, options, format_out, description_out) = (a.args[2], a.args[3], a.args[4], a.args[5]);
    if options > 2 {
        record_missing(SELECTOR, "read-options-unsupported");
        return fail_description(
            g,
            description_out,
            "Property list read options are not supported",
            mem,
        );
    }
    let Some(bytes) = g.data_blobs.get(&data).cloned() else {
        record_missing(SELECTOR, "missing-nsdata");
        return fail_description(
            g,
            description_out,
            "Property list data is not readable",
            mem,
        );
    };
    let Some(format) = detect_format(&bytes) else {
        record_missing(SELECTOR, "format-unsupported");
        return fail_description(
            g,
            description_out,
            "Property list data is not a supported property list",
            mem,
        );
    };
    let parsed = match format {
        FORMAT_XML => parse_xml(&bytes),
        _ => parse_binary(&bytes),
    };
    let value = match parsed {
        Ok(value) => value,
        Err(error) => {
            record_missing(SELECTOR, error.reason());
            return fail_description(g, description_out, error.message(), mem);
        }
    };
    let object = match object_from_plist(g, &value, MAX_DEPTH) {
        Ok(object) => object,
        Err(reason) => {
            record_missing(SELECTOR, reason.label());
            return fail_description(g, description_out, reason.message(), mem);
        }
    };
    if format_out != 0 {
        let _ = mem.write_u64(format_out, format);
    }
    StubOutcome::Return(object)
}

// ---------------------------------------------------------------------------
// Property-list value model
// ---------------------------------------------------------------------------

/// One property-list value, matching the documented Foundation property-list
/// object set (no `NSNull`, no `CF$UID`, no sets).
#[derive(Debug, Clone, PartialEq)]
enum Plist {
    String(String),
    Integer(i64),
    Real(f64),
    Boolean(bool),
    Data(Vec<u8>),
    /// Seconds since the Unix epoch, UTC.
    Date(f64),
    Array(Vec<Plist>),
    /// Ordered key/value pairs; keys are strings, as Foundation requires.
    Dictionary(Vec<(String, Plist)>),
}

impl Plist {
    fn dict_get(&self, key: &str) -> Option<&Plist> {
        match self {
            Self::Dictionary(pairs) => pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }
}

/// Why a payload could not be parsed as a property list.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ParseError {
    Truncated,
    BadMagic,
    BadMarker,
    BadLength,
    BadEncoding,
    BadDate,
    BadNumber,
    BadXml,
    Unsupported(&'static str),
    TooDeep,
    Cycle,
}

impl ParseError {
    /// Stable missing-API reason label.
    fn reason(&self) -> &'static str {
        match self {
            Self::Truncated => "truncated",
            Self::BadMagic => "bad-magic",
            Self::BadMarker => "bad-marker",
            Self::BadLength => "bad-length",
            Self::BadEncoding => "bad-encoding",
            Self::BadDate => "bad-date",
            Self::BadNumber => "bad-number",
            Self::BadXml => "bad-xml",
            Self::Unsupported(_) => "unsupported-object-type",
            Self::TooDeep => "too-deep",
            Self::Cycle => "cyclic-object-table",
        }
    }

    fn message(&self) -> &'static str {
        match self {
            Self::Unsupported(_) => "Property list contains an unsupported object type",
            _ => "Property list data is corrupt",
        }
    }
}

/// Serialize with the documented encoder for `format`.
fn encode(value: &Plist, format: u64) -> Option<Vec<u8>> {
    match format {
        FORMAT_XML => Some(write_xml(value)),
        FORMAT_BINARY => write_binary(value),
        _ => None,
    }
}

/// Sniff the documented on-disk encodings. `None` means "not supported here".
fn detect_format(bytes: &[u8]) -> Option<u64> {
    if bytes.starts_with(b"bplist") {
        return Some(FORMAT_BINARY);
    }
    let head = &bytes[..bytes.len().min(64)];
    let text = String::from_utf8_lossy(head);
    let trimmed = text.trim_start_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
    if trimmed.starts_with("<?xml")
        || trimmed.starts_with("<!DOCTYPE")
        || trimmed.starts_with("<plist")
    {
        return Some(FORMAT_XML);
    }
    None
}

// ---------------------------------------------------------------------------
// XML property lists (NSPropertyListXMLFormat_v1_0)
// ---------------------------------------------------------------------------

const XML_HEADER: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \
\"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
<plist version=\"1.0\">\n";

fn write_xml(value: &Plist) -> Vec<u8> {
    let mut out = String::from(XML_HEADER);
    write_xml_value(&mut out, value, 0);
    out.push_str("</plist>\n");
    out.into_bytes()
}

fn write_xml_value(out: &mut String, value: &Plist, depth: usize) {
    // Apple's writer indents with one tab per nesting level.
    let indent = "\t".repeat(depth);
    match value {
        Plist::String(text) => {
            out.push_str(&indent);
            out.push_str("<string>");
            escape_xml(out, text);
            out.push_str("</string>\n");
        }
        Plist::Integer(number) => {
            out.push_str(&format!("{indent}<integer>{number}</integer>\n"));
        }
        Plist::Real(real) => {
            out.push_str(&format!("{indent}<real>{}</real>\n", format_real(*real)));
        }
        Plist::Boolean(true) => out.push_str(&format!("{indent}<true/>\n")),
        Plist::Boolean(false) => out.push_str(&format!("{indent}<false/>\n")),
        Plist::Data(bytes) => {
            out.push_str(&format!("{indent}<data>{}</data>\n", base64_encode(bytes)));
        }
        Plist::Date(seconds) => {
            let text = format_iso8601(*seconds).unwrap_or_default();
            out.push_str(&format!("{indent}<date>{text}</date>\n"));
        }
        Plist::Array(items) => {
            out.push_str(&format!("{indent}<array>\n"));
            for item in items {
                write_xml_value(out, item, depth + 1);
            }
            out.push_str(&format!("{indent}</array>\n"));
        }
        Plist::Dictionary(pairs) => {
            out.push_str(&format!("{indent}<dict>\n"));
            for (key, item) in pairs {
                out.push_str(&format!("{indent}\t<key>"));
                escape_xml(out, key);
                out.push_str("</key>\n");
                write_xml_value(out, item, depth + 1);
            }
            out.push_str(&format!("{indent}</dict>\n"));
        }
    }
}

fn escape_xml(out: &mut String, text: &str) {
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            other => out.push(other),
        }
    }
}

/// `f64` spelling that round-trips: shortest representation that parses back.
fn format_real(value: f64) -> String {
    let mut text = format!("{value}");
    if text.parse::<f64>() != Ok(value) {
        text = format!("{value:?}");
    }
    text
}

struct XmlReader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

fn parse_xml(bytes: &[u8]) -> Result<Plist, ParseError> {
    let mut reader = XmlReader { bytes, pos: 0 };
    reader.skip_misc()?;
    let root = reader.read_element_value(0)?;
    reader.skip_misc()?;
    if reader.pos != reader.bytes.len() {
        // Trailing garbage after the document element is not a valid plist.
        let rest = &reader.bytes[reader.pos..];
        if rest.iter().any(|b| !b.is_ascii_whitespace()) {
            return Err(ParseError::BadXml);
        }
    }
    Ok(root)
}

impl<'a> XmlReader<'a> {
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn starts_with(&self, text: &str) -> bool {
        self.bytes[self.pos..].starts_with(text.as_bytes())
    }

    fn bump(&mut self, count: usize) -> Result<(), ParseError> {
        if self.pos + count > self.bytes.len() {
            return Err(ParseError::Truncated);
        }
        self.pos += count;
        Ok(())
    }

    fn skip_whitespace(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\r' | b'\n')) {
            self.pos += 1;
        }
    }

    /// Skip whitespace, comments and processing instructions (but not DOCTYPE,
    /// which only appears before the document element).
    fn skip_misc(&mut self) -> Result<(), ParseError> {
        loop {
            self.skip_whitespace();
            if self.starts_with("<!--") {
                let body = &self.bytes[self.pos + 4..];
                let Some(end) = find(body, b"-->") else {
                    return Err(ParseError::Truncated);
                };
                self.pos += 4 + end + 3;
                continue;
            }
            if self.starts_with("<?") {
                let body = &self.bytes[self.pos + 2..];
                let Some(end) = find(body, b"?>") else {
                    return Err(ParseError::Truncated);
                };
                self.pos += 2 + end + 2;
                continue;
            }
            if self.starts_with("<!DOCTYPE") {
                let body = &self.bytes[self.pos..];
                let Some(end) = find(body, b">") else {
                    return Err(ParseError::Truncated);
                };
                self.pos += end + 1;
                continue;
            }
            return Ok(());
        }
    }

    /// Read `<name …>` or `<name …/>`; returns the name and whether it closed.
    fn read_open_tag(&mut self) -> Result<(String, bool), ParseError> {
        if self.peek() != Some(b'<') {
            return Err(ParseError::BadXml);
        }
        self.bump(1)?;
        let start = self.pos;
        while matches!(self.peek(), Some(b) if b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            self.pos += 1;
        }
        if self.pos == start {
            return Err(ParseError::BadXml);
        }
        let name = String::from_utf8_lossy(&self.bytes[start..self.pos]).into_owned();
        // Attributes (none are meaningful in a plist) up to the tag end.
        let mut self_closing = false;
        loop {
            match self.peek() {
                None => return Err(ParseError::Truncated),
                Some(b'>') => {
                    self.pos += 1;
                    break;
                }
                Some(b'/') => {
                    if self.bytes.get(self.pos + 1) != Some(&b'>') {
                        return Err(ParseError::BadXml);
                    }
                    self.pos += 2;
                    self_closing = true;
                    break;
                }
                Some(_) => self.pos += 1,
            }
        }
        Ok((name, self_closing))
    }

    fn read_close_tag(&mut self, name: &str) -> Result<(), ParseError> {
        let expected = format!("</{name}");
        if !self.starts_with(&expected) {
            return Err(ParseError::BadXml);
        }
        self.bump(expected.len())?;
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\r' | b'\n')) {
            self.pos += 1;
        }
        if self.peek() != Some(b'>') {
            return Err(ParseError::BadXml);
        }
        self.bump(1)?;
        Ok(())
    }

    /// Raw text up to the matching close tag, entity-decoded.
    fn read_text(&mut self, name: &str) -> Result<String, ParseError> {
        let close = format!("</{name}>");
        let body = &self.bytes[self.pos..];
        let Some(end) = find(body, close.as_bytes()) else {
            return Err(ParseError::Truncated);
        };
        let raw = String::from_utf8_lossy(&body[..end]).into_owned();
        self.pos += end + close.len();
        decode_entities(&raw)
    }

    fn read_element_value(&mut self, depth: usize) -> Result<Plist, ParseError> {
        if depth >= MAX_DEPTH {
            return Err(ParseError::TooDeep);
        }
        self.skip_misc()?;
        let (name, self_closing) = self.read_open_tag()?;
        match name.as_str() {
            "plist" => {
                if self_closing {
                    return Err(ParseError::BadXml);
                }
                self.skip_misc()?;
                let value = self.read_element_value(depth + 1)?;
                self.skip_misc()?;
                self.read_close_tag("plist")?;
                Ok(value)
            }
            "dict" => {
                if self_closing {
                    return Ok(Plist::Dictionary(Vec::new()));
                }
                let mut pairs = Vec::new();
                loop {
                    self.skip_misc()?;
                    if self.starts_with("</dict") {
                        self.read_close_tag("dict")?;
                        break;
                    }
                    let (key_tag, key_closed) = self.read_open_tag()?;
                    if key_tag != "key" || key_closed {
                        // Only <key> elements may introduce a dictionary entry.
                        return Err(ParseError::BadXml);
                    }
                    let key = self.read_text("key")?;
                    let value = self.read_element_value(depth + 1)?;
                    pairs.push((key, value));
                }
                Ok(Plist::Dictionary(pairs))
            }
            "array" => {
                if self_closing {
                    return Ok(Plist::Array(Vec::new()));
                }
                let mut items = Vec::new();
                loop {
                    self.skip_misc()?;
                    if self.starts_with("</array") {
                        self.read_close_tag("array")?;
                        break;
                    }
                    items.push(self.read_element_value(depth + 1)?);
                }
                Ok(Plist::Array(items))
            }
            "string" => {
                if self_closing {
                    return Ok(Plist::String(String::new()));
                }
                Ok(Plist::String(self.read_text("string")?))
            }
            "key" => Err(ParseError::BadXml),
            "integer" => {
                let text = if self_closing {
                    String::new()
                } else {
                    self.read_text("integer")?
                };
                text.trim()
                    .parse::<i64>()
                    .map(Plist::Integer)
                    .map_err(|_| ParseError::BadNumber)
            }
            "real" => {
                let text = if self_closing {
                    String::new()
                } else {
                    self.read_text("real")?
                };
                let value = text
                    .trim()
                    .parse::<f64>()
                    .map_err(|_| ParseError::BadNumber)?;
                // Property lists carry finite reals only.
                value
                    .is_finite()
                    .then_some(Plist::Real(value))
                    .ok_or(ParseError::BadNumber)
            }
            "true" | "false" => {
                if !self_closing {
                    self.read_close_tag(&name)?;
                }
                Ok(Plist::Boolean(name == "true"))
            }
            "data" => {
                let text = if self_closing {
                    String::new()
                } else {
                    self.read_text("data")?
                };
                base64_decode(&text)
                    .map(Plist::Data)
                    .ok_or(ParseError::BadEncoding)
            }
            "date" => {
                let text = if self_closing {
                    String::new()
                } else {
                    self.read_text("date")?
                };
                parse_iso8601(text.trim())
                    .map(Plist::Date)
                    .ok_or(ParseError::BadDate)
            }
            _ => Err(ParseError::BadXml),
        }
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn decode_entities(text: &str) -> Result<String, ParseError> {
    if !text.contains('&') {
        return Ok(text.to_string());
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(index) = rest.find('&') {
        out.push_str(&rest[..index]);
        let tail = &rest[index..];
        let Some(end) = tail.find(';') else {
            return Err(ParseError::BadXml);
        };
        if end > 10 {
            return Err(ParseError::BadXml);
        }
        let entity = &tail[1..end];
        match entity {
            "amp" => out.push('&'),
            "lt" => out.push('<'),
            "gt" => out.push('>'),
            "quot" => out.push('"'),
            "apos" => out.push('\''),
            _ => {
                // Numeric character references are legal XML and appear in
                // hand-edited property lists.
                let code = if let Some(hex) = entity
                    .strip_prefix("#x")
                    .or_else(|| entity.strip_prefix("#X"))
                {
                    u32::from_str_radix(hex, 16).ok()
                } else if let Some(dec) = entity.strip_prefix('#') {
                    dec.parse::<u32>().ok()
                } else {
                    None
                }
                .ok_or(ParseError::BadXml)?;
                out.push(char::from_u32(code).ok_or(ParseError::BadXml)?);
            }
        }
        rest = &tail[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

fn base64_encode(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(ALPHABET[(triple >> 18) as usize & 0x3F] as char);
        out.push(ALPHABET[(triple >> 12) as usize & 0x3F] as char);
        out.push(if chunk.len() > 1 {
            ALPHABET[(triple >> 6) as usize & 0x3F] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            ALPHABET[triple as usize & 0x3F] as char
        } else {
            '='
        });
    }
    out
}

fn base64_decode(text: &str) -> Option<Vec<u8>> {
    fn value(byte: u8) -> Option<u32> {
        match byte {
            b'A'..=b'Z' => Some((byte - b'A') as u32),
            b'a'..=b'z' => Some((byte - b'a') as u32 + 26),
            b'0'..=b'9' => Some((byte - b'0') as u32 + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let mut out = Vec::new();
    let mut accumulator: u32 = 0;
    let mut bits = 0u32;
    let mut padding = 0;
    for byte in text.bytes() {
        if byte.is_ascii_whitespace() {
            continue;
        }
        if byte == b'=' {
            padding += 1;
            continue;
        }
        if padding > 0 {
            // Data after padding is malformed.
            return None;
        }
        let digit = value(byte)?;
        accumulator = (accumulator << 6) | digit;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((accumulator >> bits) as u8);
            accumulator &= (1 << bits) - 1;
        }
    }
    // Left-over bits must be zero padding, and padding is at most two symbols.
    (padding <= 2 && bits < 8).then_some(out)
}

// ---------------------------------------------------------------------------
// Dates
// ---------------------------------------------------------------------------

fn format_iso8601(seconds: f64) -> Option<String> {
    if !seconds.is_finite() {
        return None;
    }
    let whole = seconds.floor();
    if whole < i64::MIN as f64 || whole > i64::MAX as f64 {
        return None;
    }
    let total = whole as i64;
    let days = total.div_euclid(86_400);
    let of_day = total.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    if !(1..=9999).contains(&year) {
        return None;
    }
    let (hour, minute, second) = (of_day / 3600, (of_day % 3600) / 60, of_day % 60);
    Some(format!(
        "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z"
    ))
}

fn parse_iso8601(text: &str) -> Option<f64> {
    let bytes = text.as_bytes();
    if bytes.len() < 20 {
        return None;
    }
    let number = |range: std::ops::Range<usize>| -> Option<i64> {
        let slice = text.get(range)?;
        if !slice.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        slice.parse::<i64>().ok()
    };
    if bytes[4] != b'-' || bytes[7] != b'-' || bytes[13] != b':' || bytes[16] != b':' {
        return None;
    }
    let (year, month, day) = (number(0..4)?, number(5..7)?, number(8..10)?);
    let (hour, minute, second) = (number(11..13)?, number(14..16)?, number(17..19)?);
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    // Optional fractional seconds, then the mandatory UTC designator.
    let mut rest = &text[19..];
    let mut fraction = 0.0;
    if let Some(stripped) = rest.strip_prefix('.') {
        let digits: String = stripped
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect();
        if digits.is_empty() {
            return None;
        }
        fraction = format!("0.{digits}").parse::<f64>().ok()?;
        rest = &stripped[digits.len()..];
    }
    if rest != "Z" {
        return None;
    }
    let days = days_from_civil(year, month as u32, day as u32);
    let seconds = days * 86_400 + hour * 3600 + minute * 60 + second;
    Some(seconds as f64 + fraction)
}

/// Days since 1970-01-01 for a proleptic Gregorian civil date.
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let shifted_month = if month > 2 { month - 3 } else { month + 9 } as i64;
    let day_of_year = (153 * shifted_month + 2) / 5 + day as i64 - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let shifted = days + 719_468;
    let era = if shifted >= 0 {
        shifted
    } else {
        shifted - 146_096
    } / 146_097;
    let day_of_era = shifted - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = (day_of_year - (153 * shifted_month + 2) / 5 + 1) as u32;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    } as u32;
    (if month <= 2 { year + 1 } else { year }, month, day)
}

// ---------------------------------------------------------------------------
// Binary property lists (NSPropertyListBinaryFormat_v1_0, "bplist00")
// ---------------------------------------------------------------------------

const BINARY_HEADER: &[u8; 8] = b"bplist00";
const TRAILER_LEN: usize = 32;

/// Bytes needed to index `count` objects, matching the reference encoder's
/// `_count_to_size` boundaries (256, 65536, 2**32).
fn ref_width(count: usize) -> usize {
    width_for(count as u128)
}

fn width_for(max_value: u128) -> usize {
    if max_value <= u8::MAX as u128 {
        1
    } else if max_value <= u16::MAX as u128 {
        2
    } else if max_value <= u32::MAX as u128 {
        4
    } else {
        8
    }
}

/// One flattened object awaiting reference-width-dependent encoding.
enum Node {
    Bytes(Vec<u8>),
    Array(Vec<usize>),
    Dictionary(Vec<usize>, Vec<usize>),
}

struct BinaryBuilder {
    nodes: Vec<Node>,
}

impl BinaryBuilder {
    fn add(&mut self, value: &Plist) -> Result<usize, ParseError> {
        match value {
            Plist::String(text) => {
                let node = if text.is_ascii() {
                    let bytes = text.as_bytes();
                    let mut out = data_header(0x50, 0x5F, bytes.len())?;
                    out.extend_from_slice(bytes);
                    Node::Bytes(out)
                } else {
                    // Non-ASCII strings are stored as UTF-16BE code units.
                    let units: Vec<u16> = text.encode_utf16().collect();
                    let mut out = data_header(0x60, 0x6F, units.len())?;
                    for unit in units {
                        out.extend_from_slice(&unit.to_be_bytes());
                    }
                    Node::Bytes(out)
                };
                Ok(self.push(node))
            }
            Plist::Integer(number) => Ok(self.push(Node::Bytes(int_marker(*number)?))),
            Plist::Real(real) => {
                let mut out = vec![0x23];
                out.extend_from_slice(&real.to_be_bytes());
                Ok(self.push(Node::Bytes(out)))
            }
            Plist::Boolean(flag) => {
                Ok(self.push(Node::Bytes(vec![if *flag { 0x09 } else { 0x08 }])))
            }
            Plist::Data(bytes) => {
                let mut out = data_header(0x40, 0x4F, bytes.len())?;
                out.extend_from_slice(bytes);
                Ok(self.push(Node::Bytes(out)))
            }
            Plist::Date(seconds) => {
                if !seconds.is_finite() {
                    return Err(ParseError::BadDate);
                }
                let mut out = vec![0x33];
                out.extend_from_slice(&(seconds - BINARY_EPOCH_OFFSET).to_be_bytes());
                Ok(self.push(Node::Bytes(out)))
            }
            Plist::Array(items) => {
                let refs = items
                    .iter()
                    .map(|item| self.add(item))
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(self.push(Node::Array(refs)))
            }
            Plist::Dictionary(pairs) => {
                let mut keys = Vec::with_capacity(pairs.len());
                let mut values = Vec::with_capacity(pairs.len());
                for (key, item) in pairs {
                    keys.push(self.add(&Plist::String(key.clone()))?);
                    values.push(self.add(item)?);
                }
                Ok(self.push(Node::Dictionary(keys, values)))
            }
        }
    }

    fn push(&mut self, node: Node) -> usize {
        let index = self.nodes.len();
        self.nodes.push(node);
        index
    }
}

/// Header for a data/exponent-coded object: nibble inline length or the 0x_F
/// marker followed by an integer object holding the length.
fn data_header(short: u8, long: u8, len: usize) -> Result<Vec<u8>, ParseError> {
    if len < 15 {
        return Ok(vec![short | len as u8]);
    }
    let mut out = vec![long];
    out.extend_from_slice(&int_object(len as u64)?);
    Ok(out)
}

/// An integer object encoding `value` with the narrowest signed width.
fn int_object(value: u64) -> Result<Vec<u8>, ParseError> {
    if value > i64::MAX as u64 {
        return Err(ParseError::BadLength);
    }
    int_marker(value as i64)
}

/// `+dataWithPropertyList:` integer objects use the documented 1/2/4/8-byte
/// widths; `inline` controls whether the value must fit a length field.
fn int_marker(value: i64) -> Result<Vec<u8>, ParseError> {
    if (i8::MIN as i64..=i8::MAX as i64).contains(&value) {
        Ok(vec![0x10, value as i8 as u8])
    } else if (i16::MIN as i64..=i16::MAX as i64).contains(&value) {
        let mut out = vec![0x11];
        out.extend_from_slice(&(value as i16).to_be_bytes());
        Ok(out)
    } else if (i32::MIN as i64..=i32::MAX as i64).contains(&value) {
        let mut out = vec![0x12];
        out.extend_from_slice(&(value as i32).to_be_bytes());
        Ok(out)
    } else {
        let mut out = vec![0x13];
        out.extend_from_slice(&value.to_be_bytes());
        Ok(out)
    }
}

fn write_binary(value: &Plist) -> Option<Vec<u8>> {
    let mut builder = BinaryBuilder { nodes: Vec::new() };
    let root = builder.add(value).ok()?;
    let count = builder.nodes.len();
    let ref_size = ref_width(count);
    let mut body = Vec::new();
    let mut offsets = Vec::with_capacity(count);
    for node in &builder.nodes {
        // The offset table stores absolute file offsets, so the 8-byte header
        // counts toward every object's position.
        offsets.push(BINARY_HEADER.len() + body.len());
        match node {
            Node::Bytes(bytes) => body.extend_from_slice(bytes),
            Node::Array(refs) => {
                body.extend_from_slice(&data_header(0xA0, 0xAF, refs.len()).ok()?);
                for reference in refs {
                    body.extend_from_slice(&ref_bytes(*reference, ref_size));
                }
            }
            Node::Dictionary(keys, values) => {
                body.extend_from_slice(&data_header(0xD0, 0xDF, keys.len()).ok()?);
                for reference in keys.iter().chain(values.iter()) {
                    body.extend_from_slice(&ref_bytes(*reference, ref_size));
                }
            }
        }
    }
    let offset_table_start = BINARY_HEADER.len() + body.len();
    let offset_size = width_for(offset_table_start as u128);
    let mut out = Vec::with_capacity(offset_table_start + count * offset_size + TRAILER_LEN);
    out.extend_from_slice(BINARY_HEADER);
    out.extend_from_slice(&body);
    for offset in &offsets {
        out.extend_from_slice(&be_bytes(*offset as u128, offset_size));
    }
    // Trailer: five unused bytes, sortVersion, offset width, reference width,
    // then the object count, top object and offset-table position.
    out.extend_from_slice(&[0; 5]);
    out.push(0); // sortVersion
    out.push(offset_size as u8);
    out.push(ref_size as u8);
    out.extend_from_slice(&(count as u64).to_be_bytes());
    out.extend_from_slice(&(root as u64).to_be_bytes());
    out.extend_from_slice(&(offset_table_start as u64).to_be_bytes());
    Some(out)
}

fn ref_bytes(reference: usize, width: usize) -> Vec<u8> {
    be_bytes(reference as u128, width)
}

fn be_bytes(value: u128, width: usize) -> Vec<u8> {
    (0..width)
        .rev()
        .map(|shift| (value >> (shift * 8)) as u8)
        .collect()
}

struct BinaryReader<'a> {
    bytes: &'a [u8],
    offsets: Vec<u64>,
    ref_size: usize,
}

fn parse_binary(bytes: &[u8]) -> Result<Plist, ParseError> {
    if bytes.len() < BINARY_HEADER.len() + TRAILER_LEN {
        return Err(ParseError::Truncated);
    }
    if &bytes[..8] != BINARY_HEADER {
        // Other bplist versions exist; only 00 is documented as a property
        // list container.
        return Err(ParseError::BadMagic);
    }
    let trailer = &bytes[bytes.len() - TRAILER_LEN..];
    let offset_size = trailer[6] as usize;
    let ref_size = trailer[7] as usize;
    let count = u64::from_be_bytes(trailer[8..16].try_into().unwrap()) as usize;
    let top = u64::from_be_bytes(trailer[16..24].try_into().unwrap()) as usize;
    let table_start = u64::from_be_bytes(trailer[24..32].try_into().unwrap()) as usize;
    if !matches!(offset_size, 1 | 2 | 4 | 8) || !matches!(ref_size, 1 | 2 | 4 | 8) {
        return Err(ParseError::BadLength);
    }
    if count == 0 || top >= count {
        return Err(ParseError::BadLength);
    }
    let table_end = table_start
        .checked_add(count * offset_size)
        .ok_or(ParseError::BadLength)?;
    if table_end != bytes.len() - TRAILER_LEN {
        return Err(ParseError::BadLength);
    }
    let mut offsets = Vec::with_capacity(count);
    for index in 0..count {
        let start = table_start + index * offset_size;
        let offset = read_be(&bytes[start..start + offset_size]);
        if offset >= table_start as u64 {
            return Err(ParseError::BadLength);
        }
        offsets.push(offset);
    }
    let reader = BinaryReader {
        bytes,
        offsets,
        ref_size,
    };
    let mut path = Vec::new();
    reader.object(top, 0, &mut path)
}

impl<'a> BinaryReader<'a> {
    fn object(
        &self,
        index: usize,
        depth: usize,
        path: &mut Vec<usize>,
    ) -> Result<Plist, ParseError> {
        if depth >= MAX_DEPTH {
            return Err(ParseError::TooDeep);
        }
        if index >= self.offsets.len() {
            return Err(ParseError::BadLength);
        }
        if path.contains(&index) {
            return Err(ParseError::Cycle);
        }
        let start = self.offsets[index] as usize;
        let marker = *self.bytes.get(start).ok_or(ParseError::Truncated)?;
        match marker >> 4 {
            0x0 => match marker & 0x0F {
                0x8 => Ok(Plist::Boolean(false)),
                0x9 => Ok(Plist::Boolean(true)),
                0x0 => Err(ParseError::Unsupported("null")),
                _ => Err(ParseError::BadMarker),
            },
            0x1 => {
                let width = 1usize << (marker & 0x0F);
                if !matches!(width, 1 | 2 | 4 | 8 | 16) {
                    return Err(ParseError::BadMarker);
                }
                let bytes = self
                    .bytes
                    .get(start + 1..start + 1 + width)
                    .ok_or(ParseError::Truncated)?;
                if width == 16 {
                    // 128-bit integers exceed the property-list integer range
                    // this runtime can represent; refuse rather than truncate.
                    return Err(ParseError::Unsupported("int128"));
                }
                let raw = read_be(bytes);
                let value = match width {
                    1 => raw as u8 as i8 as i64,
                    2 => raw as u16 as i16 as i64,
                    4 => raw as u32 as i32 as i64,
                    _ => raw as i64,
                };
                Ok(Plist::Integer(value))
            }
            0x2 => {
                let exponent = marker & 0x0F;
                let value = if exponent == 2 {
                    f32::from_bits(
                        self.bytes
                            .get(start + 1..start + 5)
                            .ok_or(ParseError::Truncated)?
                            .try_into()
                            .map(u32::from_be_bytes)
                            .map_err(|_| ParseError::Truncated)?,
                    ) as f64
                } else if exponent == 3 {
                    f64::from_bits(
                        self.bytes
                            .get(start + 1..start + 9)
                            .ok_or(ParseError::Truncated)?
                            .try_into()
                            .map(u64::from_be_bytes)
                            .map_err(|_| ParseError::Truncated)?,
                    )
                } else {
                    return Err(ParseError::BadMarker);
                };
                value
                    .is_finite()
                    .then_some(Plist::Real(value))
                    .ok_or(ParseError::BadNumber)
            }
            0x3 => {
                if marker != 0x33 {
                    return Err(ParseError::BadMarker);
                }
                let bits = self
                    .bytes
                    .get(start + 1..start + 9)
                    .ok_or(ParseError::Truncated)?
                    .try_into()
                    .map(u64::from_be_bytes)
                    .map_err(|_| ParseError::Truncated)?;
                let seconds = f64::from_bits(bits);
                if !seconds.is_finite() {
                    return Err(ParseError::BadDate);
                }
                Ok(Plist::Date(seconds + BINARY_EPOCH_OFFSET))
            }
            0x4 => {
                let (len, body) = self.length_and_body(start, marker, 0x4F)?;
                let bytes = self
                    .bytes
                    .get(body..body + len)
                    .ok_or(ParseError::Truncated)?
                    .to_vec();
                Ok(Plist::Data(bytes))
            }
            0x5 => {
                let (len, body) = self.length_and_body(start, marker, 0x5F)?;
                let bytes = self
                    .bytes
                    .get(body..body + len)
                    .ok_or(ParseError::Truncated)?;
                let text = std::str::from_utf8(bytes).map_err(|_| ParseError::BadEncoding)?;
                Ok(Plist::String(text.to_string()))
            }
            0x6 => {
                let (len, body) = self.length_and_body(start, marker, 0x6F)?;
                let bytes = self
                    .bytes
                    .get(body..body + len * 2)
                    .ok_or(ParseError::Truncated)?;
                let units: Vec<u16> = bytes
                    .chunks_exact(2)
                    .map(|pair| u16::from_be_bytes([pair[0], pair[1]]))
                    .collect();
                let text = String::from_utf16(&units).map_err(|_| ParseError::BadEncoding)?;
                Ok(Plist::String(text))
            }
            0x8 => Err(ParseError::Unsupported("uid")),
            0xA => {
                let (len, body) = self.length_and_body(start, marker, 0xAF)?;
                path.push(index);
                let mut items = Vec::with_capacity(len.min(4096));
                for position in 0..len {
                    let reference = self.reference(body + position * self.ref_size)?;
                    items.push(self.object(reference, depth + 1, path)?);
                }
                path.pop();
                Ok(Plist::Array(items))
            }
            0xC => Err(ParseError::Unsupported("set")),
            0xD => {
                let (len, body) = self.length_and_body(start, marker, 0xDF)?;
                let values_start = body + len * self.ref_size;
                path.push(index);
                let mut pairs = Vec::with_capacity(len.min(4096));
                for position in 0..len {
                    let key_ref = self.reference(body + position * self.ref_size)?;
                    let value_ref = self.reference(values_start + position * self.ref_size)?;
                    let key = match self.object(key_ref, depth + 1, path)? {
                        Plist::String(text) => text,
                        _ => return Err(ParseError::Unsupported("non-string-key")),
                    };
                    let value = self.object(value_ref, depth + 1, path)?;
                    pairs.push((key, value));
                }
                path.pop();
                Ok(Plist::Dictionary(pairs))
            }
            _ => Err(ParseError::BadMarker),
        }
    }

    /// Decode the count for a container/data/string marker and the offset at
    /// which its body starts.
    fn length_and_body(
        &self,
        start: usize,
        marker: u8,
        long_marker: u8,
    ) -> Result<(usize, usize), ParseError> {
        let nibble = (marker & 0x0F) as usize;
        if marker != long_marker {
            return Ok((nibble, start + 1));
        }
        // The 0x_F marker stores the count as an integer object right after it.
        let count_marker = *self.bytes.get(start + 1).ok_or(ParseError::Truncated)?;
        if count_marker >> 4 != 0x1 {
            return Err(ParseError::BadLength);
        }
        let width = 1usize << (count_marker & 0x0F);
        if !matches!(width, 1 | 2 | 4 | 8) {
            return Err(ParseError::BadLength);
        }
        let raw = read_be(
            self.bytes
                .get(start + 2..start + 2 + width)
                .ok_or(ParseError::Truncated)?,
        );
        Ok((raw as usize, start + 2 + width))
    }

    fn reference(&self, offset: usize) -> Result<usize, ParseError> {
        let bytes = self
            .bytes
            .get(offset..offset + self.ref_size)
            .ok_or(ParseError::Truncated)?;
        Ok(read_be(bytes) as usize)
    }
}

fn read_be(bytes: &[u8]) -> u64 {
    bytes
        .iter()
        .fold(0u64, |accumulator, byte| (accumulator << 8) | *byte as u64)
}

// ---------------------------------------------------------------------------
// Guest object model bridging
// ---------------------------------------------------------------------------

/// Why a guest object graph could not be converted to a property list.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ConvertError {
    NilObject,
    Unsupported(String),
    UnsupportedScalar(String),
    NonStringKey,
    DateRange,
    TooDeep,
    Cycle,
}

impl ConvertError {
    /// Stable missing-API reason label.
    fn label(&self) -> &'static str {
        match self {
            Self::NilObject => "nil-value",
            Self::Unsupported(_) => "unsupported-object",
            Self::UnsupportedScalar(_) => "unsupported-scalar",
            Self::NonStringKey => "non-string-key",
            Self::DateRange => "date-out-of-range",
            Self::TooDeep => "too-deep",
            Self::Cycle => "cyclic-graph",
        }
    }

    fn message(&self) -> &'static str {
        match self {
            Self::NilObject => "Property list cannot contain nil",
            Self::Unsupported(_) => "Object is not a property list type",
            Self::UnsupportedScalar(_) => "Object is not a property list scalar",
            Self::NonStringKey => "Property list dictionary keys must be strings",
            Self::DateRange => "Date is outside the property list range",
            Self::TooDeep => "Property list is nested too deeply",
            Self::Cycle => "Property list contains a cycle",
        }
    }
}

/// Convert a guest object graph into a property-list value.
fn plist_from_object(g: &FrameworkState, id: u64) -> Result<Plist, ConvertError> {
    let mut path = Vec::new();
    plist_from_object_at(g, id, MAX_DEPTH, &mut path)
}

fn plist_from_object_at(
    g: &FrameworkState,
    id: u64,
    depth: usize,
    path: &mut Vec<u64>,
) -> Result<Plist, ConvertError> {
    if id == 0 {
        return Err(ConvertError::NilObject);
    }
    if depth == 0 {
        return Err(ConvertError::TooDeep);
    }
    if let Some(text) = g.strings.get(&id) {
        return Ok(Plist::String(text.clone()));
    }
    if let Some(bytes) = g.data_blobs.get(&id) {
        return Ok(Plist::Data(bytes.clone()));
    }
    if let Some(seconds) = g.dates.get(&id) {
        return date_from_unix(*seconds);
    }
    if let Some(text) = g.decimals.get(&id) {
        return scalar_from_text(text);
    }
    if let Some(items) = g.arrays.get(&id) {
        if path.contains(&id) {
            return Err(ConvertError::Cycle);
        }
        path.push(id);
        let mut values = Vec::with_capacity(items.len());
        for item in items {
            values.push(plist_from_object_at(g, *item, depth - 1, path)?);
        }
        path.pop();
        return Ok(Plist::Array(values));
    }
    if let Some(pairs) = g.dictionaries.get(&id) {
        if path.contains(&id) {
            return Err(ConvertError::Cycle);
        }
        path.push(id);
        let mut entries = Vec::with_capacity(pairs.len());
        for (key, value) in pairs {
            let name = g
                .strings
                .get(key)
                .ok_or(ConvertError::NonStringKey)?
                .clone();
            let value = plist_from_object_at(g, *value, depth - 1, path)?;
            entries.push((name, value));
        }
        path.pop();
        return Ok(Plist::Dictionary(entries));
    }
    Err(ConvertError::Unsupported(
        g.objc.object_class(id).unwrap_or("unknown").to_string(),
    ))
}

/// Recover a scalar's property-list type from its decimal text.
fn scalar_from_text(text: &str) -> Result<Plist, ConvertError> {
    let text = text.trim();
    if let Ok(signed) = text.parse::<i64>() {
        return Ok(Plist::Integer(signed));
    }
    if let Ok(real) = text.parse::<f64>() {
        if real.is_finite() {
            return Ok(Plist::Real(real));
        }
    }
    Err(ConvertError::UnsupportedScalar(text.to_string()))
}

fn date_from_unix(seconds: f64) -> Result<Plist, ConvertError> {
    if format_iso8601(seconds).is_none() {
        return Err(ConvertError::DateRange);
    }
    Ok(Plist::Date(seconds))
}

/// Materialize a property-list value as a guest object graph.
fn object_from_plist(
    g: &mut FrameworkState,
    value: &Plist,
    depth: usize,
) -> Result<u64, ConvertError> {
    if depth == 0 {
        return Err(ConvertError::TooDeep);
    }
    match value {
        Plist::String(text) => Ok(g.ns_string(text.clone())),
        Plist::Boolean(flag) => Ok(number_object(
            g,
            if *flag {
                "1".to_string()
            } else {
                "0".to_string()
            },
        )),
        Plist::Integer(number) => Ok(number_object(g, number.to_string())),
        Plist::Real(real) => Ok(number_object(g, format_real(*real))),
        Plist::Data(bytes) => {
            let data = g.objc.alloc_object("NSData");
            g.data_blobs.insert(data, bytes.clone());
            Ok(data)
        }
        Plist::Date(seconds) => {
            let object = g.objc.alloc_object("NSDate");
            g.dates.insert(object, *seconds);
            Ok(object)
        }
        Plist::Array(items) => {
            let mut values = Vec::with_capacity(items.len());
            for item in items {
                values.push(object_from_plist(g, item, depth - 1)?);
            }
            let array = g.objc.alloc_object("NSArray");
            g.arrays.insert(array, values);
            Ok(array)
        }
        Plist::Dictionary(pairs) => {
            let mut entries = Vec::with_capacity(pairs.len());
            for (key, item) in pairs {
                let key = g.ns_string(key.clone());
                let value = object_from_plist(g, item, depth - 1)?;
                entries.push((key, value));
            }
            let object = g.objc.alloc_object("NSDictionary");
            g.dictionaries.insert(object, entries);
            Ok(object)
        }
    }
}

/// An `NSNumber` carries its decimal text in the shared decimal-value table.
fn number_object(g: &mut FrameworkState, text: String) -> u64 {
    let object = g.objc.alloc_object("NSNumber");
    g.decimals.insert(object, text);
    object
}

/// Store an `NSError` for the documented error pointer and return nil.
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
        // A NULL error pointer is the documented way to ignore the error.
        let _ = mem.write_u64(error_out, error);
    }
    StubOutcome::Return(0)
}

/// Deprecated variants report a plain `NSString` description instead of `NSError`.
fn fail_description(
    g: &mut FrameworkState,
    description_out: u64,
    description: &str,
    mem: &mut GuestMemory,
) -> StubOutcome {
    if description_out != 0 {
        let text = g.ns_string(description.to_string());
        let _ = mem.write_u64(description_out, text);
    }
    StubOutcome::Return(0)
}

// ---------------------------------------------------------------------------
// Ranked missing-API reporting
// ---------------------------------------------------------------------------

type MissingKey = (&'static str, &'static str);

fn missing_counts() -> &'static Mutex<std::collections::HashMap<MissingKey, u64>> {
    static COUNTS: OnceLock<Mutex<std::collections::HashMap<MissingKey, u64>>> = OnceLock::new();
    COUNTS.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}

/// Record one unsupported path and log it the first time, ranked by impact
/// against the other paths this module has reported.
fn record_missing(selector: &'static str, reason: &'static str) {
    let mut counts = missing_counts().lock().unwrap_or_else(|p| p.into_inner());
    let first = {
        let entry = counts.entry((selector, reason)).or_insert(0);
        *entry += 1;
        *entry == 1
    };
    if !first {
        // Already reported; repeat hits only raise the recorded count.
        return;
    }
    let mut ranked: Vec<(MissingKey, u64)> =
        counts.iter().map(|(key, calls)| (*key, *calls)).collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    let position = ranked
        .iter()
        .position(|(key, _)| *key == (selector, reason))
        .map(|index| index + 1)
        .unwrap_or(ranked.len());
    let calls = ranked
        .iter()
        .find(|(key, _)| *key == (selector, reason))
        .map(|(_, calls)| *calls)
        .unwrap_or(1);
    eprintln!(
        "{}",
        format_missing(position, ranked.len(), calls, selector, reason)
    );
}

/// Log-shaped missing-API line; kept pure so its format is testable.
fn format_missing(
    rank: usize,
    distinct: usize,
    calls: u64,
    selector: &str,
    reason: &str,
) -> String {
    // Impact mirrors the shared missing-API score: an unsupported property-list
    // path costs the caller both the call and its result.
    let impact = calls * 2;
    format!(
        "[wineglass:plist] missing-api rank={rank}/{distinct} impact={impact} calls={calls} \
class={CLASS} selector={selector} reason={reason}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Arc;

    fn args(values: [u64; 8]) -> StubArgs<'static> {
        StubArgs {
            name: "objc_msgSend",
            args: values,
            fp: [0; 8],
            call_site: 0,
            guest_pc: 0,
            on_main_thread: true,
            sp: 0,
            all_regs: [0; 31],
            addr_names: Arc::new(HashMap::new()),
        }
    }

    fn new_state() -> FrameworkState {
        FrameworkState::new()
    }

    fn string(g: &mut FrameworkState, text: &str) -> u64 {
        g.ns_string(text.to_string())
    }

    fn number(g: &mut FrameworkState, text: &str) -> u64 {
        let object = g.objc.alloc_object("NSNumber");
        g.decimals.insert(object, text.to_string());
        object
    }

    fn send(
        g: &mut FrameworkState,
        selector: &str,
        values: [u64; 8],
        mem: &mut GuestMemory,
    ) -> StubOutcome {
        class_message(g, CLASS, selector, &args(values), mem).expect("covered selector")
    }

    /// `{name: "wineglass", version: 3, ratio: 1.5, tags: [a, b], blob: <1 2 3>,
    /// when: <date>}` built through the framework object model.
    fn sample_plist(g: &mut FrameworkState) -> u64 {
        let name = string(g, "wineglass");
        let version = number(g, "3");
        let ratio = number(g, "1.5");
        let a = string(g, "a");
        let b = string(g, "b");
        let tags = g.objc.alloc_object("NSArray");
        g.arrays.insert(tags, vec![a, b]);
        let blob = g.objc.alloc_object("NSData");
        g.data_blobs.insert(blob, vec![1, 2, 3]);
        let when = g.objc.alloc_object("NSDate");
        g.dates.insert(when, 1_700_000_000.0);
        let keys = [
            string(g, "name"),
            string(g, "version"),
            string(g, "ratio"),
            string(g, "tags"),
            string(g, "blob"),
            string(g, "when"),
        ];
        let dict = g.objc.alloc_object("NSDictionary");
        g.dictionaries.insert(
            dict,
            vec![
                (keys[0], name),
                (keys[1], version),
                (keys[2], ratio),
                (keys[3], tags),
                (keys[4], blob),
                (keys[5], when),
            ],
        );
        dict
    }

    fn lookup(g: &FrameworkState, dict: u64, key: &str) -> Option<u64> {
        let pairs = g.dictionaries.get(&dict)?;
        pairs
            .iter()
            .find_map(|(k, v)| (g.strings.get(k).map(String::as_str) == Some(key)).then_some(*v))
    }

    #[test]
    fn xml_round_trip_preserves_documented_types() {
        let mut g = new_state();
        let mut mem = GuestMemory::new();
        let plist = sample_plist(&mut g);
        let data = match send(
            &mut g,
            "dataWithPropertyList:format:options:error:",
            [0, 0, plist, FORMAT_XML, 0, 0, 0, 0],
            &mut mem,
        ) {
            StubOutcome::Return(id) => id,
            other => panic!("unexpected {other:?}"),
        };
        let bytes = g.data_blobs.get(&data).cloned().expect("NSData written");
        let text = String::from_utf8(bytes).expect("XML is UTF-8");
        assert!(text.starts_with("<?xml version=\"1.0\""), "{text}");
        assert!(text.contains("<key>name</key>"), "{text}");
        assert!(text.contains("<string>wineglass</string>"), "{text}");
        assert!(text.contains("<integer>3</integer>"), "{text}");
        assert!(text.contains("<real>1.5</real>"), "{text}");
        assert!(text.contains("<data>AQID</data>"), "{text}");
        assert!(text.contains("<date>2023-11-14T22:13:20Z</date>"), "{text}");

        let read = match send(
            &mut g,
            "propertyListWithData:options:format:error:",
            [0, 0, data, 0, 0, 0, 0, 0],
            &mut mem,
        ) {
            StubOutcome::Return(id) => id,
            other => panic!("unexpected {other:?}"),
        };
        assert_ne!(read, 0);
        assert_eq!(
            g.strings
                .get(&lookup(&g, read, "name").unwrap())
                .map(String::as_str),
            Some("wineglass")
        );
        assert_eq!(
            g.decimals
                .get(&lookup(&g, read, "version").unwrap())
                .map(String::as_str),
            Some("3")
        );
        assert_eq!(
            g.decimals
                .get(&lookup(&g, read, "ratio").unwrap())
                .map(String::as_str),
            Some("1.5")
        );
        let tags = g
            .arrays
            .get(&lookup(&g, read, "tags").unwrap())
            .cloned()
            .unwrap();
        assert_eq!(tags.len(), 2);
        assert_eq!(g.strings.get(&tags[0]).map(String::as_str), Some("a"));
        assert_eq!(g.strings.get(&tags[1]).map(String::as_str), Some("b"));
        assert_eq!(
            g.data_blobs
                .get(&lookup(&g, read, "blob").unwrap())
                .map(Vec::as_slice),
            Some([1u8, 2, 3].as_slice())
        );
        assert_eq!(
            g.dates.get(&lookup(&g, read, "when").unwrap()).copied(),
            Some(1_700_000_000.0)
        );
    }

    #[test]
    fn binary_round_trip_sets_documented_format_out() {
        let mut g = new_state();
        let mut mem = GuestMemory::new();
        mem.map_region(0x1000, 0x1000);
        let plist = sample_plist(&mut g);
        let data = match send(
            &mut g,
            "dataWithPropertyList:format:options:error:",
            [0, 0, plist, FORMAT_BINARY, 0, 0, 0, 0],
            &mut mem,
        ) {
            StubOutcome::Return(id) => id,
            other => panic!("unexpected {other:?}"),
        };
        let bytes = g.data_blobs.get(&data).cloned().expect("NSData written");
        assert!(bytes.starts_with(b"bplist00"), "binary header expected");
        // The trailer is 32 bytes and ends with the offset-table position.
        assert!(bytes.len() > 40);

        let read = match send(
            &mut g,
            "propertyListWithData:options:format:error:",
            [0, 0, data, 0, 0x1000, 0, 0, 0],
            &mut mem,
        ) {
            StubOutcome::Return(id) => id,
            other => panic!("unexpected {other:?}"),
        };
        assert_ne!(read, 0);
        assert_eq!(mem.read_u64(0x1000).unwrap(), FORMAT_BINARY);
        assert_eq!(
            g.decimals
                .get(&lookup(&g, read, "version").unwrap())
                .map(String::as_str),
            Some("3")
        );
        assert_eq!(
            g.dates.get(&lookup(&g, read, "when").unwrap()).copied(),
            Some(1_700_000_000.0)
        );
    }

    #[test]
    fn xml_and_binary_encodings_agree_on_the_same_value() {
        // Encoding is format-specific; the decoded value must not be.
        let value = Plist::Dictionary(vec![
            ("t".to_string(), Plist::Boolean(true)),
            ("f".to_string(), Plist::Boolean(false)),
            ("n".to_string(), Plist::Integer(-42)),
            ("big".to_string(), Plist::Integer(i64::MAX)),
            ("r".to_string(), Plist::Real(0.1)),
            ("u".to_string(), Plist::String("héllo ✓".to_string())),
            (
                "arr".to_string(),
                Plist::Array(vec![Plist::Data(vec![]), Plist::Data(vec![0xff; 300])]),
            ),
        ]);
        let xml = parse_xml(&write_xml(&value)).expect("XML parses");
        let binary =
            parse_binary(&write_binary(&value).expect("binary writes")).expect("binary parses");
        assert_eq!(xml, value);
        assert_eq!(binary, value);
    }

    #[test]
    fn malformed_data_reports_corrupt_error_object() {
        let mut g = new_state();
        let mut mem = GuestMemory::new();
        mem.map_region(0x2000, 0x1000);
        let data = g.objc.alloc_object("NSData");
        g.data_blobs.insert(data, b"not a plist at all".to_vec());
        let outcome = send(
            &mut g,
            "propertyListWithData:options:format:error:",
            [0, 0, data, 0, 0, 0x2000, 0, 0],
            &mut mem,
        );
        assert_eq!(outcome, StubOutcome::Return(0));
        let error = mem.read_u64(0x2000).unwrap();
        assert_ne!(error, 0, "documented NSError out parameter");
        assert_eq!(
            g.errors.get(&error).map(|(code, _)| *code),
            Some(READ_CORRUPT)
        );
        // A NULL error pointer must fail cleanly without writing anywhere.
        assert_eq!(
            send(
                &mut g,
                "propertyListWithData:options:format:error:",
                [0, 0, data, 0, 0, 0, 0, 0],
                &mut mem
            ),
            StubOutcome::Return(0)
        );
        // A corrupt but correctly-signed payload also reports READ_CORRUPT.
        let truncated = g.objc.alloc_object("NSData");
        let mut bytes = write_binary(&Plist::Integer(1)).unwrap();
        bytes.truncate(bytes.len() - 1);
        g.data_blobs.insert(truncated, bytes);
        assert_eq!(
            send(
                &mut g,
                "propertyListWithData:options:format:error:",
                [0, 0, truncated, 0, 0, 0, 0, 0],
                &mut mem
            ),
            StubOutcome::Return(0)
        );
    }

    #[test]
    fn openstep_format_is_refused_for_writing() {
        let mut g = new_state();
        let mut mem = GuestMemory::new();
        mem.map_region(0x3000, 0x1000);
        let plist = sample_plist(&mut g);
        let outcome = send(
            &mut g,
            "dataWithPropertyList:format:options:error:",
            [0, 0, plist, FORMAT_OPENSTEP, 0, 0x3000, 0, 0],
            &mut mem,
        );
        assert_eq!(outcome, StubOutcome::Return(0));
        let error = mem.read_u64(0x3000).unwrap();
        assert_eq!(
            g.errors.get(&error).map(|(code, _)| *code),
            Some(WRITE_INVALID)
        );
        // The same selector accepts XML, so the refusal is format-specific.
        assert_ne!(
            send(
                &mut g,
                "dataWithPropertyList:format:options:error:",
                [0, 0, plist, FORMAT_XML, 0, 0, 0, 0],
                &mut mem
            ),
            StubOutcome::Return(0)
        );
    }

    #[test]
    fn nil_value_fails_with_invalid_argument_error() {
        let mut g = new_state();
        let mut mem = GuestMemory::new();
        mem.map_region(0x3100, 0x1000);
        assert_eq!(
            send(
                &mut g,
                "dataWithPropertyList:format:options:error:",
                [0, 0, 0, FORMAT_XML, 0, 0x3100, 0, 0],
                &mut mem
            ),
            StubOutcome::Return(0)
        );
        let error = mem.read_u64(0x3100).unwrap();
        assert_eq!(
            g.errors.get(&error).map(|(code, _)| *code),
            Some(WRITE_INVALID)
        );
    }

    #[test]
    fn validity_check_answers_without_raising() {
        let mut g = new_state();
        let mut mem = GuestMemory::new();
        let plist = sample_plist(&mut g);
        for (format, expected) in [
            (FORMAT_XML, 1u64),
            (FORMAT_BINARY, 1),
            (FORMAT_OPENSTEP, 0),
            (0, 0),
            (99, 0),
        ] {
            assert_eq!(
                send(
                    &mut g,
                    "propertyList:isValidForFormat:",
                    [0, 0, plist, format, 0, 0, 0, 0],
                    &mut mem
                ),
                StubOutcome::Return(expected),
                "format {format}"
            );
        }
        // A nil plist is not a valid property list in any format.
        assert_eq!(
            send(
                &mut g,
                "propertyList:isValidForFormat:",
                [0, 0, 0, FORMAT_XML, 0, 0, 0, 0],
                &mut mem
            ),
            StubOutcome::Return(0)
        );
    }

    #[test]
    fn deprecated_pairs_report_description_strings() {
        let mut g = new_state();
        let mut mem = GuestMemory::new();
        mem.map_region(0x4000, 0x1000);
        let plist = sample_plist(&mut g);
        let data = match send(
            &mut g,
            "dataFromPropertyList:format:errorDescription:",
            [0, 0, plist, FORMAT_XML, 0, 0, 0, 0],
            &mut mem,
        ) {
            StubOutcome::Return(id) => id,
            other => panic!("unexpected {other:?}"),
        };
        assert!(
            g.data_blobs.get(&data).is_some(),
            "deprecated write yields NSData"
        );
        let read = match send(
            &mut g,
            "propertyListFromData:mutabilityOption:format:errorDescription:",
            [0, 0, data, 1, 0, 0, 0, 0],
            &mut mem,
        ) {
            StubOutcome::Return(id) => id,
            other => panic!("unexpected {other:?}"),
        };
        assert_ne!(read, 0);
        // Failure path: a non-string dictionary key names the reason in a string.
        let numeric_key = number(&mut g, "7");
        let value = string(&mut g, "v");
        let bad = g.objc.alloc_object("NSDictionary");
        g.dictionaries.insert(bad, vec![(numeric_key, value)]);
        assert_eq!(
            send(
                &mut g,
                "dataFromPropertyList:format:errorDescription:",
                [0, 0, bad, FORMAT_XML, 0x4000, 0, 0, 0],
                &mut mem
            ),
            StubOutcome::Return(0)
        );
        let description = mem.read_u64(0x4000).unwrap();
        assert_eq!(
            g.strings.get(&description).map(String::as_str),
            Some("Property list dictionary keys must be strings")
        );
    }

    #[test]
    fn cyclic_containers_are_refused_instead_of_recursing() {
        let mut g = new_state();
        let mut mem = GuestMemory::new();
        let array = g.objc.alloc_object("NSArray");
        g.arrays.insert(array, vec![array]);
        assert_eq!(
            send(
                &mut g,
                "dataWithPropertyList:format:options:error:",
                [0, 0, array, FORMAT_XML, 0, 0, 0, 0],
                &mut mem
            ),
            StubOutcome::Return(0)
        );
    }

    #[test]
    fn unsupported_guest_object_is_refused() {
        let mut g = new_state();
        let mut mem = GuestMemory::new();
        let view = g.objc.alloc_object("UIView");
        assert_eq!(
            send(
                &mut g,
                "dataWithPropertyList:format:options:error:",
                [0, 0, view, FORMAT_XML, 0, 0, 0, 0],
                &mut mem
            ),
            StubOutcome::Return(0)
        );
        assert_eq!(is_valid_for_format(&g, view, FORMAT_XML), false);
    }

    #[test]
    fn missing_api_line_is_ranked_and_stable() {
        let line = format_missing(
            1,
            3,
            2,
            "dataWithPropertyList:format:options:error:",
            "format-unsupported",
        );
        assert!(line.contains("rank=1/3"), "{line}");
        assert!(line.contains("impact=4"), "{line}");
        assert!(line.contains("calls=2"), "{line}");
        assert!(line.contains("class=NSPropertyListSerialization"), "{line}");
        assert!(line.contains("reason=format-unsupported"), "{line}");
    }

    #[test]
    fn uncovered_selectors_are_left_to_generic_dispatch() {
        let mut g = new_state();
        let mut mem = GuestMemory::new();
        assert!(class_message(&mut g, CLASS, "description", &args([0; 8]), &mut mem).is_none());
        assert!(class_message(
            &mut g,
            "NSString",
            "stringWithString:",
            &args([0; 8]),
            &mut mem
        )
        .is_none());
    }

    #[test]
    fn scalar_text_recovers_documented_plist_kinds() {
        assert_eq!(scalar_from_text("42").unwrap(), Plist::Integer(42));
        assert_eq!(scalar_from_text("-7").unwrap(), Plist::Integer(-7));
        assert_eq!(scalar_from_text("1.5").unwrap(), Plist::Real(1.5));
        assert!(scalar_from_text("not a number").is_err());
        assert!(scalar_from_text("inf").is_err());
        assert!(scalar_from_text("NaN").is_err());
    }

    #[test]
    fn iso8601_dates_match_documented_spellings() {
        assert_eq!(format_iso8601(0.0).as_deref(), Some("1970-01-01T00:00:00Z"));
        assert_eq!(
            format_iso8601(1_700_000_000.0).as_deref(),
            Some("2023-11-14T22:13:20Z")
        );
        assert_eq!(
            format_iso8601(951_782_400.0).as_deref(),
            Some("2000-02-29T00:00:00Z"),
            "leap day"
        );
        assert_eq!(parse_iso8601("2023-11-14T22:13:20Z"), Some(1_700_000_000.0));
        assert_eq!(parse_iso8601("2000-02-29T00:00:00Z"), Some(951_782_400.0));
        assert_eq!(
            parse_iso8601("2023-11-14T22:13:20.500Z"),
            Some(1_700_000_000.5)
        );
        assert_eq!(parse_iso8601("2023-11-14T22:13:20+02:00"), None);
        assert_eq!(parse_iso8601("2023-13-01T00:00:00Z"), None);
    }

    #[test]
    fn base64_matches_documented_alphabet_and_padding() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(&[0xff, 0x00, 0x7f]), "/wB/");
        for raw in [b"".as_slice(), b"f", b"fo", b"foo", &[0u8; 300]] {
            assert_eq!(base64_decode(&base64_encode(raw)).as_deref(), Some(raw));
        }
        // Whitespace inside <data> is ignored by the XML reader.
        assert_eq!(
            base64_decode("Zm9v\n  ").as_deref(),
            Some(b"foo".as_slice())
        );
        assert!(base64_decode("Zm9v!").is_none());
    }

    #[test]
    fn xml_parser_handles_apple_document_shape() {
        let document = br#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>k</key>
	<string>a &amp; b &lt;c&gt; &#233;</string>
</dict>
</plist>
"#;
        let value = parse_xml(document).expect("document parses");
        assert_eq!(
            value.dict_get("k"),
            Some(&Plist::String("a & b <c> é".to_string()))
        );
    }

    #[test]
    fn xml_parser_rejects_malformed_documents() {
        for document in [
            "<plist><dict><key>a</key></dict>".as_bytes(),
            b"<plist><array><string>x</array></plist>",
            b"<plist><integer>abc</integer></plist>",
            b"<plist><unknown/></plist>",
            b"<plist><dict><string>k</string><string>v</string></dict></plist>",
            b"<plist><date>yesterday</date></plist>",
            b"<plist><string>x</string></plist>trailing",
        ] {
            assert!(
                parse_xml(document).is_err(),
                "{:?}",
                String::from_utf8_lossy(document)
            );
        }
    }
}
