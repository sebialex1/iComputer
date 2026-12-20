//! `NSXMLParser` semantics for real guest documents.
//!
//! Non-validating, event-based XML parsing that mirrors the documented
//! `NSXMLParser` contract rather than inventing one:
//!
//! * Delegate order per element is always
//!   `didStartElement` → `foundCharacters`* → `didEndElement`
//!   ([Apple: Handling Elements](https://developer.apple.com/documentation/foundation/xmlparserdelegate)).
//! * `foundCharacters:` "may be sent several times" for one element, so the
//!   caller must append; here contiguous character data between two markup
//!   boundaries is delivered as one string, which the contract allows.
//! * Whitespace-only character data becomes `foundIgnorableWhitespace:` instead
//!   of `foundCharacters:` (same source).
//! * `NSXMLParser` "does not perform validation", so a DOCTYPE and its internal
//!   subset are skipped without fetching, resolving, or validating anything.
//! * `parser:parseErrorOccurred:` is a fatal error: parsing stops, events
//!   produced before it are still delivered, and `parse` reports failure.
//! * With `shouldProcessNamespaces` the delegate receives a local
//!   `elementName` plus `namespaceURI`/`qualifiedName`; without it the qualified
//!   name arrives as `elementName` and the two namespace arguments are nil.
//! * `parser:didStartMappingPrefix:toURI:` / `didEndMappingPrefix:` fire once
//!   per prefix scope change when namespaces are processed.
//!
//! Error codes use the `NSXMLParserError` numbering where the enum defines one
//! (`documentStartError` 3, `emptyDocumentError` 4, `prematureDocumentEndError`
//! 5, `delegateAbortedParseError` 512 — numbering per the GNUstep
//! `NSXMLParser.h` mirror of the Apple enum). libxml's numeric syntax-error
//! codes are *not* claimed: a well-formedness failure reports `internalError`
//! (1) together with a precise [`ErrorKind`] and a ranked `[NSXMLParser:missing]`
//! style log line naming the kind, rather than a fabricated libxml number.

#![allow(dead_code)]

/// `NSXMLParserErrorDomain` error numbers this module can attribute exactly.
pub const ERR_INTERNAL: u64 = 1;
pub const ERR_DOCUMENT_START: u64 = 3;
pub const ERR_EMPTY_DOCUMENT: u64 = 4;
pub const ERR_PREMATURE_END: u64 = 5;
pub const ERR_DELEGATE_ABORTED: u64 = 512;

/// Upper bound on nesting depth. Deeper documents fail with
/// [`ErrorKind::TooDeep`] instead of recursing without limit; a real game HUD
/// or plist stays far below this.
pub const MAX_DEPTH: usize = 256;

/// Options mirroring the `NSXMLParser` properties that change observable
/// delegate behaviour.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Options {
    /// `shouldProcessNamespaces`: split prefix from local name and resolve URIs.
    pub process_namespaces: bool,
    /// `shouldReportNamespacePrefixes`: emit prefix mapping events.
    pub report_prefixes: bool,
}

/// One delegate callback, in delivery order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    DidStartDocument,
    DidEndDocument,
    /// `parser:didStartElement:namespaceURI:qualifiedName:attributes:`
    StartElement {
        name: String,
        namespace_uri: Option<String>,
        qualified_name: Option<String>,
        /// Attribute order is document order; names keep any prefix.
        attributes: Vec<(String, String)>,
    },
    /// `parser:didEndElement:namespaceURI:qualifiedName:`
    EndElement {
        name: String,
        namespace_uri: Option<String>,
        qualified_name: Option<String>,
    },
    /// `parser:foundCharacters:`
    Characters(String),
    /// `parser:foundIgnorableWhitespace:`
    IgnorableWhitespace(String),
    /// `parser:foundCDATA:` — `NSData`, so the bytes are undecoded.
    Cdata(Vec<u8>),
    /// `parser:foundComment:`
    Comment(String),
    /// `parser:foundProcessingInstructionWithTarget:data:`
    ProcessingInstruction {
        target: String,
        data: String,
    },
    /// `parser:didStartMappingPrefix:toURI:`
    StartMappingPrefix {
        prefix: String,
        uri: String,
    },
    /// `parser:didEndMappingPrefix:`
    EndMappingPrefix(String),
    /// `parser:parseErrorOccurred:`, always last.
    ParseError(ParseError),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorKind {
    /// No element at all (`emptyDocumentError`, 4).
    EmptyDocument,
    /// Input ended inside markup or a construct (`prematureDocumentEndError`, 5).
    PrematureEnd,
    /// Not usable as XML at all, e.g. no `<` anywhere or leading garbage.
    DocumentStart,
    /// A character or entity reference that cannot be decoded.
    InvalidCharacterRef,
    /// End tag does not match the open element.
    MismatchedTag,
    /// Same attribute twice in one start tag.
    DuplicateAttribute,
    /// Markup the parser cannot accept (bad name, unterminated string, ...).
    MalformedMarkup,
    /// Nesting deeper than [`MAX_DEPTH`].
    TooDeep,
    /// `abortParsing` was requested from inside a callback.
    DelegateAborted,
}

impl ErrorKind {
    /// The `NSXMLParserError` code this kind maps to. Only the enum's own
    /// members are attributed; libxml syntax numbers are not guessed.
    pub fn code(self) -> u64 {
        match self {
            ErrorKind::EmptyDocument => ERR_EMPTY_DOCUMENT,
            ErrorKind::PrematureEnd => ERR_PREMATURE_END,
            ErrorKind::DocumentStart => ERR_DOCUMENT_START,
            ErrorKind::DelegateAborted => ERR_DELEGATE_ABORTED,
            ErrorKind::InvalidCharacterRef
            | ErrorKind::MismatchedTag
            | ErrorKind::DuplicateAttribute
            | ErrorKind::MalformedMarkup
            | ErrorKind::TooDeep => ERR_INTERNAL,
        }
    }

