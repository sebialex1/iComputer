//! `NSOutputStream`: documented Foundation output-stream semantics.
//!
//! The model follows Apple's documentation for the parts of `NSOutputStream` a
//! game can use without a run loop:
//!
//! * A stream starts in `NSStreamStatusNotOpen` (0); `open` moves it to
//!   `NSStreamStatusOpen` (2) and `close` moves it to `NSStreamStatusClosed` (6).
//!   "Once you close a stream, you can't reopen it", so `open` after `close`
//!   leaves it closed.
//! * `write:maxLength:` returns "the number of bytes written", `0` when "a
//!   fixed-length stream … has reached its capacity", and `-1` on error. Short
//!   writes are legal, and the second parameter is a maximum, not a length.
//! * A stream created with `initToBuffer:capacity:` reports
//!   `NSStreamStatusAtEnd` (5) once the bytes written reach the capacity.
//! * `hasSpaceAvailable` is true "if the receiver can be written to or if a
//!   write must be attempted in order to determine if space is available".
//! * `propertyForKey:NSStreamFileCurrentOffsetKey` answers "the current
//!   absolute offset of the stream"; `NSStreamDataWrittenToMemoryStreamKey`
//!   answers the bytes a memory stream has written.
//! * A file stream does its I/O on `open` (append base) and on `close`
//!   (persisting), so the caller supplies the existing bytes and receives the
//!   final content; nothing is written behind the guest's back.
//!
//! What this module does not do: deliver delegate callbacks or run-loop
//! scheduling. There is no run loop here to deliver them, so
//! `scheduleInRunLoop:forMode:` and `removeFromRunLoop:forMode:` accept the
//! call, record that it happened, and emit a ranked missing-API line the first
//! time each selector is seen. Nothing here knows about any particular app.
#![allow(dead_code)]

/// `NSStreamStatusNotOpen`.
pub const STATUS_NOT_OPEN: u32 = 0;
/// `NSStreamStatusOpening`, reported only while an open is in flight.
pub const STATUS_OPENING: u32 = 1;
/// `NSStreamStatusOpen`.
pub const STATUS_OPEN: u32 = 2;
/// `NSStreamStatusWriting`: documented for a status read during a write.
pub const STATUS_WRITING: u32 = 3;
/// `NSStreamStatusAtEnd`: a fixed-length stream has reached capacity.
pub const STATUS_AT_END: u32 = 5;
/// `NSStreamStatusClosed`.
pub const STATUS_CLOSED: u32 = 6;
/// `NSStreamStatusError`.
pub const STATUS_ERROR: u32 = 7;

/// `NSCocoaErrorDomain` code for a file that cannot be written.
pub const FILE_WRITE_CODE: i64 = 512;

/// Largest sink a stream may hold, in bytes, across memory and file sinks.
pub const MAX_SINK_BYTES: usize = 64 * 1024 * 1024;
/// Largest single `write:maxLength:` accepted, in bytes. A larger request is a
/// short write, which the documented return value already allows.
pub const MAX_WRITE: usize = 8 * 1024 * 1024;
/// Upper bound on live streams, so a guest leak cannot grow the table forever.
pub const MAX_STREAMS: usize = 256;

/// Where a stream's bytes go.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Sink {
    /// `initToMemory` / `outputStreamToMemory`: an unbounded byte buffer.
    Memory,
    /// `initToFileAtPath:append:`: bytes are handed back on `close`.
    File { path: String, append: bool },
    /// `initToBuffer:capacity:`: a fixed-length region of guest memory.
    Buffer { address: u64, capacity: usize },
}

impl Sink {
    pub fn kind(&self) -> &'static str {
        match self {
            Sink::Memory => "memory",
            Sink::File { .. } => "file",
            Sink::Buffer { .. } => "buffer",
        }
    }
}

/// The content a file stream produced, for the caller to persist on `close`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileWrite {
    pub path: String,
    pub bytes: Vec<u8>,
    /// `append` came from `initToFileAtPath:append:`.
    pub append: bool,
}

