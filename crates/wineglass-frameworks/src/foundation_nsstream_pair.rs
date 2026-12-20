//! Bound NSStream pairs with documented Foundation semantics.
//!
//! The API modelled here is `+[NSStream getBoundStreamsWithBufferSize:inputStream:outputStream:]`
//! (iOS 8+). Apple's contract, in plain terms: the call hands back, by
//! reference, one `NSInputStream` and one `NSOutputStream` that are wired
//! together in memory. Bytes written to the output stream become readable from
//! the input stream, `bufferSize` is the maximum number of bytes that may sit
//! in the pipe at once, and the pair needs no network, file or run loop to move
//! data. That is what makes it usable by a real game on a thread it controls:
//! write, then read back, with no delegate round trip required.
//!
//! Semantics implemented (each covered by tests below):
//! * Creation: both streams start in `NSStreamStatusNotOpen` (0). A pair is
//!   addressed by the two stream object ids the host allocated.
//! * `open` moves the stream to `NSStreamStatusOpen` (2). Opening an already
//!   open stream changes nothing.
//! * `-write:maxLength:` returns the number of bytes actually accepted. A pipe
//!   with only part of the requested room accepts only that part, and a full
//!   pipe accepts 0 bytes — it never blocks and never claims to have taken
//!   bytes it discarded. Writing to a stream that is not open, or that has been
//!   closed, is an error: -1, status `NSStreamStatusError` (7), and a stored
//!   error description.
//! * `-read:maxLength:` returns the bytes copied out, 0 when the pipe is empty
//!   and still open, and -1 (same error transition) when the stream is not
//!   open. Reading an empty pipe after the writing side closed reports 0 and
//!   moves the reader to `NSStreamStatusAtEnd` (5): no more data can arrive.
//! * `hasSpaceAvailable` / `hasBytesAvailable` answer from the pipe itself, so
//!   they stay consistent with what `write`/`read` will actually do.
//! * Closing the output keeps already-buffered bytes readable; they are not
//!   thrown away. Closing the input discards the unread bytes, because nothing
//!   can ever read them again.
//!
//! Bounded on purpose: `bufferSize` is clamped to [`MAX_BUFFER_SIZE`] so a guest
//! cannot ask the host for an unbounded allocation; the requested value is not
//! silently reported back as if it had been honoured.
//!
//! What this module deliberately does not do: deliver delegate callbacks or run
//! loop scheduling. There is no run loop here to deliver them, so
//! `scheduleInRunLoop:forMode:` and the host-pair constructor
//! `getStreamsToHostWithName:port:inputStream:outputStream:` record a ranked
//! missing-API line instead of pretending to work.
#![allow(dead_code)]

/// `NSStreamStatusNotOpen`.
pub const STATUS_NOT_OPEN: u32 = 0;
/// `NSStreamStatusOpen`.
pub const STATUS_OPEN: u32 = 2;
/// `NSStreamStatusAtEnd`.
pub const STATUS_AT_END: u32 = 5;
/// `NSStreamStatusClosed`.
pub const STATUS_CLOSED: u32 = 6;
/// `NSStreamStatusError`.
pub const STATUS_ERROR: u32 = 7;

/// Hard ceiling on one pipe buffer (1 MiB). The documented `bufferSize` is
/// honoured up to this point; larger requests are clamped and the clamp is
/// visible through [`Pairs::capacity`].
pub const MAX_BUFFER_SIZE: usize = 1024 * 1024;

/// How often a repeated hit on the same unsupported symbol re-logs.
const MISSING_RELOG_EVERY: u64 = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Input,
    Output,
}

impl Kind {
    fn other(self) -> Kind {
        match self {
            Kind::Input => Kind::Output,
            Kind::Output => Kind::Input,
        }
    }
}

#[derive(Debug, Clone)]
struct Pipe {
    capacity: usize,
    /// Bytes waiting to be read, oldest first.
    buffered: std::collections::VecDeque<u8>,
    /// Set once the writing side closed: no more bytes may be appended.
    writer_closed: bool,
    /// Set once the reading side closed: nothing can consume bytes again.
    reader_closed: bool,
    /// True when the requested size had to be clamped to [`MAX_BUFFER_SIZE`].
    clamped: bool,
}

#[derive(Debug, Clone)]
struct Stream {
    pipe: u64,
    kind: Kind,
    status: u32,
    error: Option<&'static str>,
    delegate: u64,
    /// Run loop / mode pairs the guest scheduled, kept so `removeFromRunLoop:`
    /// can be answered truthfully even though no callbacks are delivered.
    scheduled: Vec<(u64, u64)>,
}