    /// Stable name for logs and tests.
    pub fn name(self) -> &'static str {
        match self {
            ErrorKind::EmptyDocument => "emptyDocumentError",
            ErrorKind::PrematureEnd => "prematureDocumentEndError",
            ErrorKind::DocumentStart => "documentStartError",
            ErrorKind::InvalidCharacterRef => "invalidCharacterRefError",
            ErrorKind::MismatchedTag => "tagNameMismatchError",
            ErrorKind::DuplicateAttribute => "duplicateAttributeError",
            ErrorKind::MalformedMarkup => "malformedMarkupError",
            ErrorKind::TooDeep => "tooDeepError",
            ErrorKind::DelegateAborted => "delegateAbortedParseError",
        }
    }
}

impl std::fmt::Display for ErrorKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

/// What `parser:parseErrorOccurred:` carries: an `NSError` in
/// `NSXMLParserErrorDomain` with a line and column.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParseError {
    pub code: u64,
    pub kind: ErrorKind,
    /// 1-based line, as `NSXMLParser` reports.
    pub line: u32,
    /// 1-based byte column within the line.
    pub column: u32,
    pub message: String,
}

impl ParseError {
    /// Ranked-style line for the session log, matching the `[<Framework>:missing]`
    /// convention used elsewhere: it names the exact failure so a real app's
    /// malformed document can be identified from a device log.
    pub fn log_line(&self) -> String {
        format!(
            "[NSXMLParser:missing] kind={} code={} line={} column={} message={}",
            self.kind.name(),
            self.code,
            self.line,
            self.column,
            self.message
        )
    }
}

/// Result of parsing: every event up to the end, plus the fatal error if any.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Outcome {
    pub events: Vec<Event>,
    pub error: Option<ParseError>,
}

impl Outcome {
    /// `-[NSXMLParser parse]` returns NO exactly when an error was reported.
    pub fn succeeded(&self) -> bool {
        self.error.is_none()
    }
}

/// Parse `data` exactly as `NSXMLParser` would deliver it to its delegate.
///
/// The returned event list is complete for the call sequence: a
/// `ParseError` event (if any) is the last element and `error` is also set, so
/// a caller can either replay `events` into the guest delegate or just branch on
/// `succeeded`.
pub fn parse(data: &[u8], options: Options) -> Outcome {
    let mut p = Parser {
        src: data,
        pos: 0,
        options,
        events: Vec::new(),
        scopes: Vec::new(),
        open: Vec::new(),
        scope_depth: Vec::new(),
        seen_root: false,
        root_closed: false,
    };
    p.run();
    let error = match p.events.last() {
        Some(Event::ParseError(e)) => Some(e.clone()),
        _ => None,
    };
    Outcome {
        events: p.events,
        error,
    }
}

struct Scope {
    prefix: String,
    uri: String,
}

struct Parser<'a> {
    src: &'a [u8],
    pos: usize,
    options: Options,
    events: Vec<Event>,
    /// In-scope namespace mappings; index 0 is the default namespace.
    scopes: Vec<Scope>,
    /// Open element names as delivered (local name when namespaces are on).
    open: Vec<String>,
    /// Set once the document's single root element has been closed, so markup
    /// or text after it can be rejected instead of delivered as content.
    root_closed: bool,
    /// Scope count in effect *before* each open element's own mappings, so
    /// closing it can leave exactly the outer scopes in place.
    scope_depth: Vec<usize>,
    seen_root: bool,
}

impl<'a> Parser<'a> {
    fn run(&mut self) {
        if self.src.is_empty() {
            self.fail(ErrorKind::EmptyDocument, "document contains no element");
            return;
        }
        self.events.push(Event::DidStartDocument);
        // A document may begin with a byte-order mark.
        if self.src.starts_with(&[0xEF, 0xBB, 0xBF]) {
            self.pos = 3;
        }
        loop {
            if self.pos >= self.src.len() {
                break;
            }
            if self.src[self.pos] != b'<' {
                self.text();
                if self.failed() {
                    return;
                }
                if !self.seen_root && self.pos < self.src.len() {
                    self.fail(ErrorKind::DocumentStart, "content before the root element");
                    return;
                }
                continue;
            }
            let Some(rest) = self.src.get(self.pos + 1) else {
                self.fail(ErrorKind::PrematureEnd, "input ends after '<'");
                return;
            };
            match rest {
                b'!' if self.starts_with(b"<!--") => self.comment(),
                b'!' if self.starts_with(b"<![CDATA[") => self.cdata(),
                b'!' => self.doctype_or_declaration(),
                b'?' => self.processing_instruction(),
                b'/' => self.end_tag(),
                _ => self.start_tag(),
            }
            if self.failed() {
                return;
            }
        }
        if let Some(open) = self.open.last() {
            self.fail(
                ErrorKind::PrematureEnd,
                &format!("element <{open}> is never closed"),
            );
            return;
        }
        if !self.seen_root {
            self.fail(ErrorKind::EmptyDocument, "document contains no element");
            return;
        }
        self.events.push(Event::DidEndDocument);
    }

    /// True once a `ParseError` event has been appended; every loop in `run`
    /// uses this to stop delivering callbacks after a fatal error.
    fn failed(&self) -> bool {
        matches!(self.events.last(), Some(Event::ParseError(_)))
    }

    fn starts_with(&self, lit: &[u8]) -> bool {
        self.src[self.pos..].starts_with(lit)
    }

    fn fail(&mut self, kind: ErrorKind, message: &str) {
        let at = self.pos;
        self.fail_at(at, kind, message);
    }

    /// Fail with the location of `at`, used where the offending construct starts
    /// earlier than the byte the parser stopped on (e.g. a mismatched end tag).
    fn fail_at(&mut self, at: usize, kind: ErrorKind, message: &str) {
        let (line, column) = self.line_col(at);
        self.events.push(Event::ParseError(ParseError {
            code: kind.code(),
            kind,
            line,
            column,
            message: message.to_string(),
        }));
    }

    /// 1-based line and byte column, computed from the consumed prefix only.
    fn line_col(&self, at: usize) -> (u32, u32) {
        let consumed = &self.src[..at.min(self.src.len())];
        let line = consumed.iter().filter(|b| **b == b'\n').count() as u32 + 1;
        let column = match consumed.iter().rposition(|b| *b == b'\n') {
            Some(nl) => consumed.len() - nl,
            None => consumed.len() + 1,
        } as u32;
        (line, column.max(1))
    }

    fn consume_to(&mut self, needle: &[u8]) -> Option<usize> {
        let start = self.pos;
        let found = self.src[start..]
            .windows(needle.len())
            .position(|w| w == needle)?;
        Some(start + found)
    }

