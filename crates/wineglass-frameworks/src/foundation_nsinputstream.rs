//! `NSInputStream`: documented Foundation input-stream semantics.
//!
//! The model follows Apple's documentation for the parts of `NSInputStream` a
//! game can use without a run loop:
//!
//! * A stream starts in `NSStreamStatusNotOpen` (0) and `open` moves it to
//!   `NSStreamStatusOpen` (2); `close` moves it to `NSStreamStatusClosed` (6)
//!   and unread data is gone, because nothing can read it again.
//! * `read:maxLength:` returns "the number of bytes actually read, or `-1` if
//!   an error occurred". A read that drains the source moves the stream to
//!   `NSStreamStatusAtEnd` (5) and the next read returns `0`: the source is
//!   exhausted, not broken. Reading a stream that is not open, has been closed,
//!   or is in error returns `-1` and records the reason.
//! * `getBuffer:length:` returns NO when the stream has no internal buffer to
//!   hand out, which is the documented meaning of NO and the honest answer
//!   here; callers then use `read:maxLength:`, which is fully implemented.
//! * `hasBytesAvailable` answers from the stream itself, so it always agrees
//!   with what the next `read:maxLength:` will do.
//! * `streamStatus` and `streamError` report the state and, after a failed
//!   `open`, a Cocoa "file does not exist" error (code 260) rather than an
//!   invented description.
//! * `propertyForKey:`/`setProperty:forKey:` keep per-stream properties and
//!   return what was set; `delegate`/`setDelegate:` store the delegate.
//!
//! What this module does not do: deliver delegate callbacks or run-loop
//! scheduling. There is no run loop in this crate to deliver them, so
//! `scheduleInRunLoop:forMode:` and `removeFromRunLoop:forMode:` accept the
//! call, store nothing that could be mistaken for delivery, and record a ranked
//! missing-API line the first time each is seen. Nothing here knows about any
//! particular app.
#![allow(dead_code)]

/// `NSStreamStatusNotOpen`.
pub const STATUS_NOT_OPEN: u32 = 0;
/// `NSStreamStatusOpening`, reported only while an open is in flight.
pub const STATUS_OPENING: u32 = 1;
/// `NSStreamStatusOpen`.
pub const STATUS_OPEN: u32 = 2;
/// `NSStreamStatusAtEnd`.
pub const STATUS_AT_END: u32 = 5;
/// `NSStreamStatusClosed`.
pub const STATUS_CLOSED: u32 = 6;
/// `NSStreamStatusError`.
pub const STATUS_ERROR: u32 = 7;

/// `NSCocoaErrorDomain` code for "The file doesn't exist.".
pub const FILE_MISSING_CODE: i64 = 260;

/// Largest source a stream may read from, in bytes.
pub const MAX_SOURCE_BYTES: usize = 64 * 1024 * 1024;
/// Largest single `read:maxLength:` request honoured, in bytes.
pub const MAX_READ: usize = 8 * 1024 * 1024;

/// Where a stream's bytes come from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// An `NSData` supplied by the guest.
    Data(Vec<u8>),
    /// A path resolved by the caller when the stream is opened.
    File(String),
}

/// A stored `streamError` value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamError {
    pub code: i64,
    pub description: String,
}

#[derive(Debug, Clone)]
struct Stream {
    source: Source,
    /// Loaded content. Empty until a file-backed stream is opened.
    bytes: Vec<u8>,
    pos: usize,
    status: u32,
    error: Option<StreamError>,
    /// `setProperty:forKey:` pairs, in insertion order.
    properties: Vec<(String, u64)>,
    delegate: u64,
    /// `scheduleInRunLoop:forMode:` was called; no callbacks are delivered.
    schedule_requested: bool,
}

impl Stream {
    fn new(source: Source) -> Self {
        let bytes = match &source {
            Source::Data(bytes) => bytes.clone(),
            Source::File(_) => Vec::new(),
        };
        Self {
            source,
            bytes,
            pos: 0,
            status: STATUS_NOT_OPEN,
            error: None,
            properties: Vec::new(),
            delegate: 0,
            schedule_requested: false,
        }
    }

