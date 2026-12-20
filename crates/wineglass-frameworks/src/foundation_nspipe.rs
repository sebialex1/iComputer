//! `NSPipe`: an in-process byte pipe with its two `NSFileHandle` ends.
//!
//! Documented contract:
//! - `+pipe` (and `-init`) vends a pipe with a reading and a writing end.
//! - `-fileHandleForReading` / `-fileHandleForWriting` return the pipe's ends;
//!   the same end is returned every time.
//! - Writing `NSData` to the writing end makes those bytes readable from the
//!   reading end; reads consume them in order.
//! - `-readDataToEndOfFile` and `-readDataOfLength:` return what is available;
//!   at end of file (buffer drained and the writing end closed) they return an
//!   empty `NSData`.
//! - `-closeFile` closes one end. Writing to a closed writing end raises on iOS;
//!   reading a closed reading end also raises.
//!
//! What this runtime can honour: the whole in-process flow above, which is what
//! a guest app piping bytes between its own threads or tasks actually needs.
//! Two documented behaviours require suspending a guest thread and cannot be
//! performed from a framework stub: `-availableData` with an empty buffer and
//! an open writer (it blocks on iOS), and a writer that would block because the
//! buffer is full. Both are recorded in the ranked missing-API log and answered
//! with the safe empty result instead of hanging the interpreter. The pipe has
//! no host file descriptor, so `-fileDescriptor` is recorded and answers -1.

use super::{FrameworkState, GuestMemory, StubOutcome};
use std::collections::{BTreeMap, VecDeque};
use wineglass_objc::missing::MissingApiLog;
use wineglass_objc::ObjcRuntime;
use wineglass_runtime::stubs::StubArgs;

const PIPE_CLASS: &str = "NSPipe";
const HANDLE_CLASS: &str = "NSFileHandle";

/// Bounded in-memory buffer. A real pipe blocks the writer when its buffer is
/// full; this model records that instead of growing without limit.
const MAX_BUFFER: usize = 16 * 1024 * 1024;

const PIPE_SELECTORS: &[&str] = &["init", "fileHandleForReading", "fileHandleForWriting"];

const HANDLE_SELECTORS: &[&str] = &[
    "writeData:",
    "readDataToEndOfFile",
    "readDataOfLength:",
    "availableData",
    "closeFile",
    "synchronizeFile",
    "fileDescriptor",
];

#[derive(Debug, Clone, Default)]
struct Pipe {
    reader: u64,
    writer: u64,
    buffer: VecDeque<u8>,
    write_closed: bool,
    read_closed: bool,
    /// `writeData:` bytes dropped because the buffer hit its bound.
    overflow_bytes: u64,
}

#[derive(Debug, Clone, Copy)]
struct Endpoint {
    pipe: u64,
    writer: bool,
}

#[derive(Debug, Clone, Default)]
pub(super) struct Pipes {
    pipes: BTreeMap<u64, Pipe>,
    /// `NSFileHandle` objects that belong to a pipe, mapped to their end.
    endpoints: BTreeMap<u64, Endpoint>,
    missing: MissingApiLog,
}

impl Pipes {
    fn record_unsupported(&mut self, class: &str, selector: &str, a: &StubArgs<'_>) {
        let first = self.missing.record_selector(
            Some(class),
            selector,
            false,
            a.on_main_thread,
            a.call_site,
        );
        if !first {
            return;
        }
        let name = format!("{class} {selector}");
        let ranked = self.missing.ranked();
        let Some(index) = ranked.iter().position(|entry| entry.name == name) else {
            return;
        };
        let entry = &ranked[index];
        eprintln!(
            "[wineglass:nspipe] missing-API rank #{} [{}] {} impact={} calls={} main={} ret_unknown={} first_site=0x{:x}",
            index + 1,
            entry.kind.label(),
            entry.name,
            entry.impact(),
            entry.calls,
            entry.main_thread_calls,
            entry.return_unknown_calls,
            entry.first_call_site,
        );
    }