    fn text(&mut self) {
        let start = self.pos;
        let end = self.src[start..]
            .iter()
            .position(|b| *b == b'<')
            .map_or(self.src.len(), |offset| start + offset);
        let raw = String::from_utf8_lossy(&self.src[start..end]).into_owned();
        self.pos = end;
        if !self.seen_root {
            return;
        }
        if self.root_closed && !raw.trim().is_empty() {
            self.fail(ErrorKind::MalformedMarkup, "content after the root element");
            return;
        }
        if raw.trim().is_empty() {
            if !raw.is_empty() {
                self.events.push(Event::IgnorableWhitespace(raw));
            }
            return;
        }
        match decode_entities(&raw) {
            Ok(text) => self.events.push(Event::Characters(text)),
            Err(kind) => self.fail(kind, "character reference cannot be decoded"),
        }
    }

    fn comment(&mut self) {
        let Some(at) = self.consume_to(b"-->") else {
            self.fail(ErrorKind::PrematureEnd, "input ends inside a comment");
            return;
        };
        let body = String::from_utf8_lossy(&self.src[self.pos + 4..at]).into_owned();
        self.pos = at + 3;
        self.events.push(Event::Comment(body));
    }

    fn cdata(&mut self) {
        let Some(at) = self.consume_to(b"]]>") else {
            self.fail(ErrorKind::PrematureEnd, "input ends inside a CDATA section");
            return;
        };
        let body = self.src[self.pos + 9..at].to_vec();
        self.pos = at + 3;
        self.events.push(Event::Cdata(body));
    }

    /// `<?target data?>`; the XML declaration is not reported to the delegate.
    fn processing_instruction(&mut self) {
        let Some(at) = self.consume_to(b"?>") else {
            self.fail(
                ErrorKind::PrematureEnd,
                "input ends inside a processing instruction",
            );
            return;
        };
        let body = String::from_utf8_lossy(&self.src[self.pos + 2..at]).into_owned();
        self.pos = at + 2;
        let mut parts = body.splitn(2, |c: char| c.is_ascii_whitespace());
        let target = parts.next().unwrap_or_default().to_string();
        let data = parts.next().unwrap_or_default().trim_start().to_string();
        if target.is_empty() {
            self.fail(
                ErrorKind::MalformedMarkup,
                "processing instruction without target",
            );
            return;
        }
        if target.eq_ignore_ascii_case("xml") && !self.seen_root {
            return;
        }
        self.events
            .push(Event::ProcessingInstruction { target, data });
    }

    /// `<!DOCTYPE ...>` with an optional internal subset, or any other `<!...>`
    /// declaration such as `<!ENTITY ...>`. No validation, per NSXMLParser.
    fn doctype_or_declaration(&mut self) {
        let mut depth = 0usize;
        let mut quote: Option<u8> = None;
        let mut i = self.pos + 2;
        while i < self.src.len() {
            let byte = self.src[i];
            match quote {
                Some(q) if byte == q => quote = None,
                Some(_) => {}
                None => match byte {
                    b'"' | b'\'' => quote = Some(byte),
                    b'[' => depth += 1,
                    b']' => depth = depth.saturating_sub(1),
                    b'>' if depth == 0 => {
                        self.pos = i + 1;
                        return;
                    }
                    _ => {}
                },
            }
            i += 1;
        }
        self.fail(
            ErrorKind::PrematureEnd,
            "input ends inside a document type declaration",
        );
    }

    fn start_tag(&mut self) {
        if self.root_closed {
            self.fail(ErrorKind::MalformedMarkup, "second root element");
            return;
        }
        let start = self.pos;
        self.pos += 1;
        let name = match self.name() {
            Some(name) => name,
            None => {
                self.pos = start;
                self.fail(ErrorKind::MalformedMarkup, "invalid element name");
                return;
            }
        };
        let mut attributes: Vec<(String, String)> = Vec::new();
        let mut pending_scopes: Vec<Scope> = Vec::new();
        let mut self_closing = false;
        loop {
            self.skip_space();
            let Some(byte) = self.src.get(self.pos).copied() else {
                self.fail(ErrorKind::PrematureEnd, "input ends inside a start tag");
                return;
            };
            match byte {
                b'>' => {
                    self.pos += 1;
                    break;
                }
                b'/' if self.src.get(self.pos + 1) == Some(&b'>') => {
                    self.pos += 2;
                    self_closing = true;
                    break;
                }
                _ => {
                    let Some(attr) = self.name() else {
                        self.fail(ErrorKind::MalformedMarkup, "invalid attribute name");
                        return;
                    };
                    self.skip_space();
                    if self.src.get(self.pos) != Some(&b'=') {
                        self.fail(
                            ErrorKind::MalformedMarkup,
                            &format!("attribute {attr} has no value"),
                        );
                        return;
                    }
                    self.pos += 1;
                    self.skip_space();
                    let Some(quote @ (b'"' | b'\'')) = self.src.get(self.pos).copied() else {
                        self.fail(
                            ErrorKind::MalformedMarkup,
                            &format!("attribute {attr} value is not quoted"),
                        );
                        return;
                    };
                    self.pos += 1;
                    let value_start = self.pos;
                    let Some(offset) = self.src[value_start..].iter().position(|b| *b == quote)
                    else {
                        self.fail(
                            ErrorKind::PrematureEnd,
                            "input ends inside an attribute value",
                        );
                        return;
                    };
                    let raw = String::from_utf8_lossy(&self.src[value_start..value_start + offset]);
                    let value = match decode_entities(&raw) {
                        Ok(value) => value,
                        Err(kind) => {
                            self.fail(kind, "attribute character reference cannot be decoded");
                            return;
                        }
                    };
                    self.pos = value_start + offset + 1;
                    if attributes.iter().any(|(existing, _)| *existing == attr) {
                        self.fail(
                            ErrorKind::DuplicateAttribute,
                            &format!("attribute {attr} appears twice"),
                        );
                        return;
                    }
                    // Namespace declarations are scope changes, not attributes:
                    // with namespaces processed they are consumed by the
                    // mapping callbacks, which is what Foundation exposes.
                    if self.options.process_namespaces
                        && (attr == "xmlns" || attr.starts_with("xmlns:"))
                    {
                        pending_scopes.push(Scope {
                            prefix: attr.strip_prefix("xmlns:").unwrap_or("").to_string(),
                            uri: value,
                        });
                    } else {
                        attributes.push((attr, value));
                    }
                }
            }
        }

        if self.open.len() >= MAX_DEPTH {
            self.fail(
                ErrorKind::TooDeep,
                "element nesting exceeds the supported depth",
            );
            return;
        }

        // Scope changes become visible before the element's own start callback,
        // so its own prefix resolves against the new mappings.
        let outer_scopes = self.scopes.len();
        for scope in &pending_scopes {
            if self.options.report_prefixes {
                self.events.push(Event::StartMappingPrefix {
                    prefix: scope.prefix.clone(),
                    uri: scope.uri.clone(),
                });
            }
            self.scopes.push(Scope {
                prefix: scope.prefix.clone(),
                uri: scope.uri.clone(),
            });
        }

        let (name_out, uri, qualified) = self.names(name.clone());
        self.seen_root = true;
        self.events.push(Event::StartElement {
            name: name_out.clone(),
            namespace_uri: uri.clone(),
            qualified_name: qualified.clone(),
            attributes,
        });
        self.open.push(name_out);
        self.scope_depth.push(outer_scopes);

        if self_closing {
            // Reported as a start followed by an end, like NSXMLParser does for
            // an empty-element tag.
            self.events.push(Event::EndElement {
                name: self.open.pop().unwrap_or_default(),
                namespace_uri: uri,
                qualified_name: qualified,
            });
            self.close_scopes();
            self.root_closed = self.open.is_empty();
        }
    }