    fn remaining(&self) -> usize {
        self.bytes.len().saturating_sub(self.pos)
    }

    fn readable(&self) -> bool {
        matches!(self.status, STATUS_OPEN | STATUS_AT_END) && self.remaining() > 0
    }
}

/// The outcome of one `read:maxLength:` call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadResult {
    /// The documented return value: bytes read, `0` at end of source, `-1` on
    /// error.
    pub value: i64,
    pub bytes: Vec<u8>,
}

impl ReadResult {
    fn error() -> Self {
        Self {
            value: -1,
            bytes: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Streams {
    entries: Vec<(u64, Stream)>,
    missing: MissingTally,
}

/// Upper bound on live streams, so a leak in the guest cannot grow the table
/// without bound. Past the cap a creation is refused, which the caller reports.
pub const MAX_STREAMS: usize = 256;

impl Streams {
    pub fn new() -> Self {
        Self::default()
    }

    fn slot(&mut self, object: u64) -> Option<&mut Stream> {
        self.entries
            .iter_mut()
            .find(|(id, _)| *id == object)
            .map(|(_, stream)| stream)
    }

    fn get(&self, object: u64) -> Option<&Stream> {
        self.entries
            .iter()
            .find(|(id, _)| *id == object)
            .map(|(_, stream)| stream)
    }

    /// Register a stream over guest data. Refuses oversized sources and a full
    /// table.
    pub fn create_data(&mut self, object: u64, bytes: Vec<u8>) -> bool {
        if bytes.len() > MAX_SOURCE_BYTES || self.entries.len() >= MAX_STREAMS {
            return false;
        }
        self.insert(object, Source::Data(bytes))
    }

    /// Register a stream over a path that the caller resolves at `open`.
    pub fn create_file(&mut self, object: u64, path: String) -> bool {
        if self.entries.len() >= MAX_STREAMS {
            return false;
        }
        self.insert(object, Source::File(path))
    }

    fn insert(&mut self, object: u64, source: Source) -> bool {
        if self.entries.iter().any(|(id, _)| *id == object) {
            return false;
        }
        self.entries.push((object, Stream::new(source)));
        true
    }

    /// The path a file-backed stream still needs, for the caller to load.
    pub fn pending_path(&self, object: u64) -> Option<&str> {
        match &self.get(object)?.source {
            Source::File(path) if self.get(object)?.status == STATUS_NOT_OPEN => Some(path),
            _ => None,
        }
    }

    /// `open`. `file_bytes` is what the caller loaded for a file-backed stream;
    /// `None` means the path could not be read, which becomes the documented
    /// "file does not exist" error state. Opening a closed stream stays closed:
    /// Apple documents `open` for a fresh stream, and silently reopening a
    /// closed one would resurrect data the guest already discarded.
    pub fn open(&mut self, object: u64, file_bytes: Option<Vec<u8>>) -> bool {
        let Some(stream) = self.slot(object) else {
            return false;
        };
        match stream.status {
            STATUS_NOT_OPEN => {}
            _ => return true,
        }
        match stream.source.clone() {
            Source::Data(_) => {
                stream.status = STATUS_OPEN;
                true
            }
            Source::File(path) => match file_bytes {
                Some(bytes) if bytes.len() <= MAX_SOURCE_BYTES => {
                    stream.bytes = bytes;
                    stream.pos = 0;
                    stream.status = STATUS_OPEN;
                    true
                }
                Some(_) => {
                    stream.status = STATUS_ERROR;
                    stream.error = Some(StreamError {
                        code: FILE_MISSING_CODE,
                        description: format!("{path} is larger than the stream limit"),
                    });
                    true
                }
                None => {
                    stream.status = STATUS_ERROR;
                    stream.error = Some(StreamError {
                        code: FILE_MISSING_CODE,
                        description: format!("{path} does not exist"),
                    });
                    true
                }
            },
        }
    }

    /// `close`: unread bytes are dropped and the stream reports closed.
    pub fn close(&mut self, object: u64) -> bool {
        let Some(stream) = self.slot(object) else {
            return false;
        };
        stream.bytes = Vec::new();
        stream.pos = 0;
        stream.status = STATUS_CLOSED;
        true
    }

    /// `read:maxLength:`. Returns the documented return value plus the bytes the
    /// caller copies into guest memory.
    pub fn read(&mut self, object: u64, max_length: usize) -> ReadResult {
        let Some(stream) = self.slot(object) else {
            return ReadResult::error();
        };
        if !matches!(stream.status, STATUS_OPEN | STATUS_AT_END) {
            stream.error = Some(StreamError {
                code: 0,
                description: "read on a stream that is not open".to_owned(),
            });
            return ReadResult::error();
        }
        let available = stream.remaining();
        if available == 0 {
            stream.status = STATUS_AT_END;
            return ReadResult {
                value: 0,
                bytes: Vec::new(),
            };
        }
        let take = max_length.min(MAX_READ).min(available);
        if take == 0 {
            return ReadResult {
                value: 0,
                bytes: Vec::new(),
            };
        }
        let end = stream.pos + take;
        let bytes = stream.bytes[stream.pos..end].to_vec();
        stream.pos = end;
        if stream.remaining() == 0 {
            stream.status = STATUS_AT_END;
        }
        ReadResult {
            value: take as i64,
            bytes,
        }
    }

    /// `hasBytesAvailable`.
    pub fn has_bytes_available(&self, object: u64) -> bool {
        self.get(object).is_some_and(Stream::readable)
    }

    pub fn status(&self, object: u64) -> Option<u32> {
        self.get(object).map(|stream| stream.status)
    }

    pub fn error(&self, object: u64) -> Option<&StreamError> {
        self.get(object)?.error.as_ref()
    }

    /// `getBuffer:length:` is answered NO: there is no internal buffer to hand
    /// out, so the caller must use `read:maxLength:`.
    pub fn get_buffer(&self, object: u64) -> Option<bool> {
        self.get(object).map(|_| false)
    }

    pub fn set_property(&mut self, object: u64, key: &str, value: u64) -> bool {
        let Some(stream) = self.slot(object) else {
            return false;
        };
        match stream.properties.iter_mut().find(|(name, _)| name == key) {
            Some(slot) => slot.1 = value,
            None => stream.properties.push((key.to_owned(), value)),
        }
        true
    }

    pub fn property(&self, object: u64, key: &str) -> Option<u64> {
        self.get(object)?
            .properties
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| *value)
    }

    pub fn set_delegate(&mut self, object: u64, delegate: u64) -> bool {
        match self.slot(object) {
            Some(stream) => {
                stream.delegate = delegate;
                true
            }
            None => false,
        }
    }

    pub fn delegate(&self, object: u64) -> Option<u64> {
        self.get(object).map(|stream| stream.delegate)
    }

    /// Record that the guest asked for run-loop scheduling. No callbacks can be
    /// delivered without a run loop, so this only remembers the request and
    /// reports the unsupported path.
    pub fn request_schedule(&mut self, object: u64) -> bool {
        match self.slot(object) {
            Some(stream) => {
                stream.schedule_requested = true;
                true
            }
            None => false,
        }
    }

    pub fn schedule_requested(&self, object: u64) -> bool {
        self.get(object)
            .is_some_and(|stream| stream.schedule_requested)
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Record one unsupported selector; the first hit for each emits a ranked
    /// line.
    pub fn note_unsupported(
        &mut self,
        selector: &str,
        on_main_thread: bool,
        call_site: u64,
    ) -> Option<String> {
        self.missing.record(selector, on_main_thread, call_site)
    }

    pub fn missing_distinct(&self) -> usize {
        self.missing.distinct()
    }
}

// ---- Ranked missing-API accounting ---------------------------------------
// Same weights as the shared missing-API log, so ranks are comparable: a call
// counts once, a main-thread call four more, and every call may consume a
// fabricated default, so it counts once more.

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

fn impact(hit: &MissingHit) -> u64 {
    hit.calls + hit.main_calls * 4 + hit.calls
}

impl MissingTally {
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
            "[wineglass:nsinputstream] missing-API rank #{}/{} [sel] NSInputStream {selector} impact={score} calls={calls} main={main_calls} first_site=0x{first_site:x}",
            rank + 1,
            ranked.len(),
        ))
    }