/// A stored `streamError` value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamError {
    pub code: i64,
    pub description: String,
}

/// The outcome of one `write:maxLength:` call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteResult {
    /// The documented return value: bytes written, `0` at capacity, `-1` on
    /// error.
    pub value: i64,
    /// Bytes the caller must place in the destination, in order. For a buffer
    /// sink these go at `base + value_before_this_write`.
    pub bytes: Vec<u8>,
    /// Where in the sink this write landed, so the caller can place the bytes.
    pub offset: u64,
}

impl WriteResult {
    fn error() -> Self {
        Self {
            value: -1,
            bytes: Vec::new(),
            offset: 0,
        }
    }

    fn nothing(offset: u64) -> Self {
        Self {
            value: 0,
            bytes: Vec::new(),
            offset,
        }
    }
}

#[derive(Debug, Clone)]
struct Stream {
    sink: Sink,
    /// Bytes accepted so far. For a file stream opened for append this starts
    /// with the file's existing content, which is why offset and length agree.
    bytes: Vec<u8>,
    status: u32,
    error: Option<StreamError>,
    properties: Vec<(String, u64)>,
    delegate: u64,
    schedule_requested: bool,
}

impl Stream {
    fn new(sink: Sink) -> Self {
        Self {
            sink,
            bytes: Vec::new(),
            status: STATUS_NOT_OPEN,
            error: None,
            properties: Vec::new(),
            delegate: 0,
            schedule_requested: false,
        }
    }

    /// Capacity left before the sink is full. `None` means unbounded.
    fn remaining(&self) -> Option<usize> {
        match &self.sink {
            Sink::Memory | Sink::File { .. } => None,
            Sink::Buffer { capacity, .. } => Some(capacity.saturating_sub(self.bytes.len())),
        }
    }