    fn create(&mut self, objc: &mut ObjcRuntime) -> u64 {
        let id = objc.alloc_object(PIPE_CLASS);
        self.pipes.insert(id, Pipe::default());
        id
    }

    /// Return the stable `NSFileHandle` end for `pipe`, creating it on first use.
    fn handle(&mut self, objc: &mut ObjcRuntime, pipe: u64, writer: bool) -> u64 {
        let existing = self
            .pipes
            .get(&pipe)
            .map(|p| if writer { p.writer } else { p.reader });
        if let Some(id) = existing.filter(|id| *id != 0) {
            return id;
        }
        let id = objc.alloc_object(HANDLE_CLASS);
        self.endpoints.insert(id, Endpoint { pipe, writer });
        if let Some(state) = self.pipes.get_mut(&pipe) {
            if writer {
                state.writer = id;
            } else {
                state.reader = id;
            }
        }
        id
    }
}

/// Materialise pipe bytes as a fresh `NSData` object.
fn data(
    objc: &mut ObjcRuntime,
    blobs: &mut std::collections::HashMap<u64, Vec<u8>>,
    bytes: Vec<u8>,
) -> u64 {
    let id = objc.alloc_object("NSData");
    blobs.insert(id, bytes);
    id
}

pub(super) fn register_class(objc: &mut ObjcRuntime) {
    objc.register_class(
        PIPE_CLASS,
        Some("NSObject"),
        PIPE_SELECTORS
            .iter()
            .map(|name| (*name).to_owned())
            .collect(),
    );
    objc.register_class(
        HANDLE_CLASS,
        Some("NSObject"),
        HANDLE_SELECTORS
            .iter()
            .map(|name| (*name).to_owned())
            .collect(),
    );
}

/// Class-side messages: `+[NSPipe pipe]`.
pub(super) fn class_message(
    g: &mut FrameworkState,
    class: &str,
    name: &str,
    _a: &StubArgs<'_>,
) -> Option<StubOutcome> {
    if class != PIPE_CLASS || name != "pipe" {
        return None;
    }
    let id = g.pipes.create(&mut g.objc);
    Some(StubOutcome::Return(id))
}

pub(super) fn instance_message(
    g: &mut FrameworkState,
    object: u64,
    name: &str,
    a: &StubArgs<'_>,
    _mem: &GuestMemory,
) -> Option<StubOutcome> {
    match g.objc.object_class(object) {
        Some(PIPE_CLASS) if PIPE_SELECTORS.contains(&name) => {
            let result = match name {
                "init" => {
                    g.pipes.pipes.entry(object).or_default();
                    object
                }
                "fileHandleForReading" => g.pipes.handle(&mut g.objc, object, false),
                "fileHandleForWriting" => g.pipes.handle(&mut g.objc, object, true),
                _ => unreachable!("selector list and match disagree"),
            };
            Some(StubOutcome::Return(result))
        }
        Some(HANDLE_CLASS) if HANDLE_SELECTORS.contains(&name) => {
            let Some(endpoint) = g.pipes.endpoints.get(&object).copied() else {
                // An NSFileHandle that is not a pipe end is another module's job.
                return None;
            };
            let result = handle_message(g, endpoint, name, a);
            Some(StubOutcome::Return(result))
        }
        _ => None,
    }
}