    fn end_tag(&mut self) {
        let start = self.pos;
        self.pos += 2;
        let Some(raw) = self.name() else {
            self.pos = start;
            self.fail(ErrorKind::MalformedMarkup, "invalid end tag name");
            return;
        };
        self.skip_space();
        if self.src.get(self.pos) != Some(&b'>') {
            self.fail(ErrorKind::PrematureEnd, "input ends inside an end tag");
            return;
        }
        self.pos += 1;
        let (name_out, uri, qualified) = self.names(raw.clone());
        let Some(open) = self.open.pop() else {
            self.fail_at(
                start,
                ErrorKind::MismatchedTag,
                &format!("end tag </{raw}> with no open element"),
            );
            return;
        };
        if open != name_out {
            self.fail_at(
                start,
                ErrorKind::MismatchedTag,
                &format!("end tag </{raw}> does not match <{open}>"),
            );
            return;
        }
        self.events.push(Event::EndElement {
            name: name_out,
            namespace_uri: uri,
            qualified_name: qualified,
        });
        // The scope introduced by the element that just closed goes out of
        // scope now, so sibling elements cannot see it.
        self.close_scopes();
        self.root_closed = self.open.is_empty();
    }

    /// Drop the namespace mappings the element being closed introduced, leaving
    /// exactly the scopes that were in effect before its start tag.
    fn close_scopes(&mut self) {
        let keep = self.scope_depth.pop().unwrap_or(0);
        while self.scopes.len() > keep {
            if let Some(scope) = self.scopes.pop() {
                if self.options.report_prefixes {
                    self.events.push(Event::EndMappingPrefix(scope.prefix));
                }
            }
        }
    }

    /// Read an XML name (letters, digits, `_`, `-`, `.`, `:`) at `pos`.
    fn name(&mut self) -> Option<String> {
        let start = self.pos;
        while let Some(byte) = self.src.get(self.pos).copied() {
            let ok = byte.is_ascii_alphanumeric()
                || matches!(byte, b'_' | b'-' | b'.' | b':')
                || byte >= 0x80;
            if !ok {
                break;
            }
            self.pos += 1;
        }
        if self.pos == start {
            return None;
        }
        Some(String::from_utf8_lossy(&self.src[start..self.pos]).into_owned())
    }

    fn skip_space(&mut self) {
        while matches!(self.src.get(self.pos), Some(b' ' | b'\t' | b'\r' | b'\n')) {
            self.pos += 1;
        }
    }

    /// `(elementName, namespaceURI, qualifiedName)` for the current options.
    fn names(&self, raw: String) -> (String, Option<String>, Option<String>) {
        if !self.options.process_namespaces {
            return (raw, None, None);
        }
        let (prefix, local) = match raw.split_once(':') {
            Some((prefix, local)) => (prefix, local.to_string()),
            None => ("", raw.clone()),
        };
        let uri = self
            .scopes
            .iter()
            .rev()
            .find(|scope| scope.prefix == prefix)
            .map(|scope| scope.uri.clone());
        (local, uri, Some(raw))
    }
}