    /// Can a write make progress right now?
    fn writable(&self) -> bool {
        match self.status {
            STATUS_OPEN | STATUS_WRITING => match self.remaining() {
                Some(0) => false,
                _ => true,
            },
            _ => false,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct OutputStreams {
    entries: Vec<(u64, Stream)>,
    missing: MissingTally,
}

impl OutputStreams {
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

    /// Register a stream. Refuses a duplicate object id and a full table.
    pub fn create(&mut self, object: u64, sink: Sink) -> bool {
        if self.entries.len() >= MAX_STREAMS || self.get(object).is_some() {
            return false;
        }
        if matches!(&sink, Sink::Buffer { capacity, .. } if *capacity > MAX_SINK_BYTES) {
            return false;
        }
        self.entries.push((object, Stream::new(sink)));
        true
    }

    /// `open`. `existing` is what the caller read from a file for an append
    /// stream; it becomes the prefix the new bytes follow, so the reported
    /// offset is the real file offset. For a truncating file stream the caller
    /// passes `None` and the file is replaced on `close`.
    ///
    /// Opening a closed stream leaves it closed: Apple documents `close` as
    /// terminal, and reopening would resurrect a stream the guest discarded.
    pub fn open(&mut self, object: u64, existing: Option<Vec<u8>>) -> bool {
        let Some(stream) = self.slot(object) else {
            return false;
        };
        if stream.status != STATUS_NOT_OPEN {
            return true;
        }
        match stream.sink.clone() {
            Sink::Memory => {}
            Sink::File { append, .. } => {
                if append {
                    match existing {
                        Some(bytes) if bytes.len() <= MAX_SINK_BYTES => stream.bytes = bytes,
                        Some(_) => {
                            stream.status = STATUS_ERROR;
                            stream.error = Some(StreamError {
                                code: FILE_WRITE_CODE,
                                description: "existing file is larger than the stream limit"
                                    .to_owned(),
                            });
                            return true;
                        }
                        None => {}
                    }
                }
            }
            Sink::Buffer { .. } => {}
        }
        stream.status = STATUS_OPEN;
        if stream.remaining() == Some(0) {
            // A zero-capacity buffer is already at its documented end.
            stream.status = STATUS_AT_END;
        }
        true
    }

    /// `close`. A file stream hands back the content to persist; other sinks
    /// return `None`. Closing is terminal and keeps the bytes for
    /// `data_written`, because a memory stream's written data is still readable
    /// through `NSStreamDataWrittenToMemoryStreamKey` after close.
    pub fn close(&mut self, object: u64) -> Option<FileWrite> {
        let stream = self.slot(object)?;
        if stream.status == STATUS_CLOSED {
            return None;
        }
        stream.status = STATUS_CLOSED;
        match stream.sink.clone() {
            Sink::File { path, append } => Some(FileWrite {
                path,
                bytes: stream.bytes.clone(),
                append,
            }),
            _ => None,
        }
    }

    /// `write:maxLength:`. Returns the documented value plus the bytes the
    /// caller must copy into the destination.
    ///
    /// Documented returns: bytes written when positive, `0` when a fixed-length
    /// stream is at capacity, `-1` on error. A short write (request larger than
    /// `MAX_WRITE`, or larger than the space left in a buffer) is a positive
    /// short count, not an error, and the caller retries with the rest.
    pub fn write(&mut self, object: u64, data: &[u8]) -> WriteResult {
        let Some(stream) = self.slot(object) else {
            return WriteResult::error();
        };
        let offset = stream.bytes.len() as u64;
        // Documented: stream status "there is no more data to read, or no more
        // data can be written to the stream" — a write at the end of a
        // fixed-length stream reports 0, it is not an error.
        if stream.status == STATUS_AT_END {
            return WriteResult::nothing(offset);
        }
        if !matches!(stream.status, STATUS_OPEN | STATUS_WRITING) {
            stream.error = Some(StreamError {
                code: 0,
                description: "write on a stream that is not open".to_owned(),
            });
            return WriteResult::error();
        }
        if stream.remaining() == Some(0) {
            stream.status = STATUS_AT_END;
            return WriteResult::nothing(offset);
        }
        let room = stream.remaining().unwrap_or(usize::MAX);
        let take = data.len().min(MAX_WRITE).min(room);
        if take == 0 {
            return WriteResult::nothing(offset);
        }
        if stream.bytes.len().saturating_add(take) > MAX_SINK_BYTES {
            stream.status = STATUS_ERROR;
            stream.error = Some(StreamError {
                code: FILE_WRITE_CODE,
                description: "output stream exceeded the sink limit".to_owned(),
            });
            return WriteResult::error();
        }
        let bytes = data[..take].to_vec();
        stream.bytes.extend_from_slice(&bytes);
        if stream.remaining() == Some(0) {
            // Documented: at capacity a fixed-length stream is at its end.
            stream.status = STATUS_AT_END;
        }
        WriteResult {
            value: take as i64,
            bytes,
            offset,
        }
    }

    /// `hasSpaceAvailable`: true when the receiver can be written to, which
    /// includes the case where a write must be attempted to find out.
    pub fn has_space_available(&self, object: u64) -> bool {
        self.get(object).is_some_and(Stream::writable)
    }

    pub fn status(&self, object: u64) -> Option<u32> {
        self.get(object).map(|stream| stream.status)
    }

    pub fn error(&self, object: u64) -> Option<&StreamError> {
        self.get(object)?.error.as_ref()
    }

    /// Bytes written so far, which is also the current absolute offset that
    /// `NSStreamFileCurrentOffsetKey` reports for a file stream.
    pub fn offset(&self, object: u64) -> Option<u64> {
        self.get(object).map(|stream| stream.bytes.len() as u64)
    }

    /// `NSStreamDataWrittenToMemoryStreamKey`: the bytes a memory stream has
    /// written. `None` for a sink that is not memory, where the key is not
    /// applicable, so the caller answers nil instead of inventing data.
    pub fn data_written(&self, object: u64) -> Option<&[u8]> {
        let stream = self.get(object)?;
        match stream.sink {
            Sink::Memory => Some(&stream.bytes),
            _ => None,
        }
    }

    pub fn sink_kind(&self, object: u64) -> Option<&'static str> {
        self.get(object).map(|stream| stream.sink.kind())
    }

    /// The sink itself, for the caller that has to resolve a file path at
    /// `open` or place bytes into a guest buffer.
    pub fn sink(&self, object: u64) -> Option<&Sink> {
        self.get(object).map(|stream| &stream.sink)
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
            "[wineglass:nsoutputstream] missing-API rank #{}/{} [sel] NSOutputStream {selector} impact={score} calls={calls} main={main_calls} first_site=0x{first_site:x}",
            rank + 1,
            ranked.len(),
        ))
    }