    pub fn distinct(&self) -> usize {
        self.entries.len()
    }
}

#[cfg(not(wg_standalone_core))]
pub(crate) use guest::{class_message, instance_message, register_class};

#[cfg(not(wg_standalone_core))]
mod guest {
    use super::{Streams, MAX_SOURCE_BYTES, STATUS_ERROR};
    use crate::nsdata_storage;
    use crate::{FrameworkState, GuestMemory, StubOutcome};
    use wineglass_objc::ObjcRuntime;
    use wineglass_runtime::stubs::StubArgs;

    const CLASS: &str = "NSInputStream";

    /// Selectors this module answers. Anything else falls through so the shared
    /// import log can account for it.
    const SELECTORS: &[&str] = &[
        "open",
        "close",
        "read:maxLength:",
        "getBuffer:length:",
        "hasBytesAvailable",
        "streamStatus",
        "streamError",
        "propertyForKey:",
        "setProperty:forKey:",
        "delegate",
        "setDelegate:",
        "scheduleInRunLoop:forMode:",
        "removeFromRunLoop:forMode:",
        "initWithData:",
        "initWithFileAtPath:",
    ];

    pub(crate) fn register_class(objc: &mut ObjcRuntime) {
        objc.register_class(
            CLASS,
            Some("NSObject"),
            SELECTORS.iter().map(|name| (*name).to_owned()).collect(),
        );
    }