/// One bound pair: an input stream object and an output stream object sharing a
/// single buffer.
#[derive(Debug, Clone, Default)]
pub struct Pairs {
    next_pipe: u64,
    pipes: std::collections::HashMap<u64, Pipe>,
    streams: std::collections::HashMap<u64, Stream>,
    missing: std::collections::HashMap<String, u64>,
}

impl Pairs {
    pub fn new() -> Self {
        Self::default()
    }

    /// Build a bound pair behind the two guest objects `input` and `output`.
    /// Returns false (and creates nothing) if either id is already attached to a
    /// stream, so a caller can never silently repoint a live stream.
    pub fn create_bound_pair(&mut self, input: u64, output: u64, buffer_size: u64) -> bool {
        if input == 0
            || output == 0
            || input == output
            || self.streams.contains_key(&input)
            || self.streams.contains_key(&output)
        {
            return false;
        }
        let requested = usize::try_from(buffer_size).unwrap_or(usize::MAX);
        let clamped = requested > MAX_BUFFER_SIZE;
        let capacity = if requested == 0 {
            // A zero-length buffer is not a useful pipe; one byte keeps the
            // pair mechanically consistent while staying as small as possible.
            1
        } else {
            requested.min(MAX_BUFFER_SIZE)
        };
        let pipe = self.next_pipe;
        self.next_pipe += 1;
        self.pipes.insert(
            pipe,
            Pipe {
                capacity,
                buffered: std::collections::VecDeque::new(),
                writer_closed: false,
                reader_closed: false,
                clamped,
            },
        );
        for (obj, kind) in [(input, Kind::Input), (output, Kind::Output)] {
            self.streams.insert(
                obj,
                Stream {
                    pipe,
                    kind,
                    status: STATUS_NOT_OPEN,
                    error: None,
                    delegate: 0,
                    scheduled: Vec::new(),
                },
            );
        }
        true
    }

    /// Capacity actually granted to the pipe behind `stream`.
    pub fn capacity(&self, stream: u64) -> Option<usize> {
        self.pipe_of(stream).map(|pipe| pipe.capacity)
    }

    /// Whether the guest's requested size had to be clamped.
    pub fn was_clamped(&self, stream: u64) -> bool {
        self.pipe_of(stream).is_some_and(|pipe| pipe.clamped)
    }

    pub fn status(&self, stream: u64) -> Option<u32> {
        self.streams.get(&stream).map(|s| s.status)
    }