    pub fn distinct(&self) -> usize {
        self.entries.len()
    }
}

// ------------------------------------------------------------ guest glue

#[cfg(not(wg_standalone_core))]
pub(crate) use guest::{class_message, instance_message, register_class};

#[cfg(not(wg_standalone_core))]
mod guest {
    use super::{OutputStreams, Sink, MAX_SINK_BYTES, STATUS_ERROR};
    use crate::nsdata_storage;
    use crate::{FrameworkState, GuestMemory, StubOutcome};
    use wineglass_objc::ObjcRuntime;
    use wineglass_runtime::stubs::StubArgs;

    const CLASS: &str = "NSOutputStream";

    /// Property keys the documented API defines for streams.
    const DATA_WRITTEN_KEY: &str = "NSStreamDataWrittenToMemoryStreamKey";
    const FILE_OFFSET_KEY: &str = "NSStreamFileCurrentOffsetKey";

    /// Selectors this module answers. Anything else falls through so the shared
    /// import log can account for it.
    const SELECTORS: &[&str] = &[
        "open",
        "close",
        "write:maxLength:",
        "hasSpaceAvailable",
        "streamStatus",
        "streamError",
        "propertyForKey:",
        "setProperty:forKey:",
        "delegate",
        "setDelegate:",
        "scheduleInRunLoop:forMode:",
        "removeFromRunLoop:forMode:",
        "initToMemory",
        "initToFileAtPath:append:",
        "initToBuffer:capacity:",
        "initWithURL:append:",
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

    fn is_stream(g: &FrameworkState, object: u64) -> bool {
        g.objc
            .object_class(object)
            .is_some_and(|class| is_stream_class(g, class))
    }

    /// Register a sink on a freshly allocated object. A refusal logs why rather
    /// than returning an object that would silently drop writes.
    fn attach(g: &mut FrameworkState, object: u64, sink: Sink) -> u64 {
        let kind = sink.kind();
        if g.ns_output_streams.create(object, sink) {
            object
        } else {
            eprintln!("[wineglass:nsoutputstream] refused sink kind={kind} reason=limit");
            0
        }
    }

    fn new_object(g: &mut FrameworkState, sink: Sink) -> u64 {
        let object = g.objc.alloc_object(CLASS);
        attach(g, object, sink)
    }

    /// `file:` URLs are the only ones this runtime can write; anything else has
    /// no local destination.
    fn path_from_url(g: &FrameworkState, url: u64) -> Option<String> {
        let text = g.urls.get(&url)?;
        text.strip_prefix("file://").map(str::to_owned)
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
            "outputStreamToMemory" => Some(StubOutcome::Return(new_object(g, Sink::Memory))),
            "outputStreamToFileAtPath:append:" => {
                let path = g.resolve_string_arg(a.args[2], mem);
                let append = a.args[3] != 0;
                Some(StubOutcome::Return(new_object(
                    g,
                    Sink::File { path, append },
                )))
            }
            "outputStreamToBuffer:capacity:" => Some(StubOutcome::Return(new_object(
                g,
                Sink::Buffer {
                    address: a.args[2],
                    capacity: a.args[3] as usize,
                },
            ))),
            "outputStreamWithURL:append:" => {
                let Some(path) = path_from_url(g, a.args[2]) else {
                    return Some(StubOutcome::Return(0));
                };
                let append = a.args[3] != 0;
                Some(StubOutcome::Return(new_object(
                    g,
                    Sink::File { path, append },
                )))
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
        if !is_stream(g, receiver) {
            return None;
        }
        match sel {
            "initToMemory" => Some(StubOutcome::Return(attach(g, receiver, Sink::Memory))),
            "initToFileAtPath:append:" => {
                let path = g.resolve_string_arg(a.args[2], mem);
                let append = a.args[3] != 0;
                Some(StubOutcome::Return(attach(
                    g,
                    receiver,
                    Sink::File { path, append },
                )))
            }
            "initToBuffer:capacity:" => Some(StubOutcome::Return(attach(
                g,
                receiver,
                Sink::Buffer {
                    address: a.args[2],
                    capacity: a.args[3] as usize,
                },
            ))),
            "initWithURL:append:" => {
                let Some(path) = path_from_url(g, a.args[2]) else {
                    return Some(StubOutcome::Return(0));
                };
                let append = a.args[3] != 0;
                Some(StubOutcome::Return(attach(
                    g,
                    receiver,
                    Sink::File { path, append },
                )))
            }
            "open" => {
                // An append stream continues from whatever the file already
                // holds, so the offset and the persisted content stay true. A
                // truncating stream starts empty and replaces the file.
                let existing = match g.ns_output_streams.sink(receiver) {
                    Some(Sink::File { path, append: true }) => {
                        let path = path.clone();
                        g.container
                            .as_ref()
                            .and_then(|container| nsdata_storage::read(container, &path))
                    }
                    _ => None,
                };
                if g.ns_output_streams.open(receiver, existing) {
                    eprintln!(
                        "[wineglass:nsoutputstream] open kind={:?} status={:?}",
                        g.ns_output_streams.sink_kind(receiver),
                        g.ns_output_streams.status(receiver)
                    );
                }
                Some(StubOutcome::Return(0))
            }
            "close" => {
                if let Some(write) = g.ns_output_streams.close(receiver) {
                    let ok = g.container.as_ref().is_some_and(|c| {
                        nsdata_storage::write(c, &write.path, &write.bytes, false)
                    });
                    if !ok {
                        g.ns_output_streams.note_unsupported(
                            "close (file persist failed)",
                            a.on_main_thread,
                            a.call_site,
                        );
                        return Some(StubOutcome::Return(0));
                    }
                    eprintln!(
                        "[wineglass:nsoutputstream] close kind=file bytes={} append={}",
                        write.bytes.len(),
                        write.append
                    );
                }
                Some(StubOutcome::Return(0))
            }
            "write:maxLength:" => {
                let length = a.args[3] as usize;
                let Ok(data) = mem.read_bytes(a.args[2], length) else {
                    g.ns_output_streams.note_unsupported(
                        "write:maxLength: (unmapped buffer)",
                        a.on_main_thread,
                        a.call_site,
                    );
                    return Some(StubOutcome::Return((-1i64) as u64));
                };
                let result = g.ns_output_streams.write(receiver, &data);
                if result.value > 0
                    && g.ns_output_streams.sink_kind(receiver) == Some("buffer")
                    && mem.write_bytes(a.args[2], &result.bytes).is_err()
                {
                    // The guest buffer cannot be written: report the documented
                    // error rather than claiming bytes landed.
                    g.ns_output_streams.note_unsupported(
                        "write:maxLength: (unwritable buffer)",
                        a.on_main_thread,
                        a.call_site,
                    );
                    return Some(StubOutcome::Return((-1i64) as u64));
                }
                Some(StubOutcome::Return(result.value as u64))
            }
            "hasSpaceAvailable" => Some(StubOutcome::Return(u64::from(
                g.ns_output_streams.has_space_available(receiver),
            ))),
            "streamStatus" => Some(StubOutcome::Return(u64::from(
                g.ns_output_streams.status(receiver).unwrap_or(STATUS_ERROR),
            ))),
            "streamError" => {
                let error = g.ns_output_streams.error(receiver).cloned()?;
                let object = g.objc.alloc_object("NSError");
                g.errors.insert(object, (error.code, error.description));
                Some(StubOutcome::Return(object))
            }
            "propertyForKey:" => {
                let key = g.resolve_string_arg(a.args[2], mem);
                match key.as_str() {
                    FILE_OFFSET_KEY => {
                        let offset = g.ns_output_streams.offset(receiver)?;
                        let object = g.objc.alloc_object("NSNumber");
                        g.decimals.insert(object, offset.to_string());
                        Some(StubOutcome::Return(object))
                    }
                    DATA_WRITTEN_KEY => {
                        let bytes = g.ns_output_streams.data_written(receiver)?.to_vec();
                        if bytes.len() > MAX_SINK_BYTES {
                            return Some(StubOutcome::Return(0));
                        }
                        let object = g.objc.alloc_object("NSData");
                        g.data_blobs.insert(object, bytes);
                        Some(StubOutcome::Return(object))
                    }
                    _ => Some(StubOutcome::Return(
                        g.ns_output_streams.property(receiver, &key).unwrap_or(0),
                    )),
                }
            }
            "setProperty:forKey:" => {
                let key = g.resolve_string_arg(a.args[3], mem);
                g.ns_output_streams.set_property(receiver, &key, a.args[2]);
                Some(StubOutcome::Return(0))
            }
            "delegate" => Some(StubOutcome::Return(
                g.ns_output_streams.delegate(receiver).unwrap_or(0),
            )),
            "setDelegate:" => {
                g.ns_output_streams.set_delegate(receiver, a.args[2]);
                Some(StubOutcome::Return(0))
            }
            "scheduleInRunLoop:forMode:" | "removeFromRunLoop:forMode:" => {
                if sel == "scheduleInRunLoop:forMode:" {
                    g.ns_output_streams.request_schedule(receiver);
                }
                if let Some(line) =
                    g.ns_output_streams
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
    pub(super) fn stream_count(streams: &OutputStreams) -> usize {
        streams.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn memory_stream() -> (OutputStreams, u64) {
        let mut streams = OutputStreams::new();
        let object = 0x2000;
        assert!(streams.create(object, Sink::Memory));
        (streams, object)
    }

    fn open_memory() -> (OutputStreams, u64) {
        let (mut streams, object) = memory_stream();
        assert!(streams.open(object, None));
        (streams, object)
    }

    fn buffer_stream(capacity: usize) -> (OutputStreams, u64) {
        let mut streams = OutputStreams::new();
        let object = 0x3000;
        assert!(streams.create(
            object,
            Sink::Buffer {
                address: 0x4000,
                capacity,
            }
        ));
        assert!(streams.open(object, None));
        (streams, object)
    }

    #[test]
    fn new_stream_is_not_open_and_write_before_open_fails() {
        let (mut streams, object) = memory_stream();
        assert_eq!(streams.status(object), Some(STATUS_NOT_OPEN));
        assert!(!streams.has_space_available(object));
        let result = streams.write(object, b"abc");
        assert_eq!(result.value, -1);
        assert!(result.bytes.is_empty());
        // The reason is kept for streamError.
        assert!(streams.error(object).is_some());
        assert_eq!(streams.offset(object), Some(0));
    }

    #[test]
    fn open_then_write_appends_in_order() {
        let (mut streams, object) = open_memory();
        assert_eq!(streams.status(object), Some(STATUS_OPEN));
        assert!(streams.has_space_available(object));

        let first = streams.write(object, b"hello");
        assert_eq!(first.value, 5);
        assert_eq!(first.bytes, b"hello");
        assert_eq!(first.offset, 0);

        let second = streams.write(object, b" world");
        assert_eq!(second.value, 6);
        assert_eq!(second.offset, 5);

        assert_eq!(streams.data_written(object), Some(&b"hello world"[..]));
        assert_eq!(streams.offset(object), Some(11));
        assert_eq!(streams.status(object), Some(STATUS_OPEN));
    }

    #[test]
    fn zero_length_write_returns_zero_and_stays_open() {
        let (mut streams, object) = open_memory();
        let result = streams.write(object, b"");
        assert_eq!(result.value, 0);
        assert_eq!(streams.status(object), Some(STATUS_OPEN));
        assert_eq!(streams.offset(object), Some(0));
    }

    #[test]
    fn buffer_stream_reaches_capacity_then_reports_at_end() {
        // Documented: when the bytes written reach capacity, streamStatus
        // returns NSStreamStatusAtEnd.
        let (mut streams, object) = buffer_stream(4);
        let first = streams.write(object, b"abcd");
        assert_eq!(first.value, 4);
        assert_eq!(first.bytes, b"abcd");
        assert_eq!(streams.status(object), Some(STATUS_AT_END));
        assert!(!streams.has_space_available(object));

        // Further writes report the documented 0 at capacity, not an error.
        let again = streams.write(object, b"more");
        assert_eq!(again.value, 0);
        assert!(again.bytes.is_empty());
        assert!(streams.error(object).is_none());
    }

    #[test]
    fn buffer_stream_short_writes_when_request_exceeds_space() {
        let (mut streams, object) = buffer_stream(6);
        let first = streams.write(object, b"abcdefgh");
        assert_eq!(first.value, 6);
        assert_eq!(first.bytes, b"abcdef");
        assert_eq!(streams.status(object), Some(STATUS_AT_END));
    }

    #[test]
    fn write_after_close_fails_with_error() {
        let (mut streams, object) = open_memory();
        assert!(streams.close(object).is_none());
        assert_eq!(streams.status(object), Some(STATUS_CLOSED));
        assert!(!streams.has_space_available(object));
        let result = streams.write(object, b"x");
        assert_eq!(result.value, -1);
        assert!(streams.error(object).is_some());
        // A closed stream still reports its properties, per Apple's subclassing
        // note, and keeps the data a memory stream already wrote.
        assert_eq!(streams.data_written(object), Some(&b""[..]));
    }

    #[test]
    fn close_is_terminal_and_open_does_not_reopen() {
        let (mut streams, object) = open_memory();
        streams.write(object, b"bye");
        streams.close(object);
        assert!(streams.open(object, None));
        assert_eq!(streams.status(object), Some(STATUS_CLOSED));
        assert_eq!(streams.data_written(object), Some(&b"bye"[..]));
    }

    #[test]
    fn file_stream_appends_after_existing_bytes_and_returns_content() {
        let mut streams = OutputStreams::new();
        let object = 0x5000;
        assert!(streams.create(
            object,
            Sink::File {
                path: "Documents/log.txt".to_owned(),
                append: true,
            }
        ));
        assert!(streams.open(object, Some(b"head;".to_vec())));
        // The offset is the real file offset: an append continues past it.
        assert_eq!(streams.offset(object), Some(5));
        let result = streams.write(object, b"tail");
        assert_eq!(result.value, 4);
        assert_eq!(result.offset, 5);
        let write = streams.close(object).expect("file content on close");
        assert_eq!(write.path, "Documents/log.txt");
        assert_eq!(write.bytes, b"head;tail");
        assert!(write.append);
    }

    #[test]
    fn truncating_file_stream_starts_empty() {
        let mut streams = OutputStreams::new();
        let object = 0x5001;
        assert!(streams.create(
            object,
            Sink::File {
                path: "Documents/new.txt".to_owned(),
                append: false,
            }
        ));
        assert!(streams.open(object, None));
        assert_eq!(streams.offset(object), Some(0));
        streams.write(object, b"fresh");
        let write = streams.close(object).expect("content");
        assert_eq!(write.bytes, b"fresh");
        assert!(!write.append);
    }

    #[test]
    fn memory_has_data_written_but_file_and_buffer_do_not() {
        let (streams, memory) = open_memory();
        assert_eq!(streams.data_written(memory), Some(&b""[..]));

        let mut streams = OutputStreams::new();
        let file = 0x6000;
        streams.create(
            file,
            Sink::File {
                path: "Documents/x".to_owned(),
                append: false,
            },
        );
        assert_eq!(streams.data_written(file), None);

        let buffer = 0x6001;
        streams.create(
            buffer,
            Sink::Buffer {
                address: 0,
                capacity: 8,
            },
        );
        assert_eq!(streams.data_written(buffer), None);
    }

    #[test]
    fn properties_and_delegate_round_trip() {
        let (mut streams, object) = memory_stream();
        assert!(streams.set_property(object, "custom", 0x11));
        assert_eq!(streams.property(object, "custom"), Some(0x11));
        assert!(streams.set_property(object, "custom", 0x22));
        assert_eq!(streams.property(object, "custom"), Some(0x22));
        assert_eq!(streams.property(object, "absent"), None);

        assert!(streams.set_delegate(object, 0x99));
        assert_eq!(streams.delegate(object), Some(0x99));
    }

    #[test]
    fn oversized_and_duplicate_sinks_are_refused() {
        let mut streams = OutputStreams::new();
        assert!(streams.create(1, Sink::Memory));
        assert!(!streams.create(1, Sink::Memory), "duplicate object refused");
        assert!(
            !streams.create(
                2,
                Sink::Buffer {
                    address: 0,
                    capacity: MAX_SINK_BYTES + 1,
                }
            ),
            "buffer beyond the sink limit refused"
        );
        for object in 3..(MAX_STREAMS as u64 + 8) {
            if streams.len() >= MAX_STREAMS {
                break;
            }
            streams.create(object, Sink::Memory);
        }
        assert_eq!(streams.len(), MAX_STREAMS);
        assert!(!streams.create(9999, Sink::Memory), "table cap refused");
    }

    #[test]
    fn zero_capacity_buffer_is_at_end_when_opened() {
        let (mut streams, object) = buffer_stream(0);
        assert_eq!(streams.status(object), Some(STATUS_AT_END));
        assert!(!streams.has_space_available(object));
        assert_eq!(streams.write(object, b"x").value, 0);
    }

    #[test]
    fn write_larger_than_the_per_call_cap_is_a_short_write() {
        let (mut streams, object) = open_memory();
        let data = vec![0u8; MAX_WRITE + 1024];
        let result = streams.write(object, &data);
        assert_eq!(result.value as usize, MAX_WRITE);
        assert_eq!(result.bytes.len(), MAX_WRITE);
        assert_eq!(streams.status(object), Some(STATUS_OPEN));
        // The caller retries with the remainder, which is what a short write
        // means and what the documented behaviour expects.
        let rest = streams.write(object, &data[MAX_WRITE..]);
        assert_eq!(rest.value, 1024);
        assert_eq!(streams.offset(object), Some((MAX_WRITE + 1024) as u64));
    }

    #[test]
    fn schedule_request_is_remembered_and_unsupported_paths_are_ranked() {
        let (mut streams, object) = memory_stream();
        assert!(streams.request_schedule(object));
        assert!(streams.schedule_requested(object));

        let line = streams
            .note_unsupported("scheduleInRunLoop:forMode:", true, 0x4000)
            .expect("first hit logs");
        assert!(line.contains("[wineglass:nsoutputstream]"), "{line}");
        assert!(
            line.contains("NSOutputStream scheduleInRunLoop:forMode:"),
            "{line}"
        );
        assert!(line.contains("rank #1/1"), "{line}");
        assert!(line.contains("first_site=0x4000"), "{line}");
        assert_eq!(
            streams.note_unsupported("scheduleInRunLoop:forMode:", true, 0x4000),
            None,
            "repeat hits only tally"
        );
        let second = streams
            .note_unsupported("removeFromRunLoop:forMode:", false, 0x4001)
            .expect("first hit logs");
        assert!(second.contains("rank #2/2"), "{second}");
        assert_eq!(streams.missing_distinct(), 2);
    }
}