    fn is_stream_class(g: &FrameworkState, class: &str) -> bool {
        class == CLASS || g.objc.is_subclass_of(class, CLASS)
    }

    /// Create a stream object over guest data. `data` is an `NSData` object; a
    /// size beyond the stream limit is refused rather than truncated.
    fn new_with_data(g: &mut FrameworkState, data: u64) -> u64 {
        let Some(bytes) = g.data_blobs.get(&data).cloned() else {
            return 0;
        };
        if bytes.len() > MAX_SOURCE_BYTES || g.ns_input_streams.len() >= 256 {
            eprintln!(
                "[wineglass:nsinputstream] refused data stream bytes={} reason=limit",
                bytes.len()
            );
            return 0;
        }
        let object = g.objc.alloc_object(CLASS);
        if g.ns_input_streams.create_data(object, bytes) {
            object
        } else {
            0
        }
    }

    /// Create a stream object over a path. The bytes are read at `open`, the way
    /// a file stream does its I/O on `open` and not at creation.
    fn new_with_path(g: &mut FrameworkState, path: String) -> u64 {
        if g.ns_input_streams.len() >= 256 {
            return 0;
        }
        let object = g.objc.alloc_object(CLASS);
        if g.ns_input_streams.create_file(object, path) {
            object
        } else {
            0
        }
    }

    pub(crate) fn class_message(
        g: &mut FrameworkState,
        cls_name: &str,
        sel: &str,
        a: &StubArgs,
        mem: &GuestMemory,
    ) -> Option<StubOutcome> {
        if !is_stream_class(g, cls_name) {
            return None;
        }
        match sel {
            "inputStreamWithData:" => Some(StubOutcome::Return(new_with_data(g, a.args[2]))),
            "inputStreamWithFileAtPath:" => {
                let path = g.resolve_string_arg(a.args[2], mem);
                Some(StubOutcome::Return(new_with_path(g, path)))
            }
            "inputStreamWithURL:" => {
                let Some(text) = g.urls.get(&a.args[2]).cloned() else {
                    return Some(StubOutcome::Return(0));
                };
                // Only `file:` URLs describe a readable local file; anything
                // else has no bytes this runtime can supply.
                let path = match text.strip_prefix("file://") {
                    Some(rest) => rest.to_owned(),
                    None => return Some(StubOutcome::Return(0)),
                };
                Some(StubOutcome::Return(new_with_path(g, path)))
            }
            _ => None,
        }
    }