fn handle_message(g: &mut FrameworkState, endpoint: Endpoint, name: &str, a: &StubArgs<'_>) -> u64 {
    match name {
        "writeData:" => {
            let bytes = g.data_blobs.get(&a.args[2]).cloned();
            let Some(bytes) = bytes else {
                // Foundation raises for a non-NSData argument; we record it.
                g.pipes
                    .record_unsupported(HANDLE_CLASS, "writeData: (non-NSData)", a);
                return 0;
            };
            let Some(pipe) = g.pipes.pipes.get_mut(&endpoint.pipe) else {
                return 0;
            };
            if !endpoint.writer || pipe.write_closed {
                // Writing to a closed writing end raises on iOS.
                g.pipes
                    .record_unsupported(HANDLE_CLASS, "writeData: (write end closed)", a);
                return 0;
            }
            let room = MAX_BUFFER.saturating_sub(pipe.buffer.len());
            if bytes.len() > room {
                pipe.overflow_bytes = pipe
                    .overflow_bytes
                    .saturating_add((bytes.len() - room) as u64);
                pipe.buffer.extend(&bytes[..room]);
                g.pipes
                    .record_unsupported(HANDLE_CLASS, "writeData: (buffer full)", a);
            } else {
                pipe.buffer.extend(bytes);
            }
            0
        }
        "readDataToEndOfFile" => {
            let bytes = take(&mut g.pipes, endpoint, usize::MAX, false);
            data(&mut g.objc, &mut g.data_blobs, bytes)
        }
        "readDataOfLength:" => {
            let length = usize::try_from(a.args[2])
                .unwrap_or(usize::MAX)
                .min(MAX_BUFFER);
            let bytes = take(&mut g.pipes, endpoint, length, false);
            data(&mut g.objc, &mut g.data_blobs, bytes)
        }
        "availableData" => {
            let blocked = g
                .pipes
                .pipes
                .get(&endpoint.pipe)
                .is_some_and(|pipe| pipe.buffer.is_empty() && !pipe.write_closed);
            if blocked {
                // Documented behaviour is to block until data arrives; record it.
                g.pipes
                    .record_unsupported(HANDLE_CLASS, "availableData (would block)", a);
            }
            let bytes = take(&mut g.pipes, endpoint, usize::MAX, true);
            data(&mut g.objc, &mut g.data_blobs, bytes)
        }
        "closeFile" => {
            if let Some(pipe) = g.pipes.pipes.get_mut(&endpoint.pipe) {
                if endpoint.writer {
                    pipe.write_closed = true;
                } else {
                    pipe.read_closed = true;
                }
            }
            0
        }
        "synchronizeFile" => 0,
        "fileDescriptor" => {
            // The pipe is in-process only and has no host descriptor.
            g.pipes
                .record_unsupported(HANDLE_CLASS, "fileDescriptor", a);
            (-1i64) as u64
        }
        _ => unreachable!("selector list and match disagree"),
    }
}