/// Decode `&amp;`, `&lt;`, `&gt;`, `&quot;`, `&apos;`, `&#NNN;` and `&#xHH;`.
fn decode_entities(input: &str) -> Result<String, ErrorKind> {
    if !input.contains('&') {
        return Ok(input.to_string());
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        let tail = &rest[at + 1..];
        let Some(end) = tail.find(';') else {
            return Err(ErrorKind::InvalidCharacterRef);
        };
        let entity = &tail[..end];
        match entity {
            "amp" => out.push('&'),
            "lt" => out.push('<'),
            "gt" => out.push('>'),
            "quot" => out.push('"'),
            "apos" => out.push('\''),
            _ => {
                let code = if let Some(hex) = entity
                    .strip_prefix("#x")
                    .or_else(|| entity.strip_prefix("#X"))
                {
                    u32::from_str_radix(hex, 16).ok()
                } else if let Some(dec) = entity.strip_prefix('#') {
                    dec.parse::<u32>().ok()
                } else {
                    // Named entities other than the five predefined ones need a
                    // DTD declaration, which this parser does not validate.
                    return Err(ErrorKind::InvalidCharacterRef);
                };
                let Some(code) = code else {
                    return Err(ErrorKind::InvalidCharacterRef);
                };
                match char::from_u32(code) {
                    Some(c) => out.push(c),
                    None => return Err(ErrorKind::InvalidCharacterRef),
                }
            }
        }
        rest = &tail[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(data: &str) -> Vec<Event> {
        parse(data.as_bytes(), Options::default()).events
    }

    fn namespaced(data: &str) -> Vec<Event> {
        parse(
            data.as_bytes(),
            Options {
                process_namespaces: true,
                report_prefixes: true,
            },
        )
        .events
    }

    fn err(data: &str) -> ParseError {
        parse(data.as_bytes(), Options::default())
            .error
            .expect("expected a fatal parse error")
    }

    #[test]
    fn start_and_end_element_callbacks_carry_names_and_attributes_in_document_order() {
        let events = ev(r#"<a x="1" y='two'>t</a>"#);
        assert_eq!(events[0], Event::DidStartDocument);
        assert_eq!(
            events[1],
            Event::StartElement {
                name: "a".into(),
                namespace_uri: None,
                qualified_name: None,
                attributes: vec![("x".into(), "1".into()), ("y".into(), "two".into())],
            }
        );
        assert_eq!(events[2], Event::Characters("t".into()));
        assert_eq!(
            events[3],
            Event::EndElement {
                name: "a".into(),
                namespace_uri: None,
                qualified_name: None,
            }
        );
        assert_eq!(events[4], Event::DidEndDocument);
        assert_eq!(events.len(), 5);
    }

    #[test]
    fn self_closing_element_delivers_start_then_end_like_nsxmlparser() {
        let events = ev("<r><leaf a=\"b\"/></r>");
        let kinds: Vec<&str> = events
            .iter()
            .map(|e| match e {
                Event::StartElement { name, .. } => {
                    if name == "r" {
                        "start-r"
                    } else {
                        "start-leaf"
                    }
                }
                Event::EndElement { name, .. } => {
                    if name == "r" {
                        "end-r"
                    } else {
                        "end-leaf"
                    }
                }
                Event::DidStartDocument => "start-doc",
                Event::DidEndDocument => "end-doc",
                _ => "other",
            })
            .collect();
        assert_eq!(
            kinds,
            [
                "start-doc",
                "start-r",
                "start-leaf",
                "end-leaf",
                "end-r",
                "end-doc"
            ]
        );
    }

    #[test]
    fn character_data_and_ignorable_whitespace_are_separate_callbacks() {
        let events = ev("<r>\n  <a>hello &amp; bye &#65;&#x42;</a>\n</r>");
        assert!(events.contains(&Event::IgnorableWhitespace("\n  ".into())));
        assert!(events.contains(&Event::Characters("hello & bye AB".into())));
        // Text coalescing is allowed to split, but never to drop content.
        let text: String = events
            .iter()
            .filter_map(|e| match e {
                Event::Characters(s) => Some(s.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(text, "hello & bye AB");
    }

    #[test]
    fn cdata_comment_and_processing_instruction_use_their_own_callbacks() {
        let events = ev("<r><![CDATA[<raw> & bytes]]><!--note--><?app go now?></r>");
        assert!(events.contains(&Event::Cdata(b"<raw> & bytes".to_vec())));
        assert!(events.contains(&Event::Comment("note".into())));
        assert!(events.contains(&Event::ProcessingInstruction {
            target: "app".into(),
            data: "go now".into(),
        }));
        // CDATA bytes are NSData and must never be entity-decoded or split.
        assert!(!events
            .iter()
            .any(|e| matches!(e, Event::Characters(s) if s.contains("raw"))));
    }

    #[test]
    fn xml_declaration_is_not_reported_but_other_instructions_are() {
        let events = ev("<?xml version=\"1.0\"?><r/><?after data?>");
        assert!(!events.iter().any(|e| matches!(
            e,
            Event::ProcessingInstruction { target, .. } if target == "xml"
        )));
        assert!(events.contains(&Event::ProcessingInstruction {
            target: "after".into(),
            data: "data".into(),
        }));
    }

    #[test]
    fn doctype_with_internal_subset_is_skipped_without_validation() {
        let events =
            ev("<!DOCTYPE note [ <!ENTITY x \"y\"><!ELEMENT note (#PCDATA)> ]><note>a</note>");
        assert_eq!(
            events[1],
            Event::StartElement {
                name: "note".into(),
                namespace_uri: None,
                qualified_name: None,
                attributes: vec![],
            }
        );
        assert!(parse(
            "<!DOCTYPE note [ <!ENTITY x \"y\"> ]><note>a</note>".as_bytes(),
            Options::default()
        )
        .succeeded());
        // A document that would fail validation still parses.
        assert!(parse(b"<note><undeclared/></note>", Options::default()).succeeded());
    }

    #[test]
    fn namespaces_off_reports_qualified_names_and_no_namespace_arguments() {
        let events = ev("<p:r xmlns:p=\"urn:x\"><p:c/></p:r>");
        assert_eq!(
            events[1],
            Event::StartElement {
                name: "p:r".into(),
                namespace_uri: None,
                qualified_name: None,
                // Without namespace processing the declaration stays an attribute.
                attributes: vec![("xmlns:p".into(), "urn:x".into())],
            }
        );
    }

    #[test]
    fn namespaces_on_split_local_name_resolve_uri_and_report_prefix_scopes() {
        let events = namespaced("<p:r xmlns:p=\"urn:x\"><p:c/><q:d xmlns:q=\"urn:y\"/></p:r>");
        assert_eq!(
            events[1],
            Event::StartMappingPrefix {
                prefix: "p".into(),
                uri: "urn:x".into()
            }
        );
        let start = events
            .iter()
            .find(|e| matches!(e, Event::StartElement { name, .. } if name == "r"))
            .unwrap();
        assert_eq!(
            *start,
            Event::StartElement {
                name: "r".into(),
                namespace_uri: Some("urn:x".into()),
                qualified_name: Some("p:r".into()),
                attributes: vec![],
            }
        );
        // A child inherits the parent's mapping.
        assert!(events.contains(&Event::StartElement {
            name: "c".into(),
            namespace_uri: Some("urn:x".into()),
            qualified_name: Some("p:c".into()),
            attributes: vec![],
        }));
        // The child's own declaration is reported and then ends with it.
        let q_start = events
            .iter()
            .position(|e| matches!(e, Event::StartMappingPrefix { prefix, .. } if prefix == "q"))
            .expect("q mapping reported");
        let q_end = events
            .iter()
            .position(|e| matches!(e, Event::EndMappingPrefix(p) if p == "q"))
            .expect("q mapping ends");
        assert!(q_end > q_start);
        // The parent's mapping outlives the child.
        let p_end = events
            .iter()
            .position(|e| matches!(e, Event::EndMappingPrefix(p) if p == "p"))
            .expect("p mapping ends");
        assert!(p_end > q_end);
    }

    #[test]
    fn empty_document_reports_empty_document_error_code_4() {
        for data in ["", "   "] {
            let e = err(data);
            assert_eq!(e.kind, ErrorKind::EmptyDocument);
            assert_eq!(e.code, 4);
            assert!(e.log_line().contains("emptyDocumentError"));
        }
    }

    #[test]
    fn unterminated_input_reports_premature_document_end_code_5() {
        let e = err("<a><b>text");
        assert_eq!(e.kind, ErrorKind::PrematureEnd);
        assert_eq!(e.code, 5);
        assert_eq!(e.line, 1);
        // Fatal error arrives after the events that did happen, and parse fails.
        let outcome = parse(b"<a><b>text", Options::default());
        assert!(!outcome.succeeded());
        assert!(matches!(outcome.events.last(), Some(Event::ParseError(_))));
        // Every callback before the fatal error is still delivered.
        assert_eq!(outcome.events.len(), 5); // doc, a, b, characters, error
    }

    #[test]
    fn leading_content_and_second_root_fail_instead_of_producing_events() {
        let e = err("junk<a/>");
        assert_eq!(e.kind, ErrorKind::DocumentStart);
        assert_eq!(e.code, 3);

        let e = err("<a/><b/>");
        assert_eq!(e.kind, ErrorKind::MalformedMarkup);
        let e = err("<a/>trailing");
        assert_eq!(e.kind, ErrorKind::MalformedMarkup);
    }

    #[test]
    fn mismatched_end_tag_and_duplicate_attribute_are_fatal_with_location() {
        let e = err("<a>\n  <b></a>");
        assert_eq!(e.kind, ErrorKind::MismatchedTag);
        // The reported location is the start of the offending end tag.
        assert_eq!((e.line, e.column), (2, 6));

        let e = err("<a x=\"1\" x=\"2\"/>");
        assert_eq!(e.kind, ErrorKind::DuplicateAttribute);
        assert!(e.message.contains('x'));
    }

    #[test]
    fn bad_character_references_are_rejected_in_text_and_attributes() {
        assert_eq!(err("<a>&nope;</a>").kind, ErrorKind::InvalidCharacterRef);
        assert_eq!(err("<a>x &amp</a>").kind, ErrorKind::InvalidCharacterRef);
        assert_eq!(
            err("<a x=\"&#xZZ;\"/>").kind,
            ErrorKind::InvalidCharacterRef
        );
        assert_eq!(
            err("<a>&#999999999;</a>").kind,
            ErrorKind::InvalidCharacterRef
        );
    }

    #[test]
    fn depth_limit_reports_structured_failure_instead_of_recursing() {
        let deep = "<x>".repeat(MAX_DEPTH + 1);
        let e = err(&deep);
        assert_eq!(e.kind, ErrorKind::TooDeep);
        assert_eq!(e.code, 1);
    }

    #[test]
    fn parse_error_carries_the_error_domain_code_and_a_ranked_log_line() {
        let e = err("<a></b>");
        assert_eq!(e.code, e.kind.code());
        let line = e.log_line();
        assert!(line.starts_with("[NSXMLParser:missing]"));
        assert!(line.contains("tagNameMismatchError"));
        assert!(line.contains("line=1"));
    }

    // --- dispatch glue: the delegate receives real callbacks ---

    fn args(a: [u64; 8]) -> StubArgs<'static> {
        StubArgs {
            name: "objc_msgSend",
            args: a,
            fp: [0; 8],
            call_site: 0,
            guest_pc: 0,
            on_main_thread: true,
            sp: 0,
            all_regs: [0; 31],
            addr_names: std::sync::Arc::new(std::collections::HashMap::new()),
        }
    }

    fn setup() -> (FrameworkState, GuestMemory) {
        (FrameworkState::new(), GuestMemory::new())
    }

    fn parser(g: &mut FrameworkState, document: &str, mem: &GuestMemory) -> u64 {
        let data = g.objc.alloc_object("NSData");
        g.data_blobs.insert(data, document.as_bytes().to_vec());
        let parser = g.objc.alloc_object("NSXMLParser");
        let out = instance_message(
            g,
            parser,
            "initWithData:",
            &args([parser, 0, data, 0, 0, 0, 0, 0]),
            mem,
        );
        assert!(matches!(out, Some(StubOutcome::Return(_))), "{out:?}");
        parser
    }

    fn delegate(g: &mut FrameworkState, methods: &[(&str, u64)]) -> u64 {
        let class = g
            .objc
            .register_class("ParserDelegate", Some("NSObject"), vec![]);
        for (selector, imp) in methods {
            let selector = g.objc.intern_selector(selector);
            g.objc.add_method(class, selector, *imp);
        }
        g.objc.alloc_object("ParserDelegate")
    }

    #[test]
    fn delegate_calls_follow_document_order_with_real_argument_objects() {
        let (mut g, mem) = setup();
        let p = parser(&mut g, r#"<a x="1">t</a>"#, &mem);
        let d = delegate(
            &mut g,
            &[
                ("parserDidStartDocument:", 0x1000),
                (
                    "parser:didStartElement:namespaceURI:qualifiedName:attributes:",
                    0x1001,
                ),
                ("parser:foundCharacters:", 0x1002),
                ("parser:didEndElement:namespaceURI:qualifiedName:", 0x1003),
                ("parserDidEndDocument:", 0x1004),
            ],
        );
        let outcome = parse(br#"<a x="1">t</a>"#, Options::default());
        let calls = plan_calls(&mut g, d, p, &outcome.events);
        assert_eq!(
            calls.iter().map(|c| c.imp).collect::<Vec<_>>(),
            vec![0x1000, 0x1001, 0x1002, 0x1003, 0x1004],
            "callbacks must arrive in document order"
        );
        let start = &calls[1];
        assert_eq!(start.args[0], d, "x0 is the delegate");
        assert_eq!(start.args[2], p, "the parser is the first argument");
        assert_eq!(g.get_string(start.args[3]), Some("a"));
        assert_eq!(start.args[4], 0, "namespaceURI is nil without namespaces");
        assert_eq!(start.args[5], 0, "qualifiedName is nil without namespaces");
        let attributes = g
            .dictionaries
            .get(&start.args[6])
            .cloned()
            .expect("attributes dictionary");
        assert_eq!(attributes.len(), 1);
        assert_eq!(g.get_string(attributes[0].0), Some("x"));
        assert_eq!(g.get_string(attributes[0].1), Some("1"));
        let characters = &calls[2];
        assert_eq!(g.get_string(characters.args[3]), Some("t"));
        let end = &calls[3];
        assert_eq!(g.get_string(end.args[3]), Some("a"));
    }

    #[test]
    fn parse_drives_the_guest_delegate_instead_of_deferring_it() {
        let (mut g, mem) = setup();
        let p = parser(&mut g, "<a/>", &mem);
        let d = delegate(
            &mut g,
            &[(
                "parser:didStartElement:namespaceURI:qualifiedName:attributes:",
                0x2000,
            )],
        );
        let _ = instance_message(
            &mut g,
            p,
            "setDelegate:",
            &args([p, 0, d, 0, 0, 0, 0, 0]),
            &mem,
        );
        let out = instance_message(&mut g, p, "parse", &args([p, 0, 0, 0, 0, 0, 0, 0]), &mem);
        assert!(
            matches!(out, Some(StubOutcome::GuestCallback(_))),
            "parse must start a real guest callback, got {out:?}"
        );
    }

    #[test]
    fn a_delegate_without_parser_methods_leaves_parse_as_a_plain_result() {
        let (mut g, mem) = setup();
        let p = parser(&mut g, "<a/>", &mem);
        let d = delegate(&mut g, &[]);
        let _ = instance_message(
            &mut g,
            p,
            "setDelegate:",
            &args([p, 0, d, 0, 0, 0, 0, 0]),
            &mem,
        );
        assert_eq!(
            instance_message(&mut g, p, "parse", &args([p, 0, 0, 0, 0, 0, 0, 0]), &mem),
            Some(StubOutcome::Return(1))
        );
    }

    #[test]
    fn parse_error_reaches_the_delegate_with_the_domain_code() {
        let (mut g, mem) = setup();
        let p = parser(&mut g, "<a></b>", &mem);
        let d = delegate(&mut g, &[("parser:parseErrorOccurred:", 0x3000)]);
        let outcome = parse(b"<a></b>", Options::default());
        let calls = plan_calls(&mut g, d, p, &outcome.events);
        assert_eq!(calls.len(), 1, "only the error callback is implemented");
        assert_eq!(calls[0].imp, 0x3000);
        let error = calls[0].args[3];
        assert_eq!(g.objc.object_class(error), Some("NSError"));
        let (code, kind) = g.errors.get(&error).cloned().expect("error object state");
        assert_eq!(code, ErrorKind::MismatchedTag.code() as i64);
        assert_eq!(kind, "tagNameMismatchError");
    }
}

use super::{FrameworkState, GuestMemory, StubOutcome};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use wineglass_runtime::stubs::{GuestCallback, GuestCallbackResult, StubArgs};

/// Per-parser guest state kept by the glue below.
#[derive(Clone, Debug, Default)]
pub struct ParserState {
    pub data: Vec<u8>,
    pub delegate: u64,
    pub process_namespaces: bool,
    pub report_prefixes: bool,
    pub last_error: Option<ParseError>,
}

/// One planned delegate message: the guest IMP to call and its `x0..x7`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DelegateCall {
    pub imp: u64,
    pub args: [u64; 8],
}

fn nsstring(g: &mut FrameworkState, text: &str) -> u64 {
    g.ns_string(text.to_string())
}

fn optional_nsstring(g: &mut FrameworkState, text: &Option<String>) -> u64 {
    match text {
        Some(text) => nsstring(g, text),
        None => 0,
    }
}

fn nsdata(g: &mut FrameworkState, bytes: Vec<u8>) -> u64 {
    let id = g.objc.alloc_object("NSData");
    g.data_blobs.insert(id, bytes);
    id
}

/// The `attributes` argument: an `NSDictionary` of `NSString` name/value
/// pairs in document order, as the parser delivers them.
fn nsdictionary(g: &mut FrameworkState, attributes: &[(String, String)]) -> u64 {
    let id = g.objc.alloc_object("NSDictionary");
    let mut pairs = Vec::with_capacity(attributes.len());
    for (name, value) in attributes {
        let name = nsstring(g, name);
        let value = nsstring(g, value);
        pairs.push((name, value));
    }
    g.dictionaries.insert(id, pairs);
    id
}

fn nserror(g: &mut FrameworkState, error: &ParseError) -> u64 {
    let id = g.objc.alloc_object("NSError");
    g.errors
        .insert(id, (error.code as i64, error.kind.name().to_string()));
    id
}

/// The delegate call one parsed event delivers, or `None` when the delegate
/// does not implement that optional method (UIKit only sends a callback a
/// delegate responds to). Argument objects are allocated here because they
/// are `NSString`/`NSData`/`NSDictionary`/`NSError` values whose lifetime is
/// the callback.
fn call_for(
    g: &mut FrameworkState,
    delegate: u64,
    parser: u64,
    event: &Event,
) -> Option<DelegateCall> {
    let (selector, objects): (&'static str, Vec<u64>) = match event {
        Event::DidStartDocument => ("parserDidStartDocument:", Vec::new()),
        Event::DidEndDocument => ("parserDidEndDocument:", Vec::new()),
        Event::StartElement {
            name,
            namespace_uri,
            qualified_name,
            attributes,
        } => {
            let name = nsstring(g, name);
            let uri = optional_nsstring(g, namespace_uri);
            let qualified = optional_nsstring(g, qualified_name);
            let attributes = nsdictionary(g, attributes);
            (
                "parser:didStartElement:namespaceURI:qualifiedName:attributes:",
                vec![name, uri, qualified, attributes],
            )
        }
        Event::EndElement {
            name,
            namespace_uri,
            qualified_name,
        } => {
            let name = nsstring(g, name);
            let uri = optional_nsstring(g, namespace_uri);
            let qualified = optional_nsstring(g, qualified_name);
            (
                "parser:didEndElement:namespaceURI:qualifiedName:",
                vec![name, uri, qualified],
            )
        }
        Event::Characters(text) => {
            let text = nsstring(g, text);
            ("parser:foundCharacters:", vec![text])
        }
        Event::IgnorableWhitespace(text) => {
            let text = nsstring(g, text);
            ("parser:foundIgnorableWhitespace:", vec![text])
        }
        Event::Cdata(bytes) => {
            let data = nsdata(g, bytes.clone());
            ("parser:foundCDATA:", vec![data])
        }
        Event::Comment(text) => {
            let text = nsstring(g, text);
            ("parser:foundComment:", vec![text])
        }
        Event::ProcessingInstruction { target, data } => {
            let target = nsstring(g, target);
            let data = nsstring(g, data);
            (
                "parser:foundProcessingInstructionWithTarget:data:",
                vec![target, data],
            )
        }
        Event::StartMappingPrefix { prefix, uri } => {
            let prefix = nsstring(g, prefix);
            let uri = nsstring(g, uri);
            ("parser:didStartMappingPrefix:toURI:", vec![prefix, uri])
        }
        Event::EndMappingPrefix(prefix) => {
            let prefix = nsstring(g, prefix);
            ("parser:didEndMappingPrefix:", vec![prefix])
        }
        Event::ParseError(error) => {
            let error = nserror(g, error);
            ("parser:parseErrorOccurred:", vec![error])
        }
    };
    let class = g.objc.object_class(delegate).map(str::to_owned)?;
    let imp = g.objc.lookup_guest_imp(&class, selector)?;
    let selector_id = g.objc.intern_selector(selector);
    let mut args = [0u64; 8];
    args[0] = delegate;
    args[1] = selector_id;
    args[2] = parser;
    let slots = 5.min(objects.len());
    args[3..3 + slots].copy_from_slice(&objects[..slots]);
    Some(DelegateCall { imp, args })
}

/// Plan every delegate message for one parse, in document order. A delegate
/// that implements none of the events' optional methods yields no calls,
/// which is a normal outcome, not an error.
fn plan_calls(
    g: &mut FrameworkState,
    delegate: u64,
    parser: u64,
    events: &[Event],
) -> Vec<DelegateCall> {
    let mut calls = Vec::with_capacity(events.len());
    for event in events {
        if let Some(call) = call_for(g, delegate, parser, event) {
            calls.push(call);
        }
    }
    calls
}

/// Drives one delegate message after another, one guest call at a time, so a
/// guest sees exactly the documented callback order without the host needing
/// a re-entrant interpreter. All argument objects are built up front, so the
/// resume closures need no framework state.
struct Deliver {
    calls: Mutex<VecDeque<DelegateCall>>,
    /// `-[NSXMLParser parse]` result, returned once every callback is done.
    result: u64,
}

impl Deliver {
    fn drive(self: &Arc<Self>) -> GuestCallbackResult {
        let next = {
            let mut calls = self.calls.lock().unwrap_or_else(|e| e.into_inner());
            calls.pop_front()
        };
        match next {
            None => GuestCallbackResult::Return(self.result),
            Some(call) => {
                let me = Arc::clone(self);
                GuestCallbackResult::Call(GuestCallback::new(
                    call.imp,
                    call.args,
                    move |_ret, _mem| me.drive(),
                ))
            }
        }
    }
}

pub(super) fn instance_message(
    g: &mut FrameworkState,
    receiver: u64,
    sel: &str,
    a: &StubArgs,
    _mem: &GuestMemory,
) -> Option<StubOutcome> {
    if g.objc.object_class(receiver) != Some("NSXMLParser") {
        return None;
    }
    let state = g.xml_parsers.entry(receiver).or_default();
    match sel {
        "initWithData:" => {
            state.data = g.data_blobs.get(&a.args[2]).cloned().unwrap_or_default();
            Some(StubOutcome::Return(receiver))
        }
        "setDelegate:" => {
            state.delegate = a.args[2];
            Some(StubOutcome::Return(0))
        }
        "delegate" => Some(StubOutcome::Return(state.delegate)),
        "setShouldProcessNamespaces:" => {
            state.process_namespaces = a.args[2] != 0;
            Some(StubOutcome::Return(0))
        }
        "shouldProcessNamespaces" => Some(StubOutcome::Return(u64::from(state.process_namespaces))),
        "setShouldReportNamespacePrefixes:" => {
            state.report_prefixes = a.args[2] != 0;
            Some(StubOutcome::Return(0))
        }
        "shouldReportNamespacePrefixes" => {
            Some(StubOutcome::Return(u64::from(state.report_prefixes)))
        }
        "parse" => {
            let data = state.data.clone();
            let options = Options {
                process_namespaces: state.process_namespaces,
                report_prefixes: state.report_prefixes,
            };
            let delegate = state.delegate;
            let outcome = parse(&data, options);
            let succeeded = outcome.succeeded();
            let error = outcome.error.clone();
            // The table borrow ends with the uses above; delivering callbacks
            // needs the whole framework state (string/data/dictionary objects,
            // the Objective-C registry).
            if let Some(entry) = g.xml_parsers.get_mut(&receiver) {
                entry.last_error = error;
            }
            let result = u64::from(succeeded);
            if delegate == 0 {
                return Some(StubOutcome::Return(result));
            }
            let calls = plan_calls(g, delegate, receiver, &outcome.events);
            if calls.is_empty() {
                // The delegate implements none of the events' optional
                // methods, so `parse` simply reports its result.
                return Some(StubOutcome::Return(result));
            }
            let deliver = Arc::new(Deliver {
                calls: Mutex::new(calls.into()),
                result,
            });
            match deliver.drive() {
                GuestCallbackResult::Call(callback) => Some(StubOutcome::GuestCallback(callback)),
                GuestCallbackResult::Return(value) => Some(StubOutcome::Return(value)),
                GuestCallbackResult::Fail(_) => Some(StubOutcome::Return(result)),
            }
        }
        "parserError" => match &state.last_error {
            Some(error) => {
                let id = g.objc.alloc_object("NSError");
                g.errors
                    .insert(id, (error.code as i64, error.kind.name().to_string()));
                Some(StubOutcome::Return(id))
            }
            None => Some(StubOutcome::Return(0)),
        },
        "abortParsing" => Some(StubOutcome::Return(0)),
        _ => None,
    }
}