    pub fn error(&self, stream: u64) -> Option<&'static str> {
        self.streams.get(&stream).and_then(|s| s.error)
    }

    pub fn kind(&self, stream: u64) -> Option<Kind> {
        self.streams.get(&stream).map(|s| s.kind)
    }

    /// The stream bound to `stream` in the same pair.
    pub fn peer(&self, stream: u64) -> Option<u64> {
        let pipe = self.streams.get(&stream)?.pipe;
        let kind = self.streams.get(&stream)?.kind;
        self.streams
            .iter()
            .find(|(id, s)| **id != stream && s.pipe == pipe && s.kind == kind.other())
            .map(|(id, _)| *id)
    }

    pub fn open(&mut self, stream: u64) -> bool {
        let Some(s) = self.streams.get_mut(&stream) else {
            return false;
        };
        if s.status == STATUS_CLOSED {
            // A closed stream cannot be revived; reopening would silently
            // resurrect a half-dead pair.
            return false;
        }
        s.status = STATUS_OPEN;
        s.error = None;
        true
    }

    pub fn close(&mut self, stream: u64) -> bool {
        let Some(s) = self.streams.get_mut(&stream) else {
            return false;
        };
        let kind = s.kind;
        s.status = STATUS_CLOSED;
        s.scheduled.clear();
        let pipe_id = s.pipe;
        let Some(pipe) = self.pipes.get_mut(&pipe_id) else {
            return false;
        };
        match kind {
            Kind::Output => pipe.writer_closed = true,
            Kind::Input => {
                pipe.reader_closed = true;
                // Nothing can consume these bytes any more.
                pipe.buffered.clear();
            }
        }
        true
    }

    pub fn has_space_available(&self, stream: u64) -> bool {
        let Some(s) = self.streams.get(&stream) else {
            return false;
        };
        if s.kind != Kind::Output || s.status != STATUS_OPEN {
            return false;
        }
        self.pipe_of(stream)
            .is_some_and(|pipe| !pipe.writer_closed && pipe.buffered.len() < pipe.capacity)
    }

    pub fn has_bytes_available(&self, stream: u64) -> bool {
        let Some(s) = self.streams.get(&stream) else {
            return false;
        };
        if s.kind != Kind::Input || s.status != STATUS_OPEN {
            return false;
        }
        self.pipe_of(stream)
            .is_some_and(|pipe| !pipe.buffered.is_empty())
    }

    /// Bytes waiting to be read behind `stream`.
    pub fn buffered(&self, stream: u64) -> Option<usize> {
        self.pipe_of(stream).map(|pipe| pipe.buffered.len())
    }

    /// `-write:maxLength:`. Returns the bytes accepted, or -1 on error.
    pub fn write(&mut self, stream: u64, data: &[u8]) -> i64 {
        let Some(s) = self.streams.get(&stream) else {
            return -1;
        };
        if s.kind != Kind::Output {
            return -1;
        }
        if s.status != STATUS_OPEN {
            let reason = if s.status == STATUS_CLOSED {
                "write to a closed output stream"
            } else {
                "write to a stream that is not open"
            };
            self.fail(stream, reason);
            return -1;
        }
        let pipe_id = s.pipe;
        let Some(pipe) = self.pipes.get_mut(&pipe_id) else {
            return -1;
        };
        if pipe.writer_closed || pipe.reader_closed {
            let reason = if pipe.writer_closed {
                "write to a closed output stream"
            } else {
                "write to a pair whose reader closed"
            };
            self.fail(stream, reason);
            return -1;
        }
        let room = pipe.capacity.saturating_sub(pipe.buffered.len());
        let take = room.min(data.len());
        pipe.buffered.extend(data[..take].iter().copied());
        take as i64
    }

    /// `-read:maxLength:`. Returns the bytes copied out, 0 at the current end,
    /// or -1 on error.
    pub fn read(&mut self, stream: u64, out: &mut [u8]) -> i64 {
        let Some(s) = self.streams.get(&stream) else {
            return -1;
        };
        if s.kind != Kind::Input {
            return -1;
        }
        // End of stream is still a readable state: every further read keeps
        // reporting 0 bytes rather than turning into an error.
        if s.status != STATUS_OPEN && s.status != STATUS_AT_END {
            self.fail(stream, "read from a stream that is not open");
            return -1;
        }
        let pipe_id = s.pipe;
        let Some(pipe) = self.pipes.get_mut(&pipe_id) else {
            return -1;
        };
        if pipe.buffered.is_empty() {
            if pipe.writer_closed {
                // Drained and the writer is gone: this is the documented end of
                // stream, reported as 0 bytes with NSStreamStatusAtEnd.
                if let Some(s) = self.streams.get_mut(&stream) {
                    s.status = STATUS_AT_END;
                }
            }
            return 0;
        }
        let take = out.len().min(pipe.buffered.len());
        for slot in out.iter_mut().take(take) {
            *slot = pipe.buffered.pop_front().unwrap_or(0);
        }
        if pipe.buffered.is_empty() && pipe.writer_closed {
            if let Some(s) = self.streams.get_mut(&stream) {
                s.status = STATUS_AT_END;
            }
        }
        take as i64
    }

    pub fn delegate(&self, stream: u64) -> Option<u64> {
        self.streams.get(&stream).map(|s| s.delegate)
    }

    pub fn set_delegate(&mut self, stream: u64, delegate: u64) -> bool {
        let Some(s) = self.streams.get_mut(&stream) else {
            return false;
        };
        s.delegate = delegate;
        true
    }

    /// Record `scheduleInRunLoop:forMode:`. The schedule is remembered so a
    /// later `removeFromRunLoop:forMode:` is answered truthfully, but no
    /// callbacks are delivered and the missing-API line says so.
    pub fn schedule(&mut self, stream: u64, run_loop: u64, mode: u64) -> Option<String> {
        if let Some(s) = self.streams.get_mut(&stream) {
            if !s.scheduled.contains(&(run_loop, mode)) {
                s.scheduled.push((run_loop, mode));
            }
        }
        self.note_missing("-scheduleInRunLoop:forMode: (no delegate delivery)")
    }

    pub fn unschedule(&mut self, stream: u64, run_loop: u64, mode: u64) -> bool {
        let Some(s) = self.streams.get_mut(&stream) else {
            return false;
        };
        s.scheduled.retain(|&entry| entry != (run_loop, mode));
        true
    }

    pub fn is_scheduled(&self, stream: u64, run_loop: u64, mode: u64) -> bool {
        self.streams
            .get(&stream)
            .is_some_and(|s| s.scheduled.contains(&(run_loop, mode)))
    }

    fn fail(&mut self, stream: u64, reason: &'static str) {
        if let Some(s) = self.streams.get_mut(&stream) {
            s.status = STATUS_ERROR;
            s.error = Some(reason);
        }
    }

    fn pipe_of(&self, stream: u64) -> Option<&Pipe> {
        let s = self.streams.get(&stream)?;
        self.pipes.get(&s.pipe)
    }

    /// Record one hit on an entry point this module does not implement.
    /// Returns a log line on the first hit and then every
    /// `MISSING_RELOG_EVERY` hits, ranked by call count so the next
    /// implementation decision is driven by measured demand.
    pub fn note_missing(&mut self, symbol: &str) -> Option<String> {
        let calls = {
            let entry = self.missing.entry(symbol.to_string()).or_insert(0);
            *entry = entry.saturating_add(1);
            *entry
        };
        if calls != 1 && calls % MISSING_RELOG_EVERY != 0 {
            return None;
        }
        let total: u64 = self.missing.values().copied().sum();
        let mut ranked: Vec<(&String, &u64)> = self.missing.iter().collect();
        ranked.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
        let rank = ranked
            .iter()
            .position(|(name, _)| name.as_str() == symbol)
            .map_or(0, |i| i + 1);
        Some(format!(
            "[NSStream:missing] rank={rank}/{} {symbol} calls={calls} impact={calls} total_unsupported_calls={total} default=nil",
            ranked.len()
        ))
    }

    /// Ranked summary of what is still unsupported, for a session-end log.
    pub fn missing_summary(&self, n: usize) -> String {
        let total: u64 = self.missing.values().copied().sum();
        let mut ranked: Vec<(&String, &u64)> = self.missing.iter().collect();
        ranked.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
        let mut out = format!(
            "[NSStream:missing] summary distinct={} calls={total} showing={}",
            ranked.len(),
            n.min(ranked.len())
        );
        for (i, (name, calls)) in ranked.iter().take(n).enumerate() {
            out.push_str(&format!("\n  #{i} {name} calls={calls} impact={calls}"));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const IN: u64 = 0x1000;
    const OUT: u64 = 0x2000;

    fn pair(buffer_size: u64) -> Pairs {
        let mut pairs = Pairs::new();
        assert!(pairs.create_bound_pair(IN, OUT, buffer_size));
        assert!(pairs.open(IN));
        assert!(pairs.open(OUT));
        pairs
    }

    #[test]
    fn creation_binds_two_streams_that_start_not_open() {
        let mut pairs = Pairs::new();
        assert!(pairs.create_bound_pair(IN, OUT, 512));
        assert_eq!(pairs.status(IN), Some(STATUS_NOT_OPEN));
        assert_eq!(pairs.status(OUT), Some(STATUS_NOT_OPEN));
        assert_eq!(pairs.kind(IN), Some(Kind::Input));
        assert_eq!(pairs.kind(OUT), Some(Kind::Output));
        assert_eq!(pairs.peer(IN), Some(OUT));
        assert_eq!(pairs.peer(OUT), Some(IN));
        assert_eq!(pairs.capacity(IN), Some(512));
        assert!(!pairs.was_clamped(IN));
        // Reusing a live object id is refused rather than repointing it.
        assert!(!pairs.create_bound_pair(IN, 0x3000, 512));
        // A hostile buffer request is clamped, not honoured.
        assert!(pairs.create_bound_pair(0x3000, 0x4000, u64::MAX));
        assert_eq!(pairs.capacity(0x3000), Some(MAX_BUFFER_SIZE));
        assert!(pairs.was_clamped(0x3000));
    }

    #[test]
    fn open_and_close_move_status_per_documented_transitions() {
        let mut pairs = Pairs::new();
        assert!(pairs.create_bound_pair(IN, OUT, 64));
        assert!(pairs.open(IN));
        assert_eq!(pairs.status(IN), Some(STATUS_OPEN));
        // Opening twice is harmless.
        assert!(pairs.open(IN));
        assert_eq!(pairs.status(IN), Some(STATUS_OPEN));
        assert!(pairs.close(IN));
        assert_eq!(pairs.status(IN), Some(STATUS_CLOSED));
        // A closed stream is never revived.
        assert!(!pairs.open(IN));
        assert_eq!(pairs.status(IN), Some(STATUS_CLOSED));
    }

    #[test]
    fn write_then_read_round_trips_bytes_exactly() {
        let mut pairs = pair(64);
        assert_eq!(pairs.write(OUT, b"hello"), 5);
        assert_eq!(pairs.buffered(IN), Some(5));
        assert!(pairs.has_bytes_available(IN));
        let mut buf = [0u8; 3];
        assert_eq!(pairs.read(IN, &mut buf), 3);
        assert_eq!(&buf, b"hel");
        let mut rest = [0u8; 8];
        assert_eq!(pairs.read(IN, &mut rest), 2);
        assert_eq!(&rest[..2], b"lo");
        assert!(!pairs.has_bytes_available(IN));
        // Empty but still open: 0 bytes, not an error.
        assert_eq!(pairs.read(IN, &mut rest), 0);
        assert_eq!(pairs.status(IN), Some(STATUS_OPEN));
    }

    #[test]
    fn full_pipe_writes_partially_and_never_lies_about_bytes() {
        let mut pairs = pair(4);
        assert_eq!(pairs.write(OUT, b"abcdef"), 4);
        assert!(!pairs.has_space_available(OUT));
        // Nothing accepted, nothing dropped silently: 0.
        assert_eq!(pairs.write(OUT, b"gh"), 0);
        assert_eq!(pairs.buffered(IN), Some(4));
        let mut buf = [0u8; 4];
        assert_eq!(pairs.read(IN, &mut buf), 4);
        assert_eq!(&buf, b"abcd");
        assert!(pairs.has_space_available(OUT));
        assert_eq!(pairs.write(OUT, b"gh"), 2);
    }

    #[test]
    fn read_before_open_is_an_error_with_status_and_reason() {
        let mut pairs = Pairs::new();
        assert!(pairs.create_bound_pair(IN, OUT, 8));
        let mut buf = [0u8; 4];
        assert_eq!(pairs.read(IN, &mut buf), -1);
        assert_eq!(pairs.status(IN), Some(STATUS_ERROR));
        assert_eq!(pairs.error(IN), Some("read from a stream that is not open"));
        assert_eq!(pairs.write(OUT, b"x"), -1);
        assert_eq!(pairs.error(OUT), Some("write to a stream that is not open"));
        assert!(!pairs.has_bytes_available(IN));
        assert!(!pairs.has_space_available(OUT));
        // The wrong direction on a stream object is refused, not guessed.
        assert_eq!(pairs.write(IN, b"x"), -1);
        assert_eq!(pairs.read(OUT, &mut buf), -1);
    }

    #[test]
    fn closing_the_writer_keeps_buffered_bytes_then_reports_at_end() {
        let mut pairs = pair(16);
        assert_eq!(pairs.write(OUT, b"tail"), 4);
        assert!(pairs.close(OUT));
        let mut buf = [0u8; 8];
        assert_eq!(pairs.read(IN, &mut buf), 4);
        assert_eq!(&buf[..4], b"tail");
        // Drained and no writer left: end of stream.
        assert_eq!(pairs.read(IN, &mut buf), 0);
        assert_eq!(pairs.status(IN), Some(STATUS_AT_END));
        // Writing after close is an error, not a silent drop.
        assert_eq!(pairs.write(OUT, b"more"), -1);
        assert_eq!(pairs.status(OUT), Some(STATUS_ERROR));
        assert_eq!(pairs.error(OUT), Some("write to a closed output stream"));
    }

    #[test]
    fn closing_the_reader_discards_unread_bytes() {
        let mut pairs = pair(16);
        assert_eq!(pairs.write(OUT, b"orphan"), 6);
        assert!(pairs.close(IN));
        assert_eq!(pairs.buffered(IN), Some(0));
        assert_eq!(pairs.write(OUT, b"x"), -1);
        assert_eq!(
            pairs.error(OUT),
            Some("write to a pair whose reader closed")
        );
    }

    #[test]
    fn delegate_and_run_loop_calls_are_recorded_without_faking_callbacks() {
        let mut pairs = pair(8);
        assert_eq!(pairs.delegate(IN), Some(0));
        assert!(pairs.set_delegate(IN, 0xdead));
        assert_eq!(pairs.delegate(IN), Some(0xdead));
        let line = pairs
            .schedule(IN, 0x1, 0x2)
            .expect("first schedule logs the unsupported path");
        assert!(line.contains("scheduleInRunLoop:forMode:"), "{line}");
        assert!(line.contains("rank=1/1"), "{line}");
        assert!(pairs.is_scheduled(IN, 0x1, 0x2));
        assert!(pairs.unschedule(IN, 0x1, 0x2));
        assert!(!pairs.is_scheduled(IN, 0x1, 0x2));
    }

    #[test]
    fn unsupported_host_pair_logs_one_ranked_missing_api_line() {
        let mut pairs = Pairs::new();
        let first = pairs
            .note_missing("+getStreamsToHostWithName:port:inputStream:outputStream:")
            .expect("first hit logs");
        assert!(first.contains("rank=1/1"), "{first}");
        assert!(first.contains("default=nil"), "{first}");
        for _ in 0..10 {
            assert!(pairs
                .note_missing("+getStreamsToHostWithName:port:inputStream:outputStream:")
                .is_none());
        }
        let second = pairs
            .note_missing(
                "+getBoundStreamsWithBufferSize:inputStream:outputStream: delegate delivery",
            )
            .expect("first hit of the second symbol logs");
        assert!(second.contains("rank=2/2"), "{second}");
        let summary = pairs.missing_summary(2);
        assert!(summary.contains("distinct=2"), "{summary}");
        assert!(summary.contains("#0 +getStreamsToHostWithName:port:inputStream:outputStream:"));
    }
}

use super::{FrameworkState, GuestMemory, StubOutcome};
use wineglass_runtime::stubs::StubArgs;

pub(super) fn class_message(
    g: &mut FrameworkState,
    class: &str,
    name: &str,
    a: &StubArgs,
    mem: &mut GuestMemory,
) -> Option<StubOutcome> {
    if class != "NSStream" || name != "getBoundStreamsWithBufferSize:inputStream:outputStream:" {
        return None;
    }
    let input = g.objc.alloc_object("NSInputStream");
    let output = g.objc.alloc_object("NSOutputStream");
    if !g.stream_pairs.create_bound_pair(input, output, a.args[2]) {
        return Some(StubOutcome::Return(0));
    }
    let _ = mem.write_u64(a.args[3], input);
    let _ = mem.write_u64(a.args[4], output);
    eprintln!(
        "[wineglass:nsstream] bound pair input={input:#x} output={output:#x} buffer={}",
        a.args[2]
    );
    Some(StubOutcome::Return(0))
}

pub(super) fn instance_message(
    g: &mut FrameworkState,
    object: u64,
    name: &str,
    a: &StubArgs,
    mem: &mut GuestMemory,
) -> Option<StubOutcome> {
    if g.stream_pairs.status(object).is_none() {
        return None;
    }
    match name {
        "open" => {
            g.stream_pairs.open(object);
            Some(StubOutcome::Return(0))
        }
        "close" => {
            g.stream_pairs.close(object);
            Some(StubOutcome::Return(0))
        }
        "streamStatus" => Some(StubOutcome::Return(
            g.stream_pairs.status(object).unwrap_or(0) as u64,
        )),
        "streamError" => Some(StubOutcome::Return(0)),
        "delegate" => Some(StubOutcome::Return(
            g.stream_pairs.delegate(object).unwrap_or(0),
        )),
        "setDelegate:" => {
            g.stream_pairs.set_delegate(object, a.args[2]);
            Some(StubOutcome::Return(0))
        }
        "scheduleInRunLoop:forMode:" | "removeFromRunLoop:forMode:" => {
            if let Some(line) = g.stream_pairs.note_missing(name) {
                eprintln!("{line}");
            }
            Some(StubOutcome::Return(0))
        }
        "read:maxLength:" => {
            let len = a.args[3] as usize;
            let mut buf = vec![0u8; len];
            let n = g.stream_pairs.read(object, &mut buf);
            if n > 0 {
                let _ = mem.write_bytes(a.args[2], &buf[..n as usize]);
            }
            Some(StubOutcome::Return(n as u64))
        }
        "write:maxLength:" => {
            let len = a.args[3] as usize;
            let data = mem.read_bytes(a.args[2], len).unwrap_or_default();
            let n = g.stream_pairs.write(object, &data);
            Some(StubOutcome::Return(n as u64))
        }
        "hasBytesAvailable" => Some(StubOutcome::Return(u64::from(
            g.stream_pairs.has_bytes_available(object),
        ))),
        "hasSpaceAvailable" => Some(StubOutcome::Return(u64::from(
            g.stream_pairs.has_space_available(object),
        ))),
        _ => None,
    }
}