/// Remove up to `limit` buffered bytes. With `peek` the buffer is left intact
/// (`availableData` reports without consuming, matching Foundation's buffered
/// read on a pipe that still has data).
fn take(pipes: &mut Pipes, endpoint: Endpoint, limit: usize, peek: bool) -> Vec<u8> {
    let Some(pipe) = pipes.pipes.get_mut(&endpoint.pipe) else {
        return Vec::new();
    };
    let count = pipe.buffer.len().min(limit);
    if peek {
        return pipe.buffer.iter().take(count).copied().collect();
    }
    pipe.buffer.drain(..count).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use wineglass_runtime::GuestMemory;

    fn args(x2: u64) -> StubArgs<'static> {
        StubArgs {
            name: "objc_msgSend",
            args: [0, 0, x2, 0, 0, 0, 0, 0],
            fp: [0; 8],
            call_site: 0x5000,
            guest_pc: 0x5000,
            on_main_thread: true,
            sp: 0,
            all_regs: [0; 31],
            addr_names: Arc::new(Default::default()),
        }
    }

    fn pipe(g: &mut FrameworkState) -> u64 {
        match class_message(g, PIPE_CLASS, "pipe", &args(0)) {
            Some(StubOutcome::Return(id)) => id,
            other => panic!("+pipe: unexpected {other:?}"),
        }
    }

    fn send(g: &mut FrameworkState, mem: &GuestMemory, object: u64, sel: &str, x2: u64) -> u64 {
        match instance_message(g, object, sel, &args(x2), mem) {
            Some(StubOutcome::Return(value)) => value,
            other => panic!("{sel}: unexpected {other:?}"),
        }
    }

    fn data(g: &mut FrameworkState, bytes: &[u8]) -> u64 {
        let id = g.objc.alloc_object("NSData");
        g.data_blobs.insert(id, bytes.to_vec());
        id
    }

    #[test]
    fn pipe_class_method_vends_distinct_pipes_with_stable_ends() {
        let mut g = FrameworkState::new();
        register_class(&mut g.objc);
        let p1 = pipe(&mut g);
        let p2 = pipe(&mut g);
        assert_ne!(p1, p2);
        let r1 = send(&mut g, &GuestMemory::new(), p1, "fileHandleForReading", 0);
        let w1 = send(&mut g, &GuestMemory::new(), p1, "fileHandleForWriting", 0);
        assert_ne!(r1, w1);
        assert_ne!(r1, 0);
        assert_eq!(g.objc.object_class(r1), Some(HANDLE_CLASS));
        // The same end is returned every time.
        assert_eq!(
            send(&mut g, &GuestMemory::new(), p1, "fileHandleForReading", 0),
            r1
        );
        assert_eq!(
            send(&mut g, &GuestMemory::new(), p1, "fileHandleForWriting", 0),
            w1
        );
        // A second pipe gets its own ends.
        let r2 = send(&mut g, &GuestMemory::new(), p2, "fileHandleForReading", 0);
        assert_ne!(r1, r2);
    }

    #[test]
    fn alloc_init_makes_a_pipe_like_the_class_method() {
        let mut g = FrameworkState::new();
        register_class(&mut g.objc);
        let id = g.objc.alloc_object(PIPE_CLASS);
        assert_eq!(send(&mut g, &GuestMemory::new(), id, "init", 0), id);
        let r = send(&mut g, &GuestMemory::new(), id, "fileHandleForReading", 0);
        let w = send(&mut g, &GuestMemory::new(), id, "fileHandleForWriting", 0);
        assert_ne!(r, 0);
        assert_ne!(w, 0);
        assert_ne!(r, w);
    }

    #[test]
    fn write_then_read_to_end_returns_the_bytes_in_order() {
        let mut g = FrameworkState::new();
        register_class(&mut g.objc);
        let p = pipe(&mut g);
        let mem = GuestMemory::new();
        let w = send(&mut g, &mem, p, "fileHandleForWriting", 0);
        let r = send(&mut g, &mem, p, "fileHandleForReading", 0);
        let payload = data(&mut g, b"first ");
        send(&mut g, &mem, w, "writeData:", payload);
        let payload2 = data(&mut g, b"second");
        send(&mut g, &mem, w, "writeData:", payload2);
        let out = send(&mut g, &mem, r, "readDataToEndOfFile", 0);
        assert_eq!(g.data_blobs[&out], b"first second".to_vec());
        // Drain is complete: a second read is empty (not an error).
        let again = send(&mut g, &mem, r, "readDataToEndOfFile", 0);
        assert!(g.data_blobs[&again].is_empty());
        assert!(
            g.pipes.missing.is_empty(),
            "uncontended flow is fully supported"
        );
    }

    #[test]
    fn read_of_length_takes_at_most_that_many_bytes() {
        let mut g = FrameworkState::new();
        register_class(&mut g.objc);
        let p = pipe(&mut g);
        let mem = GuestMemory::new();
        let w = send(&mut g, &mem, p, "fileHandleForWriting", 0);
        let r = send(&mut g, &mem, p, "fileHandleForReading", 0);
        let payload = data(&mut g, b"abcdef");
        send(&mut g, &mem, w, "writeData:", payload);
        let first = send(&mut g, &mem, r, "readDataOfLength:", 4);
        assert_eq!(g.data_blobs[&first], b"abcd".to_vec());
        let rest = send(&mut g, &mem, r, "readDataOfLength:", 4);
        assert_eq!(g.data_blobs[&rest], b"ef".to_vec());
        let empty = send(&mut g, &mem, r, "readDataOfLength:", 4);
        assert!(g.data_blobs[&empty].is_empty());
    }

    #[test]
    fn available_data_reports_buffered_bytes_and_records_the_blocking_case() {
        let mut g = FrameworkState::new();
        register_class(&mut g.objc);
        let p = pipe(&mut g);
        let mem = GuestMemory::new();
        let w = send(&mut g, &mem, p, "fileHandleForWriting", 0);
        let r = send(&mut g, &mem, p, "fileHandleForReading", 0);
        // Empty and open: documented to block, recorded, answered empty.
        let blocked = send(&mut g, &mem, r, "availableData", 0);
        assert!(g.data_blobs[&blocked].is_empty());
        let summary = g.pipes.missing.summary(4);
        assert!(
            summary.contains("NSFileHandle availableData (would block)"),
            "{summary}"
        );
        let payload = data(&mut g, b"xyz");
        send(&mut g, &mem, w, "writeData:", payload);
        let seen = send(&mut g, &mem, r, "availableData", 0);
        assert_eq!(g.data_blobs[&seen], b"xyz".to_vec());
        // availableData reports without consuming, per Foundation's buffered read.
        let again = send(&mut g, &mem, r, "readDataToEndOfFile", 0);
        assert_eq!(g.data_blobs[&again], b"xyz".to_vec());
    }

    #[test]
    fn closing_the_write_end_makes_reads_report_end_of_file_and_record_late_writes() {
        let mut g = FrameworkState::new();
        register_class(&mut g.objc);
        let p = pipe(&mut g);
        let mem = GuestMemory::new();
        let w = send(&mut g, &mem, p, "fileHandleForWriting", 0);
        let r = send(&mut g, &mem, p, "fileHandleForReading", 0);
        let payload = data(&mut g, b"tail");
        send(&mut g, &mem, w, "writeData:", payload);
        send(&mut g, &mem, w, "closeFile", 0);
        let out = send(&mut g, &mem, r, "readDataToEndOfFile", 0);
        assert_eq!(g.data_blobs[&out], b"tail".to_vec());
        let eof = send(&mut g, &mem, r, "readDataToEndOfFile", 0);
        assert!(g.data_blobs[&eof].is_empty());
        // Writing after close raises on iOS; recorded and ignored here.
        let late = data(&mut g, b"late");
        send(&mut g, &mem, w, "writeData:", late);
        let summary = g.pipes.missing.summary(4);
        assert!(
            summary.contains("NSFileHandle writeData: (write end closed)"),
            "{summary}"
        );
        let after = send(&mut g, &mem, r, "readDataToEndOfFile", 0);
        assert!(g.data_blobs[&after].is_empty());
    }

    #[test]
    fn file_descriptor_is_recorded_and_reports_no_host_descriptor() {
        let mut g = FrameworkState::new();
        register_class(&mut g.objc);
        let p = pipe(&mut g);
        let mem = GuestMemory::new();
        let r = send(&mut g, &mem, p, "fileHandleForReading", 0);
        assert_eq!(send(&mut g, &mem, r, "fileDescriptor", 0), (-1i64) as u64);
        let summary = g.pipes.missing.summary(4);
        assert!(summary.contains("NSFileHandle fileDescriptor"), "{summary}");
    }

    #[test]
    fn foreign_file_handles_and_other_classes_are_not_claimed() {
        let mut g = FrameworkState::new();
        register_class(&mut g.objc);
        let mem = GuestMemory::new();
        let foreign = g.objc.alloc_object(HANDLE_CLASS);
        assert_eq!(
            instance_message(&mut g, foreign, "closeFile", &args(0), &mem),
            None
        );
        let other = g.objc.alloc_object("NSString");
        assert_eq!(
            instance_message(&mut g, other, "init", &args(0), &mem),
            None
        );
        assert_eq!(class_message(&mut g, "NSString", "pipe", &args(0)), None);
    }
}