    pub(crate) fn instance_message(
        g: &mut FrameworkState,
        receiver: u64,
        sel: &str,
        a: &StubArgs,
        mem: &mut GuestMemory,
    ) -> Option<StubOutcome> {
        let class = g.objc.object_class(receiver)?.to_owned();
        if !is_stream_class(g, &class) {
            return None;
        }
        match sel {
            "initWithData:" => {
                let Some(bytes) = g.data_blobs.get(&a.args[2]).cloned() else {
                    return Some(StubOutcome::Return(0));
                };
                if bytes.len() > MAX_SOURCE_BYTES
                    || !g.ns_input_streams.create_data(receiver, bytes)
                {
                    return Some(StubOutcome::Return(0));
                }
                Some(StubOutcome::Return(receiver))
            }
            "initWithFileAtPath:" => {
                let path = g.resolve_string_arg(a.args[2], mem);
                if g.ns_input_streams.create_file(receiver, path) {
                    Some(StubOutcome::Return(receiver))
                } else {
                    Some(StubOutcome::Return(0))
                }
            }
            "open" => {
                // Load whatever the stream still needs before it opens, then
                // hand the bytes over: a file stream does its I/O on `open`.
                let pending = g.ns_input_streams.pending_path(receiver).map(str::to_owned);
                let bytes = pending.and_then(|path| {
                    let container = g.container.as_ref()?;
                    nsdata_storage::read(container, &path)
                });
                if g.ns_input_streams.open(receiver, bytes) {
                    eprintln!(
                        "[wineglass:nsinputstream] open status={:?}",
                        g.ns_input_streams.status(receiver)
                    );
                }
                Some(StubOutcome::Return(0))
            }
            "close" => {
                g.ns_input_streams.close(receiver);
                Some(StubOutcome::Return(0))
            }
            "read:maxLength:" => {
                let result = g.ns_input_streams.read(receiver, a.args[3] as usize);
                if result.value > 0 && mem.write_bytes(a.args[2], &result.bytes).is_err() {
                    g.ns_input_streams.note_unsupported(
                        "read:maxLength: (unmapped buffer)",
                        a.on_main_thread,
                        a.call_site,
                    );
                    return Some(StubOutcome::Return((-1i64) as u64));
                }
                Some(StubOutcome::Return(result.value as u64))
            }
            "getBuffer:length:" => {
                // NO: no internal buffer is exposed; callers use read:maxLength:.
                Some(StubOutcome::Return(u64::from(
                    match g.ns_input_streams.get_buffer(receiver) {
                        Some(available) => available,
                        None => true,
                    },
                )))
            }
            "hasBytesAvailable" => Some(StubOutcome::Return(u64::from(
                g.ns_input_streams.has_bytes_available(receiver),
            ))),
            "streamStatus" => Some(StubOutcome::Return(u64::from(
                g.ns_input_streams.status(receiver).unwrap_or(STATUS_ERROR),
            ))),
            "streamError" => {
                let error = g.ns_input_streams.error(receiver).cloned()?;
                let object = g.objc.alloc_object("NSError");
                g.errors.insert(object, (error.code, error.description));
                Some(StubOutcome::Return(object))
            }
            "propertyForKey:" => {
                let key = g.resolve_string_arg(a.args[2], mem);
                Some(StubOutcome::Return(
                    g.ns_input_streams.property(receiver, &key).unwrap_or(0),
                ))
            }
            "setProperty:forKey:" => {
                let key = g.resolve_string_arg(a.args[3], mem);
                g.ns_input_streams.set_property(receiver, &key, a.args[2]);
                Some(StubOutcome::Return(0))
            }
            "delegate" => Some(StubOutcome::Return(
                g.ns_input_streams.delegate(receiver).unwrap_or(0),
            )),
            "setDelegate:" => {
                g.ns_input_streams.set_delegate(receiver, a.args[2]);
                Some(StubOutcome::Return(0))
            }
            "scheduleInRunLoop:forMode:" | "removeFromRunLoop:forMode:" => {
                if sel == "scheduleInRunLoop:forMode:" {
                    g.ns_input_streams.request_schedule(receiver);
                }
                if let Some(line) =
                    g.ns_input_streams
                        .note_unsupported(sel, a.on_main_thread, a.call_site)
                {
                    eprintln!("{line}");
                }
                Some(StubOutcome::Return(0))
            }
            _ => None,
        }
    }

    /// Convenience for tests in other modules: number of live streams.
    pub(super) fn stream_count(streams: &Streams) -> usize {
        streams.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data_stream(bytes: &[u8]) -> (Streams, u64) {
        let mut streams = Streams::new();
        let object = 0x1000;
        assert!(streams.create_data(object, bytes.to_vec()));
        (streams, object)
    }

    #[test]
    fn new_stream_is_not_open_and_read_before_open_fails() {
        let (mut streams, object) = data_stream(b"abc");
        assert_eq!(streams.status(object), Some(STATUS_NOT_OPEN));
        assert!(!streams.has_bytes_available(object));
        let read = streams.read(object, 8);
        assert_eq!(read.value, -1);
        assert!(read.bytes.is_empty());
        // The reason is kept for streamError.
        assert!(streams.error(object).is_some());
        assert_eq!(streams.status(object), Some(STATUS_NOT_OPEN));
    }

    #[test]
    fn open_then_read_returns_bytes_in_order_then_reports_at_end() {
        let (mut streams, object) = data_stream(b"hello");
        assert!(streams.open(object, None));
        assert_eq!(streams.status(object), Some(STATUS_OPEN));
        assert!(streams.has_bytes_available(object));

        let first = streams.read(object, 2);
        assert_eq!(first.value, 2);
        assert_eq!(first.bytes, b"he");
        assert!(streams.has_bytes_available(object));

        let rest = streams.read(object, 64);
        assert_eq!(rest.value, 3);
        assert_eq!(rest.bytes, b"llo");
        // Draining the source is not an error: it is end of stream.
        assert_eq!(streams.status(object), Some(STATUS_AT_END));
        assert!(!streams.has_bytes_available(object));

        let after = streams.read(object, 8);
        assert_eq!(after.value, 0);
        assert!(after.bytes.is_empty());
        assert_eq!(streams.status(object), Some(STATUS_AT_END));
    }

    #[test]
    fn read_respects_max_length_and_zero_length() {
        let (mut streams, object) = data_stream(b"0123456789");
        streams.open(object, None);

        let zero = streams.read(object, 0);
        assert_eq!(zero.value, 0);
        assert!(zero.bytes.is_empty());
        assert_eq!(streams.status(object), Some(STATUS_OPEN));

        let three = streams.read(object, 3);
        assert_eq!(three.value, 3);
        assert_eq!(three.bytes, b"012");
        assert_eq!(streams.status(object), Some(STATUS_OPEN));
    }

    #[test]
    fn close_discards_unread_bytes_and_read_after_close_fails() {
        let (mut streams, object) = data_stream(b"abcdef");
        streams.open(object, None);
        assert_eq!(streams.read(object, 2).value, 2);

        assert!(streams.close(object));
        assert_eq!(streams.status(object), Some(STATUS_CLOSED));
        assert!(!streams.has_bytes_available(object));

        let read = streams.read(object, 4);
        assert_eq!(read.value, -1);
        assert!(read.bytes.is_empty());
        assert_eq!(streams.status(object), Some(STATUS_CLOSED));
    }

    #[test]
    fn file_stream_reads_bytes_loaded_at_open() {
        let mut streams = Streams::new();
        let object = 0x2000;
        assert!(streams.create_file(object, "/home/tmp/log.txt".to_owned()));
        assert_eq!(streams.pending_path(object), Some("/home/tmp/log.txt"));
        // Nothing can be read before the bytes exist.
        assert_eq!(streams.read(object, 4).value, -1);

        assert!(streams.open(object, Some(b"line\n".to_vec())));
        assert_eq!(streams.pending_path(object), None);
        assert_eq!(streams.status(object), Some(STATUS_OPEN));
        let read = streams.read(object, 16);
        assert_eq!(read.value, 5);
        assert_eq!(read.bytes, b"line\n");
        assert_eq!(streams.status(object), Some(STATUS_AT_END));
    }

    #[test]
    fn missing_file_reports_documented_error_code() {
        let mut streams = Streams::new();
        let object = 0x2001;
        assert!(streams.create_file(object, "/app/nope.dat".to_owned()));
        assert!(streams.open(object, None));
        assert_eq!(streams.status(object), Some(STATUS_ERROR));
        let error = streams.error(object).expect("error recorded");
        assert_eq!(error.code, FILE_MISSING_CODE);
        assert!(error.description.contains("/app/nope.dat"));
        assert_eq!(streams.read(object, 8).value, -1);
        assert!(!streams.has_bytes_available(object));
    }

    #[test]
    fn get_buffer_is_reported_unavailable() {
        let (streams, object) = data_stream(b"xyz");
        assert_eq!(streams.get_buffer(object), Some(false));
        assert_eq!(streams.get_buffer(0xdead), None);
    }

    #[test]
    fn properties_and_delegate_round_trip() {
        let (mut streams, object) = data_stream(b"abc");
        assert!(streams.set_property(object, "NSStreamDataWrittenToMemoryStreamKey", 0xaa));
        assert_eq!(
            streams.property(object, "NSStreamDataWrittenToMemoryStreamKey"),
            Some(0xaa)
        );
        assert_eq!(streams.property(object, "other"), None);
        // Setting the same key again replaces the value.
        assert!(streams.set_property(object, "NSStreamDataWrittenToMemoryStreamKey", 0xbb));
        assert_eq!(
            streams.property(object, "NSStreamDataWrittenToMemoryStreamKey"),
            Some(0xbb)
        );

        assert_eq!(streams.delegate(object), Some(0));
        assert!(streams.set_delegate(object, 0x1234));
        assert_eq!(streams.delegate(object), Some(0x1234));
    }

    #[test]
    fn open_after_close_does_not_reopen() {
        let (mut streams, object) = data_stream(b"abc");
        streams.open(object, None);
        streams.close(object);
        assert!(streams.open(object, None));
        assert_eq!(streams.status(object), Some(STATUS_CLOSED));
        assert_eq!(streams.read(object, 4).value, -1);
    }

    #[test]
    fn oversized_and_duplicate_sources_are_refused() {
        let mut streams = Streams::new();
        let object = 0x3000;
        let huge = vec![0u8; MAX_SOURCE_BYTES + 1];
        assert!(!streams.create_data(object, huge));
        assert_eq!(streams.len(), 0);

        assert!(streams.create_data(object, b"ok".to_vec()));
        assert!(!streams.create_data(object, b"again".to_vec()));
        assert_eq!(streams.len(), 1);
    }

    #[test]
    fn schedule_request_is_remembered_but_unsupported_paths_are_ranked() {
        let (mut streams, object) = data_stream(b"abc");
        assert!(!streams.schedule_requested(object));
        assert!(streams.request_schedule(object));
        assert!(streams.schedule_requested(object));

        let first = streams
            .note_unsupported("scheduleInRunLoop:forMode:", true, 0x4001)
            .expect("first hit logs");
        assert!(first.contains("missing-API rank #1/1"), "{first}");
        assert!(
            first.contains("NSInputStream scheduleInRunLoop:forMode:"),
            "{first}"
        );
        assert!(first.contains("main=1"), "{first}");

        // A repeat of the same selector is counted but not re-logged.
        assert!(streams
            .note_unsupported("scheduleInRunLoop:forMode:", false, 0x4002)
            .is_none());

        let second = streams
            .note_unsupported("removeFromRunLoop:forMode:", false, 0x4003)
            .expect("new selector logs");
        // The scheduled selector was seen on the main thread twice and still
        // outranks a single off-main call, so this one lands second.
        assert!(second.contains("missing-API rank #2/2"), "{second}");
        assert!(second.contains("removeFromRunLoop:forMode:"), "{second}");
        assert_eq!(streams.missing_distinct(), 2);
    }
}
